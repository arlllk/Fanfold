//! End-to-end scenarios for the use cases, wired to in-memory adapters.
//!
//! These read as the behaviour we promise: what happens on an outage, an update,
//! a crash, a replayed mailbox.

// Integration-test helpers are not covered by clippy's `allow-*-in-tests`; a failed
// expectation here should simply panic.
// `Arc::clone(&x)` would block the `Arc<T>` -> `Arc<dyn Port>` coercion in the harness.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::clone_on_ref_ptr
)]

use std::{sync::Arc, time::Duration};

use fanfold_app::{
    error::{AppError, RepoError},
    ingest::{IngestConfig, Ingestor},
    ports::{
        Checkpoint, JobRepository, LogLevel, MailBatch, MailMessage, MetadataStore as _,
        NotifyEvent,
    },
    worker::{Outcome, Ports, Tick, Worker, WorkerConfig},
};
use fanfold_domain::{
    breaker::BreakerConfig,
    failure::FailureKind,
    job::{JobId, JobSource, JobState, Resolution, Target},
    metadata::{FollowSource, SeriesPart, Tag, TagKind},
    retry::RetryPolicy,
    work::{SeriesId, WorkId},
};
use fanfold_testkit::memory::{
    FakeClock, FixedJitter, InMemoryJobs, InMemoryLibrary, InMemoryMail, RecordingFinisher,
    RecordingNotifier, ScriptedDownloader,
};

const START: i64 = 1_000;

struct Harness {
    jobs: Arc<InMemoryJobs>,
    library: Arc<InMemoryLibrary>,
    downloader: Arc<ScriptedDownloader>,
    notifier: Arc<RecordingNotifier>,
    finisher: Arc<RecordingFinisher>,
    clock: Arc<FakeClock>,
    worker: Worker,
}

impl Harness {
    fn new() -> Self {
        Self::with_sites(fanfold_domain::site::SiteSet::all())
    }

    /// With downloads only from `sites`.
    fn with_sites(sites: fanfold_domain::site::SiteSet) -> Self {
        let jobs = Arc::new(InMemoryJobs::new());
        let library = Arc::new(InMemoryLibrary::new());
        let downloader = Arc::new(ScriptedDownloader::new());
        let notifier = Arc::new(RecordingNotifier::new());
        let finisher = Arc::new(RecordingFinisher::new());
        let clock = Arc::new(FakeClock::at_secs(START));
        let worker = Worker::new(
            Ports {
                jobs: jobs.clone(),
                catalog: jobs.clone(),
                links: jobs.clone(),
                metadata: jobs.clone(),
                downloader: downloader.clone(),
                library: library.clone(),
                finisher: finisher.clone(),
                notifier: notifier.clone(),
                clock: clock.clone(),
                jitter: Arc::new(FixedJitter(0.5)),
            },
            WorkerConfig {
                retry: RetryPolicy {
                    max_attempts: 3,
                    base: Duration::from_secs(60),
                    cap: Duration::from_secs(3600),
                },
                breaker: BreakerConfig {
                    failure_threshold: 3,
                    open_for: Duration::from_secs(60),
                    max_open_for: Duration::from_secs(600),
                },
            },
        )
        .with_sites(sites);
        Self {
            jobs,
            library,
            downloader,
            notifier,
            finisher,
            clock,
            worker,
        }
    }

    /// The library's work for AO3 work `n`, as adding its link makes it.
    async fn link(&self, n: u64) -> WorkId {
        use fanfold_app::ports::WorkLinks as _;
        let ao3 = fanfold_domain::source::Source::from_ao3(
            fanfold_domain::work::Ao3WorkId::new(n).unwrap(),
        );
        self.jobs
            .work_for_or_create(&ao3, self.clock_now())
            .await
            .unwrap()
    }

    async fn enqueue(&self, work: u64) -> JobId {
        let outcome = self
            .jobs
            .enqueue(
                Target::Work(self.link(work).await),
                JobSource::Manual,
                self.clock_now(),
            )
            .await
            .unwrap();
        match outcome {
            fanfold_app::ports::EnqueueOutcome::Created(job) => job.id,
            fanfold_app::ports::EnqueueOutcome::AlreadyActive(id) => id,
        }
    }

    fn clock_now(&self) -> fanfold_domain::Timestamp {
        use fanfold_app::ports::Clock as _;
        self.clock.now()
    }

    async fn job(&self, id: JobId) -> fanfold_domain::job::Job {
        self.jobs.get(id).await.unwrap().unwrap()
    }
}

const fn retrying(tick: &Tick) -> bool {
    matches!(
        tick,
        Tick::Processed {
            outcome: Outcome::Failed(Resolution::Retrying { .. }),
            ..
        }
    )
}

#[tokio::test]
async fn first_download_is_published_under_a_derived_name() {
    let h = Harness::new();
    let id = h.enqueue(5).await;
    h.downloader.push_ok("My Story");

    let tick = h.worker.run_once().await.unwrap();

    assert_eq!(
        tick,
        Tick::Processed {
            job: id,
            outcome: Outcome::Succeeded
        }
    );
    assert_eq!(h.job(id).await.state, JobState::Succeeded);
    assert_eq!(h.library.published()[0].0, "single/Author/My Story 5.epub");
    assert_eq!(h.downloader.requests()[0].existing, None);
    let events = h.notifier.events();
    let [
        NotifyEvent::Downloaded {
            job,
            work,
            url,
            title,
            updated: false,
            details: Some(details),
        },
    ] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (*job, *work, url.as_str(), title.as_str()),
        (
            id,
            WorkId::new(5).unwrap(),
            "https://archiveofourown.org/works/5",
            "My Story"
        )
    );
    assert_eq!(details.path, "single/Author/My Story 5.epub");
    assert_eq!(details.metadata.facts.title, "My Story");
    assert!(details.previous.is_none() && details.new_chapters.is_empty());
    assert_eq!(h.worker.run_once().await.unwrap(), Tick::Idle);
}

#[tokio::test]
async fn updates_keep_the_original_file_name_even_if_the_title_changes() {
    let h = Harness::new();
    h.enqueue(5).await;
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();

    h.clock.advance(Duration::from_secs(3600));
    h.enqueue(5).await; // the author posted a new chapter
    h.downloader.push_ok("My Story (Renamed!)");
    h.worker.run_once().await.unwrap();

    let published = h.library.published();
    assert_eq!(published.len(), 2);
    assert_eq!(
        published[1].0, "single/Author/My Story 5.epub",
        "path must not move: readers key progress on it"
    );
    assert_eq!(
        h.downloader.requests()[1]
            .existing
            .as_deref()
            .and_then(|p| p.to_str()),
        Some("/library/single/Author/My Story 5.epub"),
        "the existing file is handed over for an incremental update"
    );
    assert!(matches!(
        h.notifier.events().last(),
        Some(NotifyEvent::Downloaded { updated: true, .. })
    ));
}

#[tokio::test]
async fn a_book_deleted_from_the_library_is_downloaded_afresh_under_its_recorded_name() {
    let h = Harness::new();
    h.enqueue(5).await;
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();

    // The catalog still remembers the book, but the file is gone.
    h.library.forget("single/Author/My Story 5.epub");
    h.clock.advance(Duration::from_secs(3600));
    h.enqueue(5).await;
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();

    assert_eq!(
        h.downloader.requests()[1].existing,
        None,
        "nothing to update incrementally"
    );
    assert_eq!(
        h.library.published()[1].0,
        "single/Author/My Story 5.epub",
        "same path, so the reader keeps its place"
    );
    assert!(matches!(
        h.notifier.events().last(),
        Some(NotifyEvent::Downloaded { updated: false, .. })
    ));
}

/// A book that was downloaded wrong (e.g. with no chapters) cannot be fixed by an update, which
/// only adds to it: a forced retry downloads from scratch and replaces it under the same name.
#[tokio::test]
async fn a_forced_retry_replaces_the_stored_book_instead_of_updating_it() {
    let h = Harness::new();
    let admin = fanfold_app::admin::JobAdmin::new(h.jobs.clone(), h.jobs.clone(), h.clock.clone());
    let id = h.enqueue(5).await;
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();

    h.clock.advance(Duration::from_secs(60));
    admin.force_retry(id).await.unwrap();
    // The first forced run fails: the next one must still be forced.
    h.downloader
        .push_err(FailureKind::SiteUnavailable, "HTTP 525");
    h.worker.run_once().await.unwrap();
    assert!(h.job(id).await.force);
    h.clock.advance(Duration::from_secs(3600));
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();

    for request in &h.downloader.requests()[1..] {
        assert_eq!(request.existing, None, "the stored book is not updated");
    }
    assert_eq!(h.library.published()[1].0, "single/Author/My Story 5.epub");
    let job = h.job(id).await;
    assert_eq!((job.state, job.force), (JobState::Succeeded, false));
    let logs = h.jobs.logs(id).await.unwrap();
    assert!(
        logs.iter()
            .filter(|l| l.message == fanfold_app::worker::FORCED_NOTE)
            .count()
            == 2,
        "each forced run says so"
    );
    assert!(matches!(
        h.notifier.events().last(),
        Some(NotifyEvent::Downloaded { updated: true, .. })
    ));
}

#[tokio::test]
async fn an_update_with_nothing_new_touches_nothing_and_stays_quiet() {
    let h = Harness::new();
    h.enqueue(5).await;
    h.downloader.push_ok("My Story");
    h.worker.run_once().await.unwrap();
    let events_before = h.notifier.events().len();

    h.clock.advance(Duration::from_secs(3600));
    let id = h.enqueue(5).await;
    h.downloader.push_unchanged("My Story");
    let tick = h.worker.run_once().await.unwrap();

    assert_eq!(
        tick,
        Tick::Processed {
            job: id,
            outcome: Outcome::Succeeded
        }
    );
    assert_eq!(h.library.published().len(), 1, "nothing was re-published");
    assert_eq!(
        h.notifier.events().len(),
        events_before,
        "and nobody was pinged"
    );
    let logs = h.jobs.logs(id).await.unwrap();
    assert!(
        logs.iter()
            .any(|l| l.message.contains("already up to date"))
    );
}

#[tokio::test]
async fn an_outage_trips_the_breaker_without_burning_any_retry_budget() {
    let h = Harness::new();
    let ids = [
        h.enqueue(1).await,
        h.enqueue(2).await,
        h.enqueue(3).await,
        h.enqueue(4).await,
    ];
    for _ in 0..3 {
        h.downloader
            .push_err(FailureKind::SiteUnavailable, "HTTP 525");
    }

    for _ in 0..3 {
        assert!(retrying(&h.worker.run_once().await.unwrap()));
    }
    let events = h.notifier.events();
    let [
        NotifyEvent::SiteDegraded {
            site,
            kind: FailureKind::SiteUnavailable,
            message,
            retry_at,
            waiting: Some(waiting),
        },
    ] = events.as_slice()
    else {
        panic!("announced exactly once: {events:?}")
    };
    assert_eq!(*site, fanfold_domain::site::SiteRef::AO3);
    assert_eq!(message, "HTTP 525");
    assert!(*retry_at > h.clock_now(), "the next probe is in the future");
    assert_eq!(*waiting, 4, "every queued job waits");
    assert_eq!(
        h.worker.run_once().await.unwrap(),
        Tick::BreakerOpen,
        "the queue is not drained"
    );
    assert_eq!(
        h.downloader.requests().len(),
        3,
        "no request was made while open"
    );
    for id in &ids[..3] {
        let job = h.job(*id).await;
        assert_eq!(
            (job.state, job.attempt),
            (JobState::Queued, 0),
            "budget untouched"
        );
    }

    // Cool-down passes: one probe goes out, succeeds, the breaker closes.
    h.clock.advance(Duration::from_secs(60));
    h.downloader.push_ok("Back Online");
    h.downloader.push_ok("Second");
    let probe = h.worker.run_once().await.unwrap();
    assert!(matches!(
        probe,
        Tick::Processed {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    let Some(NotifyEvent::SiteRecovered {
        site,
        down_since,
        at,
    }) = h.notifier.events().last().cloned()
    else {
        panic!("recovery announced")
    };
    assert_eq!(site, fanfold_domain::site::SiteRef::AO3);
    assert!(
        down_since.is_some_and(|since| since < at),
        "the outage has a start"
    );
    assert!(matches!(
        h.worker.run_once().await.unwrap(),
        Tick::Processed {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
}

#[tokio::test]
async fn a_failed_probe_keeps_the_breaker_open_for_longer() {
    let h = Harness::new();
    for n in 1..=4 {
        h.enqueue(n).await;
    }
    // Three failures trip the breaker, then two failed probes.
    for _ in 0..5 {
        h.downloader.push_err(FailureKind::RateLimited, "429");
    }
    for _ in 0..3 {
        h.worker.run_once().await.unwrap();
    }
    h.clock.advance(Duration::from_secs(60));
    assert!(
        retrying(&h.worker.run_once().await.unwrap()),
        "the probe runs and fails"
    );
    h.clock.advance(Duration::from_secs(60));
    assert_eq!(
        h.worker.run_once().await.unwrap(),
        Tick::BreakerOpen,
        "cool-down doubled to 120s"
    );
    h.clock.advance(Duration::from_secs(60));
    assert!(retrying(&h.worker.run_once().await.unwrap()));
    assert_eq!(
        h.notifier.events().len(),
        1,
        "no repeated degraded announcements"
    );
}

#[tokio::test]
async fn missing_works_fail_fast_and_never_trip_the_breaker() {
    let h = Harness::new();
    for n in 1..=6 {
        h.enqueue(n).await;
        h.downloader
            .push_err(FailureKind::NotFound, "deleted by author");
    }
    for _ in 0..6 {
        let tick = h.worker.run_once().await.unwrap();
        assert!(matches!(
            tick,
            Tick::Processed {
                outcome: Outcome::Failed(Resolution::GaveUp),
                ..
            }
        ));
    }
    let events = h.notifier.events();
    assert_eq!(events.len(), 6);
    assert!(events.iter().all(|e| matches!(
        e,
        NotifyEvent::GaveUp {
            kind: FailureKind::NotFound,
            ..
        }
    )));
}

#[tokio::test]
async fn ordinary_failures_spend_the_budget_then_give_up() {
    let h = Harness::new();
    let id = h.enqueue(1).await;
    for _ in 0..3 {
        h.downloader.push_err(FailureKind::Transient, "parse error");
    }
    let mut ticks = Vec::new();
    for _ in 0..3 {
        ticks.push(h.worker.run_once().await.unwrap());
        h.clock.advance(Duration::from_secs(3600));
    }
    assert!(retrying(&ticks[0]) && retrying(&ticks[1]));
    assert!(matches!(
        ticks[2],
        Tick::Processed {
            outcome: Outcome::Failed(Resolution::GaveUp),
            ..
        }
    ));
    let job = h.job(id).await;
    assert_eq!((job.state, job.attempt), (JobState::Failed, 3));
    assert_eq!(job.last_error.as_deref(), Some("parse error"));
    assert_eq!(h.worker.run_once().await.unwrap(), Tick::Idle);
}

#[tokio::test]
async fn retry_waits_for_the_back_off() {
    let h = Harness::new();
    h.enqueue(1).await;
    h.downloader.push_err(FailureKind::Transient, "oops");
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.worker.run_once().await.unwrap(),
        Tick::Idle,
        "not due yet"
    );
    h.clock.advance(Duration::from_secs(59));
    assert_eq!(h.worker.run_once().await.unwrap(), Tick::Idle);
    h.clock.advance(Duration::from_secs(1));
    h.downloader.push_ok("Finally");
    assert!(matches!(
        h.worker.run_once().await.unwrap(),
        Tick::Processed {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
}

#[tokio::test]
async fn scratch_space_is_released_after_every_returned_book() {
    let h = Harness::new();
    // 1. new book, 2. update with changes, 3. update with nothing new, 4. publish fails.
    h.enqueue(1).await;
    h.downloader.push_ok("A");
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.downloader.released().len(),
        1,
        "after a successful publish"
    );

    h.enqueue(1).await;
    h.downloader.push_unchanged("A");
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.downloader.released().len(),
        2,
        "after an update that found nothing"
    );

    h.enqueue(2).await;
    h.library.fail_publish(true);
    h.downloader.push_ok("B");
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.downloader.released().len(),
        3,
        "even when publishing failed"
    );

    // A failed download returns no book, so there is nothing to release.
    h.enqueue(3).await;
    h.downloader.push_err(FailureKind::Transient, "boom");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.downloader.released().len(), 3);
}

#[tokio::test]
async fn a_full_disk_is_retried_not_lost() {
    let h = Harness::new();
    let id = h.enqueue(1).await;
    h.library.fail_publish(true);
    h.downloader.push_ok("Story");
    assert!(retrying(&h.worker.run_once().await.unwrap()));
    let job = h.job(id).await;
    assert!(job.last_error.unwrap().contains("disk full"));
    assert_eq!(h.library.published(), Vec::new());
}

#[tokio::test]
async fn a_notification_outage_never_fails_a_download() {
    let h = Harness::new();
    let id = h.enqueue(1).await;
    h.notifier.fail(true);
    h.downloader.push_ok("Story");
    assert!(matches!(
        h.worker.run_once().await.unwrap(),
        Tick::Processed {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    assert_eq!(h.job(id).await.state, JobState::Succeeded);
}

#[tokio::test]
async fn the_job_log_explains_what_happened() {
    let h = Harness::new();
    let id = h.enqueue(1).await;
    h.downloader
        .push_err(FailureKind::SiteUnavailable, "HTTP 503");
    h.worker.run_once().await.unwrap();

    let logs = h.jobs.logs(id).await.unwrap();
    let messages: Vec<&str> = logs.iter().map(|l| l.message.as_str()).collect();
    assert_eq!(messages[0], "starting attempt 1");
    assert!(
        messages
            .iter()
            .any(|m| m.contains("worker output for: HTTP 503")),
        "{messages:?}"
    );
    let last = logs.last().unwrap();
    assert_eq!(last.level, LogLevel::Error);
    assert!(
        last.message.contains("site_unavailable") && last.message.contains("retrying at"),
        "{}",
        last.message
    );
}

#[tokio::test]
async fn jobs_orphaned_by_a_crash_are_recovered() {
    let h = Harness::new();
    let id = h.enqueue(1).await;
    // A previous process claimed it and died.
    let claimed = h.jobs.claim_next(h.clock_now()).await.unwrap().unwrap();
    assert_eq!(claimed.id, id);
    assert_eq!(
        h.worker.run_once().await.unwrap(),
        Tick::Idle,
        "invisible while 'running'"
    );

    assert_eq!(h.worker.recover().await.unwrap(), 1);
    h.downloader.push_ok("Story");
    assert!(matches!(
        h.worker.run_once().await.unwrap(),
        Tick::Processed {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
}

#[tokio::test]
async fn a_database_outage_surfaces_as_an_error_not_a_silent_skip() {
    let h = Harness::new();
    h.jobs
        .break_with(Some(RepoError::Backend("connection reset".into())));
    assert!(matches!(h.worker.run_once().await, Err(AppError::Repo(_))));
    h.jobs.break_with(None);
    assert_eq!(h.worker.run_once().await.unwrap(), Tick::Idle);
}

// ----------------------------------------------------------------------- mail

fn mail(id: &str, from: &str, body: &str) -> MailMessage {
    MailMessage {
        id: id.into(),
        from: from.into(),
        subject: "update".into(),
        text: body.into(),
        html: String::new(),
    }
}

fn ingestor(h: &Harness, mail: Arc<InMemoryMail>) -> Ingestor {
    Ingestor::new(
        mail,
        h.jobs.clone(),
        h.jobs.clone(),
        h.jobs.clone(),
        h.clock.clone(),
        IngestConfig {
            allowed_senders: vec!["archiveofourown.org".into()],
            max_links_per_message: 50,
        },
    )
}

#[tokio::test]
async fn a_replayed_mailbox_does_not_create_duplicate_downloads() {
    let h = Harness::new();
    let mailbox = Arc::new(InMemoryMail::new());
    // After four weeks of downtime AO3 releases its backlog: many emails, same work.
    mailbox.push(MailBatch {
        messages: vec![
            mail(
                "1",
                "AO3 <x@archiveofourown.org>",
                "https://archiveofourown.org/works/7/chapters/1",
            ),
            mail(
                "2",
                "AO3 <x@archiveofourown.org>",
                "https://archiveofourown.org/works/7/chapters/2",
            ),
            mail(
                "3",
                "AO3 <x@archiveofourown.org>",
                "https://archiveofourown.org/works/8",
            ),
        ],
        checkpoint: Checkpoint("cp1".into()),
    });
    let ingest = ingestor(&h, mailbox.clone());

    // The database is down: nothing may be committed, so the batch is replayed.
    h.jobs.break_with(Some(RepoError::Backend("down".into())));
    assert!(ingest.run_once().await.is_err());
    assert_eq!(mailbox.pending_batches(), 1);
    assert_eq!(mailbox.committed(), Vec::new());

    h.jobs.break_with(None);
    let report = ingest.run_once().await.unwrap();
    assert_eq!((report.enqueued, report.already_active), (2, 1));
    assert_eq!(mailbox.pending_batches(), 0);
    assert_eq!(h.jobs.all_jobs().len(), 2);

    // Delivering the very same batch again (e.g. crash after enqueue, before commit)
    // is harmless.
    mailbox.push(MailBatch {
        messages: vec![mail(
            "1",
            "AO3 <x@archiveofourown.org>",
            "https://archiveofourown.org/works/7",
        )],
        checkpoint: Checkpoint("cp1-again".into()),
    });
    let report = ingest.run_once().await.unwrap();
    assert_eq!((report.enqueued, report.already_active), (0, 1));
    assert_eq!(h.jobs.all_jobs().len(), 2);
}

#[tokio::test]
async fn mail_to_epub_end_to_end() {
    let h = Harness::new();
    let mailbox = Arc::new(InMemoryMail::new());
    mailbox.push(MailBatch {
        messages: vec![mail(
            "1",
            "AO3 <x@archiveofourown.org>",
            "New chapter: https://archiveofourown.org/works/31337",
        )],
        checkpoint: Checkpoint("cp".into()),
    });
    ingestor(&h, mailbox).run_once().await.unwrap();
    h.downloader.push_ok("The Long Fic");
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.library.published()[0].0,
        "single/Author/The Long Fic 31337.epub"
    );
}

// ------------------------------------------------------- site status and stats

#[tokio::test]
async fn site_status_follows_the_breaker() {
    use fanfold_app::ports::{SiteStatus, SiteStatusSource};
    use fanfold_domain::site::SiteRef;
    let h = Harness::new();
    assert!(h.worker.site_status().healthy());
    for n in 1..=3 {
        h.enqueue(n).await;
        h.downloader.push_err(FailureKind::SiteUnavailable, "525");
        h.worker.run_once().await.unwrap();
    }
    // Tripped on the third failure at START; cool-down is 60 s.
    let Some(SiteStatus::Degraded { retry_at }) = h.worker.site_status().of(SiteRef::AO3) else {
        panic!("expected Degraded, got {:?}", h.worker.site_status());
    };
    assert_eq!(
        h.worker.site_status().of(SiteRef::WATTPAD),
        Some(SiteStatus::Healthy),
        "only AO3 is in trouble"
    );
    assert_eq!(
        retry_at,
        fanfold_domain::timestamp::add(h.clock_now(), Duration::from_secs(60))
    );

    h.clock.advance(Duration::from_secs(60));
    h.downloader.push_ok("Back");
    h.worker.run_once().await.unwrap();
    assert!(h.worker.site_status().healthy());
}

#[tokio::test]
async fn worker_stats_count_what_happened() {
    let h = Harness::new();
    h.enqueue(1).await;
    h.downloader.push_ok("A");
    h.worker.run_once().await.unwrap();
    h.clock.advance(Duration::from_secs(60));
    h.enqueue(1).await;
    h.downloader.push_unchanged("A");
    h.worker.run_once().await.unwrap();
    h.enqueue(2).await;
    h.downloader.push_err(FailureKind::NotFound, "gone");
    h.worker.run_once().await.unwrap();
    for n in 3..=5 {
        h.enqueue(n).await;
        h.downloader.push_err(FailureKind::SiteUnavailable, "525");
        h.worker.run_once().await.unwrap();
    }

    let s = h.worker.stats().snapshot();
    assert_eq!((s.downloaded, s.updated, s.unchanged), (1, 0, 1));
    assert_eq!((s.gave_up, s.retry_scheduled), (1, 3));
    assert_eq!(s.breaker_trips, 1);
    let failures = |kind| s.failures.iter().find(|(k, _)| *k == kind).unwrap().1;
    assert_eq!(failures(FailureKind::SiteUnavailable), 3);
    assert_eq!(failures(FailureKind::NotFound), 1);
    assert!(s.last_success.is_some());
    assert_eq!(s.duration.count, 6);
}

// ---------------------------------------------------------------------- series

fn part(series: u64, name: &str, part: u32) -> SeriesPart {
    SeriesPart {
        id: SeriesId::new(series).unwrap(),
        name: name.into(),
        part: Some(part),
    }
}

async fn queue_series(h: &Harness, series: u64) -> JobId {
    match h
        .jobs
        .enqueue(
            Target::Series(SeriesId::new(series).unwrap()),
            JobSource::Manual,
            h.clock_now(),
        )
        .await
        .unwrap()
    {
        fanfold_app::ports::EnqueueOutcome::Created(job) => job.id,
        fanfold_app::ports::EnqueueOutcome::AlreadyActive(id) => id,
    }
}

#[tokio::test]
async fn adding_a_series_lists_it_follows_it_and_files_every_work_under_it() {
    let h = Harness::new();
    let job = queue_series(&h, 2_000_001).await;
    h.downloader
        .push_listing("The Harbor Saga", &[10_000_002, 10_000_004]);
    h.worker.run_once().await.unwrap();

    assert_eq!(h.job(job).await.state, JobState::Succeeded);
    let series = SeriesId::new(2_000_001).unwrap();
    let history = h.jobs.series_history(series);
    assert_eq!(
        history.followed.map(|(by, _)| by),
        Some(FollowSource::Manual)
    );
    assert_eq!(history.folder.as_deref(), Some("The Harbor Saga 2000001"));
    assert_eq!(history.versions.len(), 1);
    let logs = h.jobs.logs(job).await.unwrap();
    assert!(
        logs.iter().any(
            |l| l.message == "listed \"The Harbor Saga\": 2 works; queued 2, 0 already queued"
        ),
        "{logs:?}"
    );

    // The works it named are now the library's, each linked to its AO3 page.
    for n in [10_000_002, 10_000_004] {
        use fanfold_app::ports::WorkLinks as _;
        let work = WorkId::new(n).unwrap();
        assert_eq!(h.jobs.sources(work).await.unwrap(), vec![ao3(n)]);
    }

    // The works it queued are downloaded in series order, each into the series folder.
    h.downloader.push_ok_with("The Lighthouse Keeper", |m| {
        m.series = vec![part(2_000_001, "The Harbor Saga", 1)];
    });
    h.downloader
        .push_ok_with("The Keeper and the Logbook", |m| {
            // Renamed since the listing: the folder chosen first stays.
            m.series = vec![part(2_000_001, "The Harbor Saga (renamed)", 2)];
        });
    h.worker.run_once().await.unwrap();
    h.worker.run_once().await.unwrap();
    let published: Vec<String> = h.library.published().into_iter().map(|(p, _)| p).collect();
    assert_eq!(
        published,
        [
            "series/The Harbor Saga 2000001/01 The Lighthouse Keeper 10000002.epub",
            "series/The Harbor Saga 2000001/02 The Keeper and the Logbook 10000004.epub",
        ]
    );
}

#[tokio::test]
async fn a_series_page_that_lists_nothing_is_a_failure_not_an_empty_series() {
    let h = Harness::new();
    let job = queue_series(&h, 7).await;
    h.downloader.push_listing("Broken", &[]);
    let tick = h.worker.run_once().await.unwrap();
    assert!(retrying(&tick), "{tick:?}");
    assert!(
        h.jobs
            .series_history(SeriesId::new(7).unwrap())
            .followed
            .is_none()
    );
    assert!(
        h.job(job)
            .await
            .last_error
            .unwrap()
            .contains("listed no works")
    );

    h.clock.advance(Duration::from_secs(3600));
    h.downloader
        .push_listing_err(FailureKind::SiteUnavailable, "HTTP 525");
    assert!(retrying(&h.worker.run_once().await.unwrap()));
}

#[tokio::test]
async fn a_series_email_follows_the_series_and_fetches_only_the_works_it_links() {
    let h = Harness::new();
    let mailbox = Arc::new(InMemoryMail::new());
    mailbox.push(MailBatch {
        messages: vec![mail(
            "1",
            "AO3 <x@archiveofourown.org>",
            "quillandink posted Part 4 of https://archiveofourown.org/series/2000001 : \
             https://archiveofourown.org/works/10000007 \
             and an unrelated work https://archiveofourown.org/works/111",
        )],
        checkpoint: Checkpoint("cp".into()),
    });
    let report = ingestor(&h, mailbox).run_once().await.unwrap();
    assert_eq!((report.series_followed, report.enqueued), (1, 2));
    assert!(
        h.downloader.listed().is_empty(),
        "the series is not listed again"
    );
    let series = SeriesId::new(2_000_001).unwrap();
    assert_eq!(
        h.jobs.series_history(series).followed.map(|(by, _)| by),
        Some(FollowSource::Mail)
    );

    // Which work is in the series comes from each work's own page, not the email layout.
    h.downloader.push_ok_with("Part Four", |m| {
        m.series = vec![part(2_000_001, "The Harbor Saga", 4)];
    });
    h.downloader.push_ok("Unrelated");
    h.worker.run_once().await.unwrap();
    h.worker.run_once().await.unwrap();
    let published: Vec<String> = h.library.published().into_iter().map(|(p, _)| p).collect();
    assert_eq!(
        published,
        [
            "series/The Harbor Saga 2000001/04 Part Four 10000007.epub",
            "single/Author/Unrelated 111.epub",
        ]
    );
}

#[tokio::test]
async fn a_work_in_several_series_goes_under_the_first_followed_one() {
    let h = Harness::new();
    h.jobs
        .follow_series(
            SeriesId::new(2).unwrap(),
            FollowSource::Manual,
            h.clock_now(),
        )
        .await
        .unwrap();
    h.enqueue(9).await;
    h.downloader.push_ok_with("Crossover", |m| {
        m.series = vec![part(1, "Not Followed", 3), part(2, "Followed", 5)];
    });
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.library.published()[0].0,
        "series/Followed 2/05 Crossover 9.epub"
    );
}

#[tokio::test]
async fn every_published_book_is_finished_with_its_history_and_main_series() {
    let h = Harness::new();
    h.jobs
        .follow_series(
            SeriesId::new(2).unwrap(),
            FollowSource::Manual,
            h.clock_now(),
        )
        .await
        .unwrap();
    h.enqueue(9).await;
    h.downloader.push_ok_with("Crossover", |m| {
        m.series = vec![part(1, "Not Followed", 3), part(2, "Followed", 5)];
    });
    h.worker.run_once().await.unwrap();

    let calls = h.finisher.calls();
    assert_eq!(calls.len(), 1);
    let (path, extras) = &calls[0];
    assert_eq!(
        path.to_str(),
        Some("/scratch/Crossover.epub"),
        "the scratch copy, before publishing"
    );
    assert_eq!(extras.metadata.facts.title, "Crossover");
    assert_eq!(
        extras.main_series,
        SeriesId::new(2),
        "the series the library files it under"
    );
    assert_eq!(
        extras.history.len(),
        1,
        "this download's version is already recorded"
    );
    assert_eq!(extras.fetched_at, h.clock_now());
}

#[tokio::test]
async fn a_book_that_cannot_be_finished_is_published_as_downloaded() {
    let h = Harness::new();
    let id = h.enqueue(9).await;
    h.finisher.fail(true);
    h.downloader.push_ok("Plain");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.job(id).await.state, JobState::Succeeded);
    assert_eq!(h.library.published().len(), 1);
    let logs = h.jobs.logs(id).await.unwrap();
    assert!(
        logs.iter().any(|l| l.level == LogLevel::Warn
            && l.message.contains("cover renderer broke")
            && l.message.contains("published as downloaded")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn a_book_from_before_finishing_is_finished_at_its_next_check_quietly() {
    let h = Harness::new();
    h.enqueue(9).await;
    h.downloader.push_ok("Old");
    h.worker.run_once().await.unwrap();
    let before = h.notifier.events().len();

    h.finisher.outdate(true);
    let id = h.enqueue(9).await;
    h.downloader.push_unchanged("Old");
    h.worker.run_once().await.unwrap();

    assert_eq!(h.finisher.calls().len(), 2, "finished again");
    assert_eq!(h.library.published().len(), 2, "and published again");
    assert_eq!(
        h.notifier.events().len(),
        before,
        "without announcing an update"
    );
    let logs = h.jobs.logs(id).await.unwrap();
    assert!(
        logs.iter()
            .any(|l| l.message.contains("adding the current cover")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn an_update_with_nothing_new_is_not_finished_again() {
    let h = Harness::new();
    h.enqueue(9).await;
    h.downloader.push_ok("Same");
    h.worker.run_once().await.unwrap();
    h.enqueue(9).await;
    h.downloader.push_unchanged("Same");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.finisher.calls().len(), 1);
}

#[tokio::test]
async fn a_book_keeps_its_path_when_its_series_is_followed_later() {
    let h = Harness::new();
    h.enqueue(9).await;
    h.downloader.push_ok_with("Early", |m| {
        m.series = vec![part(2, "Later Followed", 1)];
    });
    h.worker.run_once().await.unwrap();
    h.jobs
        .follow_series(
            SeriesId::new(2).unwrap(),
            FollowSource::Manual,
            h.clock_now(),
        )
        .await
        .unwrap();
    h.clock.advance(Duration::from_secs(60));
    h.enqueue(9).await;
    h.downloader.push_ok_with("Early", |m| {
        m.series = vec![part(2, "Later Followed", 1)];
    });
    h.worker.run_once().await.unwrap();
    let published: Vec<String> = h.library.published().into_iter().map(|(p, _)| p).collect();
    assert_eq!(
        published,
        ["single/Author/Early 9.epub", "single/Author/Early 9.epub"]
    );
}

// --------------------------------------------------------------------- history

#[tokio::test]
async fn every_download_records_the_metadata_and_only_changes_make_versions() {
    let h = Harness::new();
    let work = WorkId::new(5).unwrap();
    let id = h.enqueue(5).await;
    h.downloader.push_ok_with("Story", |m| {
        m.stats.hits = Some(10);
    });
    h.worker.run_once().await.unwrap();

    // Same details, more hits: statistics only.
    h.clock.advance(Duration::from_secs(3600));
    h.enqueue(5).await;
    h.downloader.push_ok_with("Story", |m| {
        m.stats.hits = Some(20);
    });
    h.worker.run_once().await.unwrap();
    let history = h.jobs.work_history(work);
    assert_eq!(history.versions.len(), 1);
    assert_eq!(history.stats.len(), 2);

    // A new chapter and a new tag: one new version, the tag's span opens in it.
    h.clock.advance(Duration::from_secs(3600));
    let second = h.enqueue(5).await;
    h.downloader.push_ok_with("Story", |m| {
        m.facts.chapters_posted = 2;
        m.tags.push(Tag {
            kind: TagKind::Freeform,
            name: "Fluff".into(),
        });
    });
    h.worker.run_once().await.unwrap();
    let history = h.jobs.work_history(work);
    assert_eq!(history.versions.len(), 2);
    let added = history
        .tags
        .iter()
        .find(|s| s.item.name == "Fluff")
        .unwrap();
    assert_eq!(added.added_in, history.versions[1].id);
    assert_eq!(history.versions[1].job, Some(second));
    assert_eq!(history.versions[0].job, Some(id));
    assert_eq!(history.versions[1].facts.chapters_posted, 2);
    let logs = h.jobs.logs(second).await.unwrap();
    assert!(
        logs.iter()
            .any(|l| l.message == fanfold_app::worker::METADATA_CHANGED_NOTE)
    );
}

#[tokio::test]
async fn a_failed_metadata_store_fails_the_run_and_publishes_nothing() {
    let h = Harness::new();
    let id = h.enqueue(5).await;
    h.downloader.push_ok("Story");
    h.jobs
        .break_metadata_with(Some(RepoError::Backend("db down".into())));
    let tick = h.worker.run_once().await.unwrap();
    assert!(retrying(&tick), "{tick:?}");
    assert!(
        h.library.published().is_empty(),
        "no book without its history"
    );
    assert_eq!(
        h.downloader.released().len(),
        1,
        "scratch space is still freed"
    );
    assert!(h.job(id).await.last_error.unwrap().contains("metadata"));
}

// --------------------------------------------------------------- notifications

#[tokio::test]
async fn an_update_reports_exactly_the_chapters_it_added_and_what_else_changed() {
    use fanfold_domain::metadata::Chapter;
    let chapter = |n: u32| Chapter {
        number: n,
        title: format!("Chapter {n}"),
        ao3_id: Some(u64::from(n) * 100),
        posted_on: None,
    };
    let h = Harness::new();
    h.enqueue(5).await;
    h.downloader.push_ok_with("Story", |m| {
        m.chapters = vec![chapter(1), chapter(2)];
        m.facts.chapters_posted = 2;
    });
    h.worker.run_once().await.unwrap();

    h.clock.advance(Duration::from_secs(3600));
    let update = h.enqueue(5).await;
    h.downloader.push_ok_with("Story", |m| {
        // Chapter 2 was renamed in place (same AO3 id): not new.
        let mut renamed = chapter(2);
        renamed.title = "Chapter 2 (edited)".into();
        m.chapters = vec![chapter(1), renamed, chapter(3), chapter(4)];
        m.facts.chapters_posted = 4;
        m.facts.status = "Completed".into();
    });
    h.worker.run_once().await.unwrap();

    let Some(NotifyEvent::Downloaded {
        job,
        updated: true,
        details: Some(details),
        ..
    }) = h.notifier.events().last().cloned()
    else {
        panic!("{:?}", h.notifier.events())
    };
    assert_eq!(job, update);
    let added: Vec<u32> = details.new_chapters.iter().map(|c| c.number).collect();
    assert_eq!(added, [3, 4]);
    let before = details.previous.expect("the previous version is known");
    assert_eq!(before.facts.chapters_posted, 2);
    assert_eq!(details.metadata.facts.status, "Completed");
}

#[tokio::test]
async fn a_work_with_no_link_cannot_be_downloaded() {
    let h = Harness::new();
    // Queued directly, as nothing in Fanfold does: no link says where the work is.
    let job = match h
        .jobs
        .enqueue(
            Target::Work(WorkId::new(5).unwrap()),
            JobSource::Manual,
            h.clock_now(),
        )
        .await
        .unwrap()
    {
        fanfold_app::ports::EnqueueOutcome::Created(job) => job.id,
        fanfold_app::ports::EnqueueOutcome::AlreadyActive(id) => id,
    };
    h.worker.run_once().await.unwrap();
    let failed = h.job(job).await;
    assert_eq!(failed.state, JobState::Failed);
    assert!(h.downloader.requests().is_empty(), "nothing fetched");
    assert_eq!(
        failed.last_error.as_deref(),
        Some("work 5 has no page to download it from")
    );
}

#[tokio::test]
async fn giving_up_names_the_work_and_the_budget() {
    let h = Harness::new();
    let id = h.enqueue(5).await;
    h.downloader.push_ok("Known Title");
    h.worker.run_once().await.unwrap();
    h.clock.advance(Duration::from_secs(60));
    let again = h.enqueue(5).await;
    assert_ne!(id, again);
    h.downloader
        .push_err(FailureKind::NotFound, "deleted by its author");
    h.worker.run_once().await.unwrap();
    let Some(NotifyEvent::GaveUp {
        job,
        title,
        url,
        kind,
        attempts,
        max_attempts,
        ..
    }) = h.notifier.events().last().cloned()
    else {
        panic!("{:?}", h.notifier.events())
    };
    assert_eq!(job, again);
    assert_eq!(title.as_deref(), Some("Known Title"));
    assert_eq!(url.as_deref(), Some("https://archiveofourown.org/works/5"));
    assert_eq!(kind, FailureKind::NotFound);
    assert_eq!((attempts, max_attempts), (1, 3));
}

#[tokio::test]
async fn listing_a_series_is_announced() {
    let h = Harness::new();
    let job = queue_series(&h, 77).await;
    h.downloader.push_listing("A Saga", &[1, 2, 3]);
    h.worker.run_once().await.unwrap();
    assert_eq!(
        h.notifier.events(),
        [NotifyEvent::SeriesListed {
            job,
            series: SeriesId::new(77).unwrap(),
            name: "A Saga".into(),
            works: 3,
            queued: 3,
        }]
    );
}

// -------------------------------------------------------------------- deleting

fn library_admin(h: &Harness) -> fanfold_app::library::LibraryAdmin {
    fanfold_app::library::LibraryAdmin::new(
        h.jobs.clone(),
        h.jobs.clone(),
        h.jobs.clone(),
        h.library.clone(),
        h.jobs.clone(),
        h.clock.clone(),
    )
}

#[tokio::test]
async fn deleting_a_book_removes_its_file_and_record_and_says_so() {
    let h = Harness::new();
    let job = h.enqueue(5).await;
    h.downloader.push_ok("Story");
    h.worker.run_once().await.unwrap();
    let work = WorkId::new(5).unwrap();

    let deleted = library_admin(&h)
        .delete_book(work, Some(job))
        .await
        .unwrap();
    assert_eq!(deleted.file.as_deref(), Some("single/Author/Story 5.epub"));
    assert_eq!(h.library.files(), Vec::<String>::new());
    assert_eq!(
        fanfold_app::ports::BookCatalog::get(h.jobs.as_ref(), work)
            .await
            .unwrap(),
        None
    );
    let logs = h.jobs.logs(job).await.unwrap();
    assert_eq!(
        logs.last().unwrap().message,
        "deleted the book: single/Author/Story 5.epub"
    );
    assert_eq!(
        h.jobs.work_history(work).versions.len(),
        1,
        "the history is kept"
    );
    let again = library_admin(&h).delete_book(work, None).await.unwrap();
    assert_eq!(again.file, None, "nothing left to delete");
}

#[tokio::test]
async fn deleting_a_book_cancels_its_queued_download_but_waits_for_a_running_one() {
    let h = Harness::new();
    let queued = h.enqueue(5).await;
    let work = WorkId::new(5).unwrap();
    let deleted = library_admin(&h).delete_book(work, None).await.unwrap();
    assert_eq!(deleted.cancelled, 1);
    assert_eq!(h.job(queued).await.state, JobState::Cancelled);

    h.enqueue(6).await;
    h.jobs.claim_next(h.clock_now()).await.unwrap().unwrap(); // now running
    assert_eq!(
        library_admin(&h)
            .delete_book(WorkId::new(6).unwrap(), None)
            .await
            .unwrap_err(),
        fanfold_app::library::DeleteError::Busy(Target::Work(WorkId::new(6).unwrap()))
    );
}

#[tokio::test]
async fn deleting_a_series_keeps_the_books_another_followed_series_shares() {
    let h = Harness::new();
    let saga = SeriesId::new(77).unwrap();
    let other = SeriesId::new(88).unwrap();
    h.jobs
        .follow_series(other, FollowSource::Manual, h.clock_now())
        .await
        .unwrap();
    let series_job = queue_series(&h, 77).await;
    h.downloader.push_listing("The Saga", &[1, 2, 3]);
    h.worker.run_once().await.unwrap();
    // Work 1 is only in the saga; work 2 also in the other followed series; work 3 is
    // still queued when the series is deleted.
    h.downloader
        .push_ok_with("One", |m| m.series = vec![part(77, "The Saga", 1)]);
    h.downloader.push_ok_with("Two", |m| {
        m.series = vec![part(77, "The Saga", 2), part(88, "Other", 5)];
    });
    h.worker.run_once().await.unwrap();
    h.worker.run_once().await.unwrap();
    let three = h
        .jobs
        .all_jobs()
        .into_iter()
        .find(|j| j.target == Target::Work(WorkId::new(3).unwrap()))
        .unwrap();

    let result = library_admin(&h)
        .delete_series(saga, Some(series_job))
        .await
        .unwrap();
    assert!(result.was_followed);
    assert_eq!(result.kept, [(WorkId::new(2).unwrap(), other)]);
    let files: Vec<Option<String>> = result.deleted.iter().map(|d| d.file.clone()).collect();
    assert_eq!(
        files,
        [Some("series/The Saga 77/01 One 1.epub".to_owned()), None],
        "work 1's book is deleted; work 3 had none"
    );
    assert_eq!(h.job(three.id).await.state, JobState::Cancelled);
    assert_eq!(
        h.library.files(),
        ["series/The Saga 77/02 Two 2.epub"],
        "the shared book stays where it is"
    );
    assert!(h.jobs.series_history(saga).followed.is_none());
    let logs = h.jobs.logs(series_job).await.unwrap();
    assert!(
        logs.last()
            .unwrap()
            .message
            .contains("1 books deleted, 1 kept for another series"),
        "{logs:?}"
    );
}

#[tokio::test]
async fn nothing_is_deleted_while_one_of_the_series_works_is_downloading() {
    let h = Harness::new();
    queue_series(&h, 77).await;
    h.downloader.push_listing("The Saga", &[1, 2]);
    h.worker.run_once().await.unwrap();
    h.downloader
        .push_ok_with("One", |m| m.series = vec![part(77, "The Saga", 1)]);
    h.worker.run_once().await.unwrap();
    h.jobs.claim_next(h.clock_now()).await.unwrap().unwrap(); // work 2 is running

    let err = library_admin(&h)
        .delete_series(SeriesId::new(77).unwrap(), None)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        fanfold_app::library::DeleteError::Busy(Target::Work(WorkId::new(2).unwrap()))
    );
    assert_eq!(h.library.files().len(), 1, "nothing was deleted");
    assert!(
        h.jobs
            .series_history(SeriesId::new(77).unwrap())
            .followed
            .is_some()
    );
}

// ------------------------------------------------------------------ sources

const WATTPAD_LINK: &str = "https://www.wattpad.com/story/77-the-story";

fn ao3(work: u64) -> fanfold_domain::source::Source {
    fanfold_domain::source::Source::from_ao3(fanfold_domain::work::Ao3WorkId::new(work).unwrap())
}

fn wattpad(story: u64) -> fanfold_domain::source::Source {
    fanfold_domain::source::Source::new(fanfold_domain::site::SiteRef::WATTPAD, &story.to_string())
        .unwrap()
}

/// A work in the library that AO3 then deleted (the returned failed job), pointed at its
/// Wattpad copy (the returned change), which was then downloaded.
async fn moved_to_wattpad(h: &Harness) -> (JobId, fanfold_app::library::SourceChanged) {
    let work = WorkId::new(5).unwrap();
    h.enqueue(5).await;
    h.downloader.push_ok("Story");
    h.worker.run_once().await.unwrap();

    h.clock.advance(Duration::from_secs(3600));
    let gone = h.enqueue(5).await;
    h.downloader
        .push_err(FailureKind::NotFound, "story does not exist");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.job(gone).await.state, JobState::Failed);

    h.clock.advance(Duration::from_secs(60));
    let changed = library_admin(h)
        .change_source(work, WATTPAD_LINK)
        .await
        .unwrap();
    h.downloader.push_ok_with("Story [Completed]", |m| {
        m.facts.chapters_posted = 3;
        m.facts.status = "Completed".into();
        m.facts.rating = "Mature".into();
        for author in &mut m.authors {
            author.user = "wattpad_user".into();
        }
        m.tags = vec![Tag {
            kind: TagKind::Freeform,
            name: "reposted".into(),
        }];
        m.stats.hits = Some(99_999);
    });
    h.worker.run_once().await.unwrap();
    (gone, changed)
}

#[tokio::test]
async fn a_work_deleted_from_ao3_is_downloaded_from_its_wattpad_copy_into_the_same_book() {
    let h = Harness::new();
    let work = WorkId::new(5).unwrap();
    let (gone, changed) = moved_to_wattpad(&h).await;
    assert_eq!(
        (changed.source, changed.changed, changed.already_active),
        (wattpad(77), true, false)
    );

    let request = h.downloader.requests().last().cloned().unwrap();
    assert_eq!(request.source, wattpad(77));
    assert_eq!(
        request.existing, None,
        "the AO3 book is replaced, not extended"
    );
    assert_eq!(h.job(changed.job).await.state, JobState::Succeeded);
    assert_eq!(
        h.library.published().last().unwrap().0,
        "single/Author/Story 5.epub",
        "same path: the e-reader keeps its place"
    );
    let book = fanfold_app::ports::BookCatalog::get(h.jobs.as_ref(), work)
        .await
        .unwrap();
    assert_eq!(book.unwrap().title, "Story");
    let logs: Vec<String> = h
        .jobs
        .logs(changed.job)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.message)
        .collect();
    for line in [
        "the work now downloads from Wattpad: https://www.wattpad.com/story/77",
        "downloading from Wattpad: https://www.wattpad.com/story/77",
        fanfold_app::worker::SOURCE_CHANGED_NOTE,
    ] {
        assert!(logs.iter().any(|l| l == line), "{line}: {logs:?}");
    }
    assert_eq!(
        h.job(gone).await.resolved_by,
        Some(changed.job),
        "the AO3 failure is resolved"
    );

    // The copy brought the text; AO3's record kept the rest.
    let state = h.jobs.work_state(work).await.unwrap().unwrap();
    assert_eq!(state.facts.chapters_posted, 3);
    assert_eq!(state.facts.status, "Completed");
    assert_eq!(state.facts.rating, "General Audiences");
    assert_eq!(state.facts.title, "Story");
    assert_eq!(state.authors[0].user, "Author");
    assert_eq!(state.tags[0].name, "Some Fandom");
    assert_eq!(h.jobs.work_history(work).stats.last().unwrap().1.hits, None);
}

#[tokio::test]
async fn a_wattpad_made_book_is_updated_from_wattpad_until_the_work_goes_back_to_ao3() {
    let h = Harness::new();
    let work = WorkId::new(5).unwrap();
    moved_to_wattpad(&h).await;

    h.clock.advance(Duration::from_secs(3600));
    h.enqueue(5).await;
    h.downloader.push_ok("Story");
    h.worker.run_once().await.unwrap();
    let request = h.downloader.requests().last().cloned().unwrap();
    assert_eq!(request.source, wattpad(77));
    assert!(request.existing.is_some(), "now an ordinary update");

    // The work's own AO3 link switches back, again from scratch.
    h.clock.advance(Duration::from_secs(60));
    let back = library_admin(&h)
        .change_source(work, "https://archiveofourown.org/works/5")
        .await
        .unwrap();
    assert_eq!((back.source, back.changed), (ao3(5), true));
    h.downloader.push_ok("Story");
    h.worker.run_once().await.unwrap();
    let request = h.downloader.requests().last().cloned().unwrap();
    assert_eq!((request.source, request.existing), (ao3(5), None));
}

#[tokio::test]
async fn pointing_a_work_at_where_it_already_downloads_from_only_queues_a_download() {
    use fanfold_app::ports::WorkLinks as _;

    let h = Harness::new();
    let work = h.link(5).await;
    let admin = library_admin(&h);
    let same = admin
        .change_source(work, "https://archiveofourown.org/works/5")
        .await
        .unwrap();
    assert!(!same.changed);
    assert_eq!(
        h.jobs.preferred(work).await.unwrap(),
        None,
        "nothing recorded"
    );
    let logs = h.jobs.logs(same.job).await.unwrap();
    assert_eq!(
        logs.last().unwrap().message,
        "the work already downloads from AO3"
    );

    // A queued download is reused.
    let first = admin.change_source(work, WATTPAD_LINK).await.unwrap();
    assert_eq!(
        (first.changed, first.already_active, first.job),
        (true, true, same.job)
    );
    let recorded = h.jobs.preferred(work).await.unwrap().unwrap();
    h.clock.advance(Duration::from_secs(60));
    let again = admin.change_source(work, WATTPAD_LINK).await.unwrap();
    assert!(!again.changed);
    assert_eq!(
        h.jobs.preferred(work).await.unwrap(),
        Some(recorded),
        "the change time stays: a book made since is not thrown away"
    );
}

#[tokio::test]
async fn a_bad_link_or_a_running_download_changes_nothing() {
    use fanfold_app::{library::SourceError, ports::WorkLinks as _};
    use fanfold_domain::source::SourceUrlError;

    let h = Harness::new();
    let work = h.link(5).await;
    let other = h.link(6).await;
    h.jobs
        .link(other, &wattpad(88), h.clock_now())
        .await
        .unwrap();
    let admin = library_admin(&h);
    for (link, err) in [
        (
            "https://www.wattpad.com/123-a-chapter",
            SourceError::InvalidUrl(SourceUrlError::Page(
                fanfold_domain::site::wattpad::CHAPTER_LINK,
            )),
        ),
        (
            "https://example.com/story/1",
            SourceError::InvalidUrl(SourceUrlError::Host),
        ),
        (
            "https://archiveofourown.org/works/6",
            SourceError::OtherWork(other),
        ),
        (
            "https://www.wattpad.com/story/88",
            SourceError::OtherWork(other),
        ),
    ] {
        assert_eq!(
            admin.change_source(work, link).await.unwrap_err(),
            err,
            "{link}"
        );
    }
    assert_eq!(h.jobs.sources(work).await.unwrap(), vec![ao3(5)]);
    h.enqueue(5).await;
    h.jobs.claim_next(h.clock_now()).await.unwrap().unwrap(); // now running
    assert_eq!(
        admin.change_source(work, WATTPAD_LINK).await.unwrap_err(),
        SourceError::Busy(Target::Work(work))
    );
    assert_eq!(h.jobs.preferred(work).await.unwrap(), None);
}

#[tokio::test]
async fn a_download_waiting_out_a_back_off_runs_as_soon_as_the_source_changes() {
    let h = Harness::new();
    let work = WorkId::new(5).unwrap();
    let id = h.enqueue(5).await;
    h.downloader.push_err(FailureKind::Transient, "flaky");
    assert!(retrying(&h.worker.run_once().await.unwrap()));
    assert!(h.job(id).await.next_attempt_at > h.clock_now());

    let changed = library_admin(&h)
        .change_source(work, WATTPAD_LINK)
        .await
        .unwrap();
    assert_eq!((changed.job, changed.already_active), (id, true));
    assert_eq!(h.job(id).await.next_attempt_at, h.clock_now());
    h.downloader.push_ok("Story");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.downloader.requests().last().unwrap().source, wattpad(77));
}

#[tokio::test]
async fn a_work_found_only_on_wattpad_is_its_own_work_described_by_wattpad() {
    use fanfold_app::ports::WorkLinks as _;

    let h = Harness::new();
    let admin = fanfold_app::admin::JobAdmin::new(h.jobs.clone(), h.jobs.clone(), h.clock.clone());
    let fanfold_app::ports::EnqueueOutcome::Created(job) =
        admin.add_url(WATTPAD_LINK).await.unwrap()
    else {
        panic!("a new work is queued");
    };
    let Target::Work(work) = job.target else {
        panic!("{job:?}");
    };
    assert!(
        work.get() >= fanfold_domain::work::FIRST_ALLOCATED,
        "{work}"
    );
    assert_eq!(h.jobs.sources(work).await.unwrap(), vec![wattpad(77)]);

    h.downloader.push_ok("On Wattpad");
    h.worker.run_once().await.unwrap();
    assert_eq!(h.job(job.id).await.state, JobState::Succeeded);
    assert_eq!(h.downloader.requests()[0].source, wattpad(77));
    assert_eq!(
        h.library.published()[0].0,
        format!("single/Author/On Wattpad {work}.epub")
    );

    // With no page on a site that keeps the record, Wattpad's word is the work's: a new
    // title is taken, not held back as for a copy of an AO3 work.
    h.clock.advance(Duration::from_secs(3600));
    admin.check_work(work).await.unwrap();
    h.downloader.push_ok("Renamed on Wattpad");
    h.worker.run_once().await.unwrap();
    let book = fanfold_app::ports::BookCatalog::get(h.jobs.as_ref(), work)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(book.title, "Renamed on Wattpad");
    assert_eq!(
        h.jobs.work_state(work).await.unwrap().unwrap().facts.title,
        "Renamed on Wattpad"
    );
}

#[tokio::test]
async fn a_site_turned_off_is_refused_when_adding_and_when_downloading() {
    use fanfold_domain::{
        site::{SiteRef, SiteSet},
        source::SourceUrlError,
    };

    let only_ao3 = SiteSet::only(&[SiteRef::AO3]);
    let h = Harness::with_sites(only_ao3.clone());
    let admin = fanfold_app::admin::JobAdmin::new(h.jobs.clone(), h.jobs.clone(), h.clock.clone())
        .with_sites(only_ao3.clone());
    assert_eq!(
        admin.add_url(WATTPAD_LINK).await.unwrap_err(),
        fanfold_app::admin::AdminError::InvalidUrl(SourceUrlError::Disabled(SiteRef::WATTPAD))
    );
    assert_eq!(
        library_admin(&h)
            .with_sites(only_ao3)
            .change_source(h.link(5).await, WATTPAD_LINK)
            .await
            .unwrap_err(),
        fanfold_app::library::SourceError::InvalidUrl(SourceUrlError::Disabled(SiteRef::WATTPAD))
    );

    // A work chosen to download from Wattpad before it was turned off fails, saying so.
    let work = h.link(6).await;
    library_admin(&h)
        .change_source(work, WATTPAD_LINK)
        .await
        .unwrap();
    h.worker.run_once().await.unwrap();
    assert!(h.downloader.requests().is_empty(), "nothing fetched");
    let failed = h.jobs.all_jobs().pop().unwrap();
    assert_eq!(failed.state, JobState::Failed);
    assert_eq!(
        failed.last_error.as_deref(),
        Some(
            "downloading from Wattpad is turned off; the work downloads from https://www.wattpad.com/story/77"
        )
    );
}

#[tokio::test]
async fn trouble_on_one_site_pauses_only_its_own_downloads() {
    use fanfold_app::ports::{SiteStatus, SiteStatusSource};
    use fanfold_domain::site::SiteRef;

    let h = Harness::new();
    let admin = fanfold_app::admin::JobAdmin::new(h.jobs.clone(), h.jobs.clone(), h.clock.clone());
    for story in 1..=4 {
        admin
            .add_url(&format!("https://www.wattpad.com/story/{story}"))
            .await
            .unwrap();
    }
    for _ in 0..3 {
        h.downloader
            .push_err(FailureKind::SiteUnavailable, "HTTP 503");
        assert!(retrying(&h.worker.run_once().await.unwrap()));
    }
    assert!(matches!(
        h.notifier.events().as_slice(),
        [NotifyEvent::SiteDegraded {
            site,
            ..
        }] if *site == SiteRef::WATTPAD
    ));
    let status = h.worker.site_status();
    assert!(matches!(
        status.of(SiteRef::WATTPAD),
        Some(SiteStatus::Degraded { .. })
    ));
    assert_eq!(status.of(SiteRef::AO3), Some(SiteStatus::Healthy));

    // The fourth Wattpad story waits; an AO3 work queued after it goes ahead.
    assert_eq!(h.worker.run_once().await.unwrap(), Tick::BreakerOpen);
    let ao3 = h.enqueue(5).await;
    h.downloader.push_ok("On AO3");
    assert_eq!(
        h.worker.run_once().await.unwrap(),
        Tick::Processed {
            job: ao3,
            outcome: Outcome::Succeeded
        }
    );
    assert_eq!(
        h.downloader.requests().len(),
        4,
        "nothing more asked of Wattpad"
    );
    assert!(
        matches!(
            h.worker.site_status().of(SiteRef::WATTPAD),
            Some(SiteStatus::Degraded { .. })
        ),
        "AO3 answering does not close Wattpad's breaker"
    );
}

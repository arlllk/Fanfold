//! Contract test suites for ports.
//!
//! Each function takes a factory producing a *fresh, empty* implementation and
//! asserts the behaviour the application relies on. Run it against the in-memory
//! fake (here) and against every real adapter.

use std::{future::Future, sync::Arc, time::Duration};

use fanfold_app::{
    error::RepoError,
    ports::{
        BookCatalog, BookRecord, CursorStore, EnqueueOutcome, Event, EventSource, JobCounts,
        JobFilter, JobRepository, LibraryCatalog, LibraryRevision, LogEntry, LogLevel,
        MetadataStore, SeriesShelf, SeriesWork, WatchStore, Watched, WorkLinks,
    },
};
use fanfold_domain::{
    Timestamp,
    failure::FailureKind,
    job::{Job, JobId, JobSource, JobState, Target},
    metadata::{
        Author, Chapter, FollowSource, SeriesFacts, SeriesMetadata, SeriesPart, Tag, TagKind,
        WorkFacts, WorkMetadata, WorkStats,
    },
    retry::RetryPolicy,
    site::SiteRef,
    source::{Source, SourceRecord},
    watch::{PageState, Watch},
    work::{Ao3WorkId, FIRST_ALLOCATED, SeriesId, WorkId},
};

fn t(secs: i64) -> Timestamp {
    Timestamp::from_second(secs).unwrap()
}

fn work(n: u64) -> WorkId {
    WorkId::new(n).unwrap()
}

fn ao3(n: u64) -> Ao3WorkId {
    Ao3WorkId::new(n).unwrap()
}

fn story(n: u64) -> Source {
    Source::new(SiteRef::WATTPAD, &n.to_string()).unwrap()
}

/// Link AO3 work `n` to the library's work of the same number, as adding its link does.
async fn known(links: &dyn WorkLinks, n: u64) {
    assert_eq!(
        links
            .work_for_or_create(&Source::from_ao3(ao3(n)), t(0))
            .await
            .unwrap(),
        work(n)
    );
}

const POLICY: RetryPolicy = RetryPolicy {
    max_attempts: 3,
    base: Duration::from_secs(60),
    cap: Duration::from_secs(3600),
};

/// Run every [`JobRepository`] contract against fresh instances from `make`.
pub async fn job_repository<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn JobRepository>>,
{
    enqueue_creates_a_queued_job(&*make().await).await;
    enqueue_is_idempotent_while_active(&*make().await).await;
    finished_work_can_be_enqueued_again(&*make().await).await;
    claim_respects_due_time_and_order(&*make().await).await;
    claim_marks_running_exactly_once(&*make().await).await;
    save_and_get_roundtrip(&*make().await).await;
    save_of_unknown_job_is_not_found(&*make().await).await;
    a_work_and_a_series_with_the_same_number_are_different_targets(&*make().await).await;
    a_forced_retry_survives_storage_and_claiming(&*make().await).await;
    recover_requeues_only_running_jobs(&*make().await).await;
    a_success_resolves_the_earlier_failures_of_its_target(&*make().await).await;
    list_matches_the_filter_definitions_and_pages(&*make().await).await;
    counts_agree_with_the_listing(&*make().await).await;
    save_rejects_a_second_active_job_for_one_work(&*make().await).await;
    logs_are_per_job_and_ordered(&*make().await).await;
    concurrent_claims_never_double_deliver(make().await).await;
}

async fn enqueue_creates_a_queued_job(repo: &dyn JobRepository) {
    let EnqueueOutcome::Created(job) = repo
        .enqueue(Target::Work(work(1)), JobSource::Mail, t(10))
        .await
        .unwrap()
    else {
        panic!("first enqueue must create");
    };
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(
        (job.attempt, job.next_attempt_at, job.created_at),
        (0, t(10), t(10))
    );
    assert_eq!(job.source, JobSource::Mail);
    assert_eq!(repo.get(job.id).await.unwrap(), Some(job));
    assert_eq!(repo.get(JobId::new(9_999_999)).await.unwrap(), None);
}

async fn enqueue_is_idempotent_while_active(repo: &dyn JobRepository) {
    let EnqueueOutcome::Created(first) = repo
        .enqueue(Target::Work(work(1)), JobSource::Mail, t(10))
        .await
        .unwrap()
    else {
        panic!("must create");
    };
    assert_eq!(
        repo.enqueue(Target::Work(work(1)), JobSource::Manual, t(11))
            .await
            .unwrap(),
        EnqueueOutcome::AlreadyActive(first.id),
        "queued duplicate"
    );
    let running = repo.claim_next(t(12)).await.unwrap().unwrap();
    assert_eq!(running.id, first.id);
    assert_eq!(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(13))
            .await
            .unwrap(),
        EnqueueOutcome::AlreadyActive(first.id),
        "running duplicate"
    );
    let EnqueueOutcome::Created(other) = repo
        .enqueue(Target::Work(work(2)), JobSource::Mail, t(14))
        .await
        .unwrap()
    else {
        panic!("a different work is independent");
    };
    assert_ne!(other.id, first.id);
}

async fn finished_work_can_be_enqueued_again(repo: &dyn JobRepository) {
    let EnqueueOutcome::Created(_) = repo
        .enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
        .await
        .unwrap()
    else {
        panic!("must create");
    };
    let mut job = repo.claim_next(t(2)).await.unwrap().unwrap();
    job.succeed(t(3)).unwrap();
    repo.save(&job).await.unwrap();
    let EnqueueOutcome::Created(again) = repo
        .enqueue(Target::Work(work(1)), JobSource::Mail, t(4))
        .await
        .unwrap()
    else {
        panic!("a finished job must not block a new one (an author may update a work)");
    };
    assert_ne!(again.id, job.id);
}

async fn claim_respects_due_time_and_order(repo: &dyn JobRepository) {
    assert_eq!(repo.claim_next(t(100)).await.unwrap(), None, "empty queue");
    let later = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(50))
            .await
            .unwrap(),
    );
    let sooner = unwrap_created(
        repo.enqueue(Target::Work(work(2)), JobSource::Mail, t(20))
            .await
            .unwrap(),
    );
    let tied = unwrap_created(
        repo.enqueue(Target::Work(work(3)), JobSource::Mail, t(20))
            .await
            .unwrap(),
    );

    assert_eq!(
        repo.claim_next(t(10)).await.unwrap(),
        None,
        "nothing is due yet"
    );
    assert_eq!(
        repo.claim_next(t(30)).await.unwrap().unwrap().id,
        sooner.id,
        "oldest due first"
    );
    assert_eq!(
        repo.claim_next(t(30)).await.unwrap().unwrap().id,
        tied.id,
        "ties go by id"
    );
    assert_eq!(
        repo.claim_next(t(30)).await.unwrap(),
        None,
        "the later job is not due"
    );
    assert_eq!(repo.claim_next(t(50)).await.unwrap().unwrap().id, later.id);
}

async fn claim_marks_running_exactly_once(repo: &dyn JobRepository) {
    let queued = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let claimed = repo.claim_next(t(5)).await.unwrap().unwrap();
    assert_eq!(claimed.id, queued.id);
    assert_eq!(claimed.state, JobState::Running);
    assert_eq!(claimed.updated_at, t(5));
    assert_eq!(
        repo.get(queued.id).await.unwrap().unwrap().state,
        JobState::Running
    );
    assert_eq!(
        repo.claim_next(t(6)).await.unwrap(),
        None,
        "a running job is not claimable"
    );
}

async fn save_and_get_roundtrip(repo: &dyn JobRepository) {
    unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Manual, t(1))
            .await
            .unwrap(),
    );
    let mut job = repo.claim_next(t(2)).await.unwrap().unwrap();
    job.fail(
        t(3),
        FailureKind::Transient,
        "boom: \"quoted\" \u{1F4A5}\nline2".into(),
        &POLICY,
        0.5,
    )
    .unwrap();
    repo.save(&job).await.unwrap();
    let stored = repo.get(job.id).await.unwrap().unwrap();
    assert_eq!(stored, job);
    assert_eq!(stored.state, JobState::Queued);
    assert_eq!((stored.attempt, stored.tries), (1, 1));
    assert_eq!(
        stored.last_error.as_deref(),
        Some("boom: \"quoted\" \u{1F4A5}\nline2")
    );
    assert!(
        stored.next_attempt_at > t(3),
        "back-off schedules the retry in the future"
    );
    assert_eq!(
        repo.claim_next(t(3)).await.unwrap(),
        None,
        "not due until the back-off elapses"
    );
    assert!(
        repo.claim_next(stored.next_attempt_at)
            .await
            .unwrap()
            .is_some()
    );
}

async fn a_forced_retry_survives_storage_and_claiming(repo: &dyn JobRepository) {
    let mut job = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    assert!(!job.force, "a new job is not forced");
    job = repo.claim_next(t(2)).await.unwrap().unwrap();
    job.succeed(t(3)).unwrap();
    repo.save(&job).await.unwrap();

    job.force_retry(t(4)).unwrap();
    repo.save(&job).await.unwrap();
    assert_eq!(repo.get(job.id).await.unwrap().unwrap(), job);
    let mut claimed = repo.claim_next(t(4)).await.unwrap().unwrap();
    assert!(claimed.force, "the worker must see the flag");

    claimed.succeed(t(5)).unwrap();
    repo.save(&claimed).await.unwrap();
    assert!(!repo.get(job.id).await.unwrap().unwrap().force);
}

async fn a_work_and_a_series_with_the_same_number_are_different_targets(repo: &dyn JobRepository) {
    let series = Target::Series(SeriesId::new(1).unwrap());
    let as_work = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let as_series = unwrap_created(repo.enqueue(series, JobSource::Manual, t(2)).await.unwrap());
    assert_eq!(
        repo.get(as_series.id).await.unwrap().unwrap().target,
        series
    );
    assert_eq!(
        repo.enqueue(series, JobSource::Manual, t(3)).await.unwrap(),
        EnqueueOutcome::AlreadyActive(as_series.id)
    );
    let first = repo.claim_next(t(5)).await.unwrap().unwrap();
    assert_eq!(
        (first.id, first.target),
        (as_work.id, Target::Work(work(1)))
    );
}

async fn save_of_unknown_job_is_not_found(repo: &dyn JobRepository) {
    let ghost = fanfold_domain::job::Job::new(JobId::new(424_242), work(9), JobSource::Mail, t(1));
    assert_eq!(repo.save(&ghost).await, Err(RepoError::NotFound(ghost.id)));
}

/// Enqueue, claim and finish one job for `target`: succeeded, or failed for good.
async fn finish(repo: &dyn JobRepository, target: Target, succeed: bool, now: Timestamp) -> Job {
    let id = unwrap_created(repo.enqueue(target, JobSource::Mail, now).await.unwrap()).id;
    let mut job = claim_specific(repo, id, now).await;
    if succeed {
        job.succeed(now).unwrap();
    } else {
        job.fail(now, FailureKind::Permanent, "gone".into(), &POLICY, 0.5)
            .unwrap();
    }
    repo.save(&job).await.unwrap();
    job
}

async fn a_success_resolves_the_earlier_failures_of_its_target(repo: &dyn JobRepository) {
    let failed = finish(repo, Target::Work(work(1)), false, t(10)).await;
    let other_work = finish(repo, Target::Work(work(2)), false, t(11)).await;
    let same_number_series = finish(
        repo,
        Target::Series(SeriesId::new(1).unwrap()),
        false,
        t(12),
    )
    .await;
    let fixed = finish(repo, Target::Work(work(1)), true, t(20)).await;

    let get = |id| async move { repo.get(id).await.unwrap().unwrap() };
    assert_eq!(get(failed.id).await.resolved_by, Some(fixed.id));
    assert_eq!(
        get(failed.id).await.state,
        JobState::Failed,
        "history is kept"
    );
    assert_eq!(get(other_work.id).await.resolved_by, None);
    assert_eq!(get(same_number_series.id).await.resolved_by, None);
    assert_eq!(get(fixed.id).await.resolved_by, None);

    let still_failed: Vec<_> = repo
        .list(JobFilter::Failed, 100, 0)
        .await
        .unwrap()
        .iter()
        .map(|j| j.id)
        .collect();
    assert_eq!(still_failed, [same_number_series.id, other_work.id]);
    let counts = repo.counts().await.unwrap();
    assert_eq!((counts.failed, counts.resolved), (2, 1));

    // A stale copy saved while still failed cannot undo the resolution...
    repo.save(&failed).await.unwrap();
    assert_eq!(get(failed.id).await.resolved_by, Some(fixed.id));
    // ...but retrying it makes it an ordinary job again.
    let mut retried = get(failed.id).await;
    retried.retry(t(30)).unwrap();
    assert_eq!(retried.resolved_by, None);
    retried.resolved_by = Some(fixed.id);
    repo.save(&retried).await.unwrap();
    assert_eq!(
        get(failed.id).await.resolved_by,
        None,
        "only failed jobs are resolved"
    );
}

async fn recover_requeues_only_running_jobs(repo: &dyn JobRepository) {
    let orphan = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let waiting = unwrap_created(
        repo.enqueue(Target::Work(work(2)), JobSource::Mail, t(500))
            .await
            .unwrap(),
    );
    let mut done = unwrap_created(
        repo.enqueue(Target::Work(work(3)), JobSource::Mail, t(2))
            .await
            .unwrap(),
    );
    assert_eq!(repo.claim_next(t(10)).await.unwrap().unwrap().id, orphan.id);
    done = {
        let claimed = repo.claim_next(t(10)).await.unwrap().unwrap();
        assert_eq!(claimed.id, done.id);
        let mut claimed = claimed;
        claimed.succeed(t(11)).unwrap();
        repo.save(&claimed).await.unwrap();
        claimed
    };

    assert_eq!(repo.recover_orphans(t(20)).await.unwrap(), 1);
    let revived = repo.get(orphan.id).await.unwrap().unwrap();
    assert_eq!(
        (revived.state, revived.next_attempt_at),
        (JobState::Queued, t(20))
    );
    assert_eq!(
        repo.get(waiting.id).await.unwrap().unwrap().state,
        JobState::Queued
    );
    assert_eq!(
        repo.get(done.id).await.unwrap().unwrap().state,
        JobState::Succeeded
    );
    assert_eq!(repo.recover_orphans(t(21)).await.unwrap(), 0, "idempotent");
}

/// Build a repository holding one job in every interesting state.
async fn populate(repo: &dyn JobRepository) -> Vec<JobId> {
    let mut ids = Vec::new();
    let mut at = 10;
    let mut next = |step: i64| {
        at += step;
        t(at)
    };
    // queued, never failed
    ids.push(
        unwrap_created(
            repo.enqueue(Target::Work(work(1)), JobSource::Mail, next(1))
                .await
                .unwrap(),
        )
        .id,
    );
    // succeeded
    let id = unwrap_created(
        repo.enqueue(Target::Work(work(2)), JobSource::Mail, next(1))
            .await
            .unwrap(),
    )
    .id;
    let mut job = claim_specific(repo, id, next(1)).await;
    job.succeed(next(1)).unwrap();
    repo.save(&job).await.unwrap();
    ids.push(id);
    // failed for good
    let id = unwrap_created(
        repo.enqueue(Target::Work(work(3)), JobSource::Manual, next(1))
            .await
            .unwrap(),
    )
    .id;
    let mut job = claim_specific(repo, id, next(1)).await;
    job.fail(next(1), FailureKind::Permanent, "gone".into(), &POLICY, 0.5)
        .unwrap();
    repo.save(&job).await.unwrap();
    ids.push(id);
    // queued again after a failure
    let id = unwrap_created(
        repo.enqueue(Target::Work(work(4)), JobSource::Mail, next(1))
            .await
            .unwrap(),
    )
    .id;
    let mut job = claim_specific(repo, id, next(1)).await;
    job.fail(next(1), FailureKind::Transient, "oops".into(), &POLICY, 0.5)
        .unwrap();
    repo.save(&job).await.unwrap();
    ids.push(id);
    // running
    let id = unwrap_created(
        repo.enqueue(Target::Work(work(5)), JobSource::Mail, next(1))
            .await
            .unwrap(),
    )
    .id;
    claim_specific(repo, id, next(1)).await;
    ids.push(id);
    // cancelled
    let id = unwrap_created(
        repo.enqueue(Target::Work(work(6)), JobSource::Mail, next(1))
            .await
            .unwrap(),
    )
    .id;
    let mut job = repo.get(id).await.unwrap().unwrap();
    job.cancel(next(1)).unwrap();
    repo.save(&job).await.unwrap();
    ids.push(id);
    // failed, then fixed by a later job
    ids.push(finish(repo, Target::Work(work(7)), false, next(1)).await.id);
    ids.push(finish(repo, Target::Work(work(7)), true, next(1)).await.id);
    ids
}

/// Claim until `id` comes up, putting the others back untouched.
async fn claim_specific(repo: &dyn JobRepository, id: JobId, now: Timestamp) -> Job {
    let mut others = Vec::new();
    let found = loop {
        let job = repo
            .claim_next(now)
            .await
            .unwrap()
            .expect("target job must be due");
        if job.id == id {
            break job;
        }
        others.push(job);
    };
    for mut other in others {
        let at = other.updated_at;
        other.requeue_orphan(at).unwrap();
        repo.save(&other).await.unwrap();
    }
    found
}

async fn list_matches_the_filter_definitions_and_pages(repo: &dyn JobRepository) {
    let ids = populate(repo).await;
    let mut all = Vec::new();
    for id in &ids {
        all.push(repo.get(*id).await.unwrap().unwrap());
    }
    all.sort_by_key(|j| std::cmp::Reverse((j.updated_at, j.id)));

    for filter in JobFilter::ALL {
        let expected: Vec<_> = all
            .iter()
            .filter(|j| filter.matches(j))
            .map(|j| j.id)
            .collect();
        let got: Vec<_> = repo
            .list(filter, 100, 0)
            .await
            .unwrap()
            .iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(got, expected, "filter {filter:?}");
    }
    let everything: Vec<_> = all.iter().map(|j| j.id).collect();
    let page = |limit, offset| async move {
        repo.list(JobFilter::All, limit, offset)
            .await
            .unwrap()
            .iter()
            .map(|j| j.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(page(2, 0).await, everything[..2]);
    assert_eq!(page(2, 2).await, everything[2..4]);
    assert_eq!(page(2, 4).await, everything[4..6]);
    assert_eq!(page(4, 6).await, everything[6..]);
    assert_eq!(page(100, 8).await, Vec::new(), "past the end");
    assert_eq!(page(0, 0).await, Vec::new(), "limit 0");
}

async fn counts_agree_with_the_listing(repo: &dyn JobRepository) {
    assert_eq!(repo.counts().await.unwrap(), JobCounts::default());
    populate(repo).await;
    let len = |filter| async move { repo.list(filter, 100, 0).await.unwrap().len() as u64 };
    let counts = repo.counts().await.unwrap();
    assert_eq!(counts.retrying, len(JobFilter::Retrying).await);
    assert_eq!(counts.failed, len(JobFilter::Failed).await);
    assert_eq!(
        counts.succeeded + counts.failed + counts.resolved + counts.cancelled,
        len(JobFilter::Finished).await
    );
    assert_eq!(counts.succeeded, len(JobFilter::Succeeded).await);
    assert_eq!(
        counts.queued + counts.running + counts.retrying,
        len(JobFilter::Active).await
    );
    assert_eq!(
        (
            counts.queued,
            counts.running,
            counts.retrying,
            counts.succeeded,
            counts.failed,
            counts.resolved,
            counts.cancelled
        ),
        (1, 1, 1, 2, 1, 1, 1)
    );
}

async fn save_rejects_a_second_active_job_for_one_work(repo: &dyn JobRepository) {
    let first = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let mut failed = claim_specific(repo, first.id, t(2)).await;
    failed
        .fail(t(3), FailureKind::Permanent, "x".into(), &POLICY, 0.5)
        .unwrap();
    repo.save(&failed).await.unwrap();
    // The work is queued again (say, by a new email) while the old job is Failed.
    let second = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(4))
            .await
            .unwrap(),
    );

    // Retrying the old job would make two active jobs for one work.
    failed.retry(t(5)).unwrap();
    assert!(matches!(
        repo.save(&failed).await,
        Err(RepoError::Conflict(_))
    ));
    assert_eq!(
        repo.get(first.id).await.unwrap().unwrap().state,
        JobState::Failed,
        "unchanged"
    );
    assert_eq!(
        repo.get(second.id).await.unwrap().unwrap().state,
        JobState::Queued
    );
}

/// Run the [`EventSource`] contract: changes are announced.
pub async fn event_source<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = (Arc<dyn JobRepository>, Arc<dyn EventSource>)>,
{
    use tokio::sync::broadcast::{Receiver, error::RecvError};

    async fn expect(rx: &mut Receiver<Event>, wanted: Event) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(event)) if event == wanted => return,
                Ok(Ok(_) | Err(RecvError::Lagged(_))) => {}
                other => panic!("never saw {wanted:?}: {other:?}"),
            }
        }
    }

    let (repo, events) = make().await;
    let mut rx = events.subscribe();

    let job = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    expect(&mut rx, Event::JobChanged(job.id)).await;

    let entry = LogEntry {
        at: t(2),
        attempt: 0,
        level: LogLevel::Info,
        message: "hi".into(),
    };
    repo.append_log(job.id, &entry).await.unwrap();
    expect(&mut rx, Event::LogAppended(job.id)).await;

    let mut claimed = repo.claim_next(t(3)).await.unwrap().unwrap();
    expect(&mut rx, Event::JobChanged(job.id)).await;
    claimed.succeed(t(4)).unwrap();
    repo.save(&claimed).await.unwrap();
    expect(&mut rx, Event::JobChanged(job.id)).await;
}

async fn logs_are_per_job_and_ordered(repo: &dyn JobRepository) {
    let a = unwrap_created(
        repo.enqueue(Target::Work(work(1)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let b = unwrap_created(
        repo.enqueue(Target::Work(work(2)), JobSource::Mail, t(1))
            .await
            .unwrap(),
    );
    let entry = |secs, message: &str| LogEntry {
        at: t(secs),
        attempt: 2,
        level: LogLevel::Warn,
        message: message.to_owned(),
    };
    repo.append_log(a.id, &entry(1, "first")).await.unwrap();
    repo.append_log(b.id, &entry(2, "other job")).await.unwrap();
    repo.append_log(a.id, &entry(3, "second \u{2603}\nmultiline"))
        .await
        .unwrap();
    assert_eq!(
        repo.logs(a.id).await.unwrap(),
        [entry(1, "first"), entry(3, "second \u{2603}\nmultiline")]
    );
    assert_eq!(repo.logs(b.id).await.unwrap(), [entry(2, "other job")]);
    assert_eq!(repo.logs(JobId::new(777_777)).await.unwrap(), Vec::new());
    assert!(
        repo.append_log(JobId::new(777_777), &entry(4, "x"))
            .await
            .is_err()
    );
}

async fn concurrent_claims_never_double_deliver(repo: Arc<dyn JobRepository>) {
    const JOBS: u64 = 40;
    for n in 1..=JOBS {
        unwrap_created(
            repo.enqueue(Target::Work(work(n)), JobSource::Mail, t(1))
                .await
                .unwrap(),
        );
    }
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let repo = Arc::clone(&repo);
        tasks.push(tokio::spawn(async move {
            let mut mine = Vec::new();
            while let Some(job) = repo.claim_next(t(100)).await.unwrap() {
                mine.push(job.id);
            }
            mine
        }));
    }
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    all.sort();
    let before = all.len();
    all.dedup();
    assert_eq!(before, all.len(), "a job was delivered twice");
    assert_eq!(all.len() as u64, JOBS, "a job was lost");
}

fn unwrap_created(outcome: EnqueueOutcome) -> fanfold_domain::job::Job {
    match outcome {
        EnqueueOutcome::Created(job) => job,
        EnqueueOutcome::AlreadyActive(id) => panic!("expected a new job, found active {id}"),
    }
}

/// What the library listing reads from: the books, and the recorded metadata.
pub trait LibraryFixture: BookCatalog + MetadataStore + LibraryCatalog + WorkLinks {}
impl<T: BookCatalog + MetadataStore + LibraryCatalog + WorkLinks> LibraryFixture for T {}

/// The metadata store, with the links that map a series listing's AO3 numbers to works.
pub trait MetadataFixture: MetadataStore + WorkLinks {}
impl<T: MetadataStore + WorkLinks> MetadataFixture for T {}

/// Run every [`LibraryCatalog`] contract against fresh instances from `make`.
pub async fn library_catalog<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn LibraryFixture>>,
{
    the_shelf_has_every_book_with_its_latest_metadata(&*make().await).await;
    the_revision_moves_whenever_the_shelf_may_have_changed(&*make().await).await;
    the_series_shelf_has_followed_series_and_those_of_books(&*make().await).await;
}

fn book(n: u64, title: &str, at: i64) -> BookRecord {
    BookRecord {
        work: work(n),
        file_name: format!("single/somebody/{title} {n}.epub"),
        title: title.into(),
        updated_at: t(at),
    }
}

/// Three books and one observed work without a book:
/// 1 "Alpha Light" by zed: complete (3/3), 1,000 words, updated 2026-10-01, part 1 of series
///   77, with one more (freeform) tag;
/// 2 "beta tide" by Amy: in progress (2/?), 5,000 words, updated 2026-10-20, in no series;
/// 3 "Gamma (saved)": a book whose work was never observed;
/// 4: observed (in series 2000001), but never downloaded.
async fn small_library(store: &dyn LibraryFixture) {
    let mut alpha = observed_work(1);
    alpha.facts.title = "Alpha Light".into();
    alpha.facts.byline = "zed".into();
    alpha.facts.chapters_posted = 3;
    alpha.facts.chapters_total = Some(3);
    alpha.facts.words = 1_000;
    alpha.facts.updated_on = Some(jiff_date(2026, 10, 1));
    alpha.authors = vec![Author {
        user: "zed".into(),
        pseud: "Zed Writes".into(),
    }];
    alpha.tags.push(Tag {
        kind: TagKind::Freeform,
        name: "Slow Burn".into(),
    });
    alpha.series = vec![SeriesPart {
        id: series_id(77),
        name: "A Test Saga".into(),
        part: Some(1),
    }];
    alpha.stats.kudos = Some(5);
    store.record_work(&alpha, t(100), None).await.unwrap();
    // A later visit: only the counters moved.
    alpha.stats.kudos = Some(9);
    store.record_work(&alpha, t(200), None).await.unwrap();

    let mut beta = observed_work(2);
    beta.facts.title = "beta tide".into();
    beta.facts.byline = "Amy".into();
    beta.facts.chapters_posted = 2;
    beta.facts.chapters_total = None;
    beta.facts.words = 5_000;
    beta.facts.updated_on = Some(jiff_date(2026, 10, 20));
    beta.series = vec![];
    store.record_work(&beta, t(150), None).await.unwrap();

    store
        .record_work(&observed_work(4), t(160), None)
        .await
        .unwrap();

    for b in [
        book(1, "Alpha Light", 210),
        book(2, "beta tide", 160),
        book(3, "Gamma (saved)", 170),
    ] {
        store.upsert(&b).await.unwrap();
    }
}

async fn the_shelf_has_every_book_with_its_latest_metadata(store: &dyn LibraryFixture) {
    assert_eq!(store.shelf().await.unwrap(), vec![], "an empty library");

    small_library(store).await;
    known(store, 1).await;
    store.link(work(1), &story(9), t(1)).await.unwrap();
    let shelf = store.shelf().await.unwrap();
    assert_eq!(
        shelf.iter().map(|e| e.book.work.get()).collect::<Vec<_>>(),
        [1, 2, 3],
        "every book, in work order; work 4 has none"
    );

    let alpha = store.entry(work(1)).await.unwrap().expect("listed");
    assert_eq!(alpha, shelf[0], "entry() is the shelf's entry");
    assert_eq!(alpha.book, book(1, "Alpha Light", 210));
    assert_eq!(alpha.title(), "Alpha Light");
    assert_eq!(alpha.complete(), Some(true));
    assert_eq!(
        alpha.authors,
        vec![Author {
            user: "zed".into(),
            pseud: "Zed Writes".into()
        }]
    );
    let mut tags = observed_work(1).tags;
    tags.push(Tag {
        kind: TagKind::Freeform,
        name: "Slow Burn".into(),
    });
    assert_eq!(alpha.tags, tags, "every current tag, in AO3's order");
    assert_eq!(
        alpha.tags_of(TagKind::Fandom).collect::<Vec<_>>(),
        ["Original Work"]
    );
    assert_eq!(alpha.series[0].name, "A Test Saga");
    assert_eq!(alpha.stats.kudos, Some(9), "the latest counters");
    assert_eq!(alpha.last_checked, Some(t(200)));
    assert_eq!(
        alpha.sites,
        vec![SiteRef::AO3, SiteRef::WATTPAD],
        "each site once, in the order linked"
    );

    let beta = &shelf[1];
    assert_eq!(
        beta.complete(),
        Some(false),
        "a total of \"?\" is in progress"
    );
    assert_eq!(beta.series, vec![]);

    let gamma = store.entry(work(3)).await.unwrap().expect("listed");
    assert_eq!(gamma.facts, None, "never observed");
    assert_eq!(
        gamma.title(),
        "Gamma (saved)",
        "falls back to the book's title"
    );
    assert_eq!(gamma.complete(), None);
    assert_eq!((gamma.authors.len(), gamma.tags.len()), (0, 0));
    assert_eq!(gamma.stats, WorkStats::default());
    assert_eq!(gamma.last_checked, None);

    assert_eq!(
        store.entry(work(4)).await.unwrap(),
        None,
        "no book, not listed"
    );
}

async fn the_revision_moves_whenever_the_shelf_may_have_changed(store: &dyn LibraryFixture) {
    let first = store.revision().await.unwrap();
    assert_eq!(
        store.revision().await.unwrap(),
        first,
        "asking again changes nothing"
    );
    let mut seen = vec![first];
    let mut moved = |r: LibraryRevision, what: &str| {
        assert!(!seen.contains(&r), "the revision did not move: {what}");
        seen.push(r);
    };

    store.upsert(&book(1, "One", 10)).await.unwrap();
    moved(store.revision().await.unwrap(), "a book saved");
    store.upsert(&book(1, "One", 20)).await.unwrap();
    moved(store.revision().await.unwrap(), "a book saved again");

    let mut one = observed_work(1);
    store.record_work(&one, t(30), None).await.unwrap();
    moved(store.revision().await.unwrap(), "its work observed");
    one.stats.kudos = Some(77);
    store.record_work(&one, t(40), None).await.unwrap();
    moved(store.revision().await.unwrap(), "only its counters moved");

    store
        .follow_series(series_id(5), FollowSource::Manual, t(50))
        .await
        .unwrap();
    moved(store.revision().await.unwrap(), "a series followed");
    store
        .record_series(
            &SeriesMetadata {
                series: series_id(5),
                facts: SeriesFacts {
                    name: "Five".into(),
                    summary_html: String::new(),
                    complete: Some(false),
                    works: vec![ao3(1)],
                },
                raw: serde_json::json!({}),
            },
            t(60),
            None,
        )
        .await
        .unwrap();
    moved(store.revision().await.unwrap(), "a series listed");
    store.unfollow_series(series_id(5)).await.unwrap();
    moved(store.revision().await.unwrap(), "a series unfollowed");

    known(store, 1).await;
    moved(store.revision().await.unwrap(), "a link added");
    store.link(work(1), &story(9), t(70)).await.unwrap();
    moved(store.revision().await.unwrap(), "a link added");

    store.remove(work(1)).await.unwrap();
    moved(store.revision().await.unwrap(), "a book deleted");
}

async fn the_series_shelf_has_followed_series_and_those_of_books(store: &dyn LibraryFixture) {
    assert_eq!(store.series_shelf().await.unwrap(), vec![]);
    small_library(store).await;

    // Series 2000001 is only named by work 4, which has no book: not on the shelf.
    assert_eq!(
        store.series_shelf().await.unwrap(),
        vec![SeriesShelf {
            id: series_id(77),
            name: "A Test Saga".into(),
            summary_html: String::new(),
            complete: None,
            listed: vec![],
            followed: false,
        }],
        "a book's series, never listed: named by the book's page"
    );

    store
        .follow_series(series_id(2_000_001), FollowSource::Mail, t(300))
        .await
        .unwrap();
    // Works 4 and 1 are known to the library; AO3's work 9 is not.
    known(store, 4).await;
    known(store, 1).await;
    store
        .record_series(
            &SeriesMetadata {
                series: series_id(2_000_001),
                facts: SeriesFacts {
                    name: "The Harbor Saga (listed)".into(),
                    summary_html: "<p>Sea.</p>".into(),
                    complete: Some(true),
                    works: vec![ao3(4), ao3(1), ao3(9)],
                },
                raw: serde_json::json!({}),
            },
            t(310),
            None,
        )
        .await
        .unwrap();
    let shelf = store.series_shelf().await.unwrap();
    assert_eq!(shelf.len(), 2);
    assert_eq!(
        shelf[1],
        SeriesShelf {
            id: series_id(2_000_001),
            name: "The Harbor Saga (listed)".into(),
            summary_html: "<p>Sea.</p>".into(),
            complete: Some(true),
            listed: vec![
                SeriesWork {
                    ao3: ao3(4),
                    work: Some(work(4)),
                    title: Some("The Keeper and the Logbook".into())
                },
                SeriesWork {
                    ao3: ao3(1),
                    work: Some(work(1)),
                    title: Some("Alpha Light".into())
                },
                SeriesWork {
                    ao3: ao3(9),
                    work: None,
                    title: None
                },
            ],
            followed: true,
        },
        "followed and listed: its listing, with the titles of the works ever observed"
    );
}

/// Run every [`BookCatalog`] contract against fresh instances from `make`.
pub async fn book_catalog<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn BookCatalog>>,
{
    let removable = make().await;
    assert!(
        !removable.remove(work(3)).await.unwrap(),
        "nothing to remove"
    );
    removable
        .upsert(&BookRecord {
            work: work(3),
            file_name: "single/A/T 3.epub".into(),
            title: "T".into(),
            updated_at: t(1),
        })
        .await
        .unwrap();
    assert!(removable.remove(work(3)).await.unwrap());
    assert_eq!(removable.get(work(3)).await.unwrap(), None);
    assert!(removable.titles(&[work(3)]).await.unwrap().is_empty());

    let catalog = make().await;
    assert_eq!(catalog.get(work(1)).await.unwrap(), None);
    let record = BookRecord {
        work: work(1),
        file_name: "A Title [1].epub".into(),
        title: "A Title".into(),
        updated_at: t(5),
    };
    catalog.upsert(&record).await.unwrap();
    assert_eq!(catalog.get(work(1)).await.unwrap(), Some(record.clone()));
    assert_eq!(catalog.get(work(2)).await.unwrap(), None);

    let retitled = BookRecord {
        title: "New Title".into(),
        updated_at: t(9),
        ..record.clone()
    };
    catalog.upsert(&retitled).await.unwrap();
    assert_eq!(
        catalog.get(work(1)).await.unwrap(),
        Some(retitled.clone()),
        "upsert replaces the title"
    );

    // The path is chosen once. A later upsert naming a different file must not move
    // the book: e-readers key reading progress on it.
    let moved = BookRecord {
        file_name: "Different [1].epub".into(),
        title: "Newer".into(),
        ..retitled
    };
    catalog.upsert(&moved).await.unwrap();
    let stored = catalog.get(work(1)).await.unwrap().unwrap();
    assert_eq!(
        stored.file_name, "A Title [1].epub",
        "file_name is immutable once recorded"
    );
    assert_eq!(stored.title, "Newer");

    // Titles are looked up in bulk; unknown works are simply absent.
    let second = BookRecord {
        work: work(2),
        file_name: "Other [2].epub".into(),
        title: "Other".into(),
        updated_at: t(1),
    };
    catalog.upsert(&second).await.unwrap();
    let titles = catalog.titles(&[work(1), work(2), work(3)]).await.unwrap();
    assert_eq!(titles.len(), 2);
    assert_eq!(titles[&work(1)], "Newer");
    assert_eq!(titles[&work(2)], "Other");
    assert!(catalog.titles(&[]).await.unwrap().is_empty());
}

/// Run the [`WorkLinks`] contract against fresh instances from `make`.
pub async fn work_links<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn WorkLinks>>,
{
    let links = make().await;
    let first = Source::from_ao3(ao3(10_000_001));
    let wattpad = story(i64::MAX as u64);
    let other = story(55);
    assert_eq!(links.work_for(&first).await.unwrap(), None);
    assert_eq!(links.sources(work(10_000_001)).await.unwrap(), vec![]);

    // A work first added from AO3 is numbered after it; anything else is allocated.
    let keeper = links.work_for_or_create(&first, t(1)).await.unwrap();
    assert_eq!(keeper, work(10_000_001));
    assert_eq!(
        links.work_for_or_create(&first, t(2)).await.unwrap(),
        keeper
    );
    assert_eq!(links.work_for(&first).await.unwrap(), Some(keeper));
    let fresh = links.work_for_or_create(&other, t(3)).await.unwrap();
    assert!(fresh.get() >= FIRST_ALLOCATED, "{fresh}");
    let next = links
        .work_for_or_create(&Source::from_ao3(ao3(FIRST_ALLOCATED + 5)), t(4))
        .await
        .unwrap();
    assert!(
        next > fresh,
        "an AO3 number in the allocated range is not taken as is"
    );

    // More sources for a work; a source never belongs to two works.
    links.link(keeper, &wattpad, t(5)).await.unwrap();
    links.link(keeper, &wattpad, t(6)).await.unwrap();
    assert_eq!(links.work_for(&wattpad).await.unwrap(), Some(keeper));
    assert_eq!(
        links.sources(keeper).await.unwrap(),
        vec![first.clone(), wattpad.clone()]
    );
    assert!(matches!(
        links.link(fresh, &wattpad, t(7)).await,
        Err(RepoError::Conflict(_))
    ));
    assert_eq!(links.sources(fresh).await.unwrap(), vec![other.clone()]);

    // The preferred source: none until chosen, one of the work's own, replaced by the next.
    assert_eq!(links.preferred(keeper).await.unwrap(), None);
    let chosen = SourceRecord {
        source: wattpad,
        changed_at: t(8),
    };
    links.set_preferred(keeper, &chosen).await.unwrap();
    assert_eq!(links.preferred(keeper).await.unwrap(), Some(chosen));
    assert_eq!(links.preferred(fresh).await.unwrap(), None);
    assert!(matches!(
        links
            .set_preferred(
                keeper,
                &SourceRecord {
                    source: other,
                    changed_at: t(9),
                },
            )
            .await,
        Err(RepoError::Conflict(_))
    ));
    let back = SourceRecord {
        source: first,
        changed_at: t(10),
    };
    links.set_preferred(keeper, &back).await.unwrap();
    assert_eq!(links.preferred(keeper).await.unwrap(), Some(back));
}

/// Run the [`CursorStore`] contract against fresh instances from `make`.
pub async fn cursor_store<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn CursorStore>>,
{
    let store = make().await;
    assert_eq!(
        store.get("mail").await.unwrap(),
        None,
        "unknown names are absent"
    );
    store.set("mail", "state-1").await.unwrap();
    assert_eq!(store.get("mail").await.unwrap().as_deref(), Some("state-1"));
    store
        .set("mail", "state-2 \u{1F4EC}\n\"quoted\"")
        .await
        .unwrap();
    assert_eq!(
        store.get("mail").await.unwrap().as_deref(),
        Some("state-2 \u{1F4EC}\n\"quoted\""),
        "set replaces, and values are stored verbatim"
    );
    store.set("other", "x").await.unwrap();
    assert_eq!(
        store.get("mail").await.unwrap().as_deref(),
        Some("state-2 \u{1F4EC}\n\"quoted\"")
    );
    assert_eq!(
        store.get("other").await.unwrap().as_deref(),
        Some("x"),
        "names are independent"
    );
    store.set("empty", "").await.unwrap();
    assert_eq!(
        store.get("empty").await.unwrap().as_deref(),
        Some(""),
        "an empty value is not 'absent'"
    );
}

// -------------------------------------------------------------------- metadata

fn series_id(n: u64) -> SeriesId {
    SeriesId::new(n).unwrap()
}

/// A realistic observation of work 10000004 (The Harbor Saga, part 2).
#[must_use]
pub fn observed_work(n: u64) -> WorkMetadata {
    WorkMetadata {
        work: work(n),
        facts: WorkFacts {
            title: "The Keeper and the Logbook".into(),
            byline: "quillandink".into(),
            summary_html: "<p>It's now Ben Ward's second year.</p>".into(),
            language: "English".into(),
            rating: "Teen And Up Audiences".into(),
            restricted: false,
            status: "In-Progress".into(),
            published_on: Some(jiff_date(2026, 10, 8)),
            updated_on: Some(jiff_date(2026, 10, 20)),
            chapters_posted: 2,
            chapters_total: None,
            words: 120_000,
        },
        authors: vec![Author {
            user: "quillandink".into(),
            pseud: "quillandink".into(),
        }],
        tags: vec![
            Tag {
                kind: TagKind::Fandom,
                name: "Original Work".into(),
            },
            Tag {
                kind: TagKind::Relationship,
                name: "Ada Marsh/Ben Ward".into(),
            },
            Tag {
                kind: TagKind::Freeform,
                name: "Enemies to Lovers".into(),
            },
        ],
        series: vec![SeriesPart {
            id: series_id(2_000_001),
            name: "The Harbor Saga".into(),
            part: Some(2),
        }],
        chapters: vec![
            Chapter {
                number: 1,
                title: "1. First Light".into(),
                ao3_id: Some(11),
                posted_on: Some(jiff_date(2026, 10, 8)),
            },
            Chapter {
                number: 2,
                title: "2. The Logbook".into(),
                ao3_id: Some(12),
                posted_on: Some(jiff_date(2026, 10, 9)),
            },
        ],
        stats: WorkStats {
            hits: Some(100_000),
            kudos: Some(1234),
            comments: Some(1500),
            bookmarks: Some(100),
        },
        raw: serde_json::json!({"title": "The Keeper and the Logbook", "numWords": "120,000"}),
    }
}

fn jiff_date(y: i16, m: i8, d: i8) -> fanfold_domain::metadata::Date {
    fanfold_domain::metadata::Date::new(y, m, d).unwrap()
}

/// Run every [`MetadataStore`] contract against fresh instances from `make`.
pub async fn metadata_store<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn MetadataFixture>>,
{
    versions_are_written_only_for_changes(&*make().await).await;
    spans_follow_what_the_site_shows(&*make().await).await;
    the_history_tells_what_each_version_changed(&*make().await).await;
    series_are_followed_once_and_named(&*make().await).await;
    a_series_can_be_unfollowed_and_knows_its_members(&*make().await).await;
    a_series_folder_is_chosen_once(&*make().await).await;
}

async fn versions_are_written_only_for_changes(store: &dyn MetadataStore) {
    let first = observed_work(5);
    assert_eq!(store.work_state(work(5)).await.unwrap(), None);
    assert!(
        store
            .record_work(&first, t(10), None)
            .await
            .unwrap()
            .new_version
    );
    assert_eq!(
        store.work_state(work(5)).await.unwrap(),
        Some(first.state())
    );

    let mut busier = first.clone();
    busier.stats.hits = Some(200_000);
    busier.raw = serde_json::json!({"hits": "200,000"});
    assert!(
        !store
            .record_work(&busier, t(20), None)
            .await
            .unwrap()
            .new_version,
        "statistics and the raw answer alone are not a change"
    );

    let mut updated = first.clone();
    updated.facts.chapters_posted = 3;
    updated.facts.restricted = true;
    assert!(
        store
            .record_work(&updated, t(30), None)
            .await
            .unwrap()
            .new_version
    );
    assert_eq!(
        store.work_state(work(5)).await.unwrap(),
        Some(updated.state())
    );
    assert_eq!(
        store.work_state(work(6)).await.unwrap(),
        None,
        "other works are untouched"
    );
}

async fn spans_follow_what_the_site_shows(store: &dyn MetadataStore) {
    let first = observed_work(5);
    store.record_work(&first, t(10), None).await.unwrap();

    let mut retagged = first.clone();
    retagged.tags.remove(2);
    retagged.tags.insert(
        0,
        Tag {
            kind: TagKind::Freeform,
            name: "Fluff".into(),
        },
    );
    retagged.chapters[1].title = "2. The Logbook (edited)".into();
    retagged.series[0].part = Some(3);
    assert!(
        store
            .record_work(&retagged, t(20), None)
            .await
            .unwrap()
            .new_version
    );
    let state = store.work_state(work(5)).await.unwrap().unwrap();
    let mut tags = state.tags.clone();
    tags.sort_by(|a, b| a.name.cmp(&b.name));
    let mut expected = retagged.tags.clone();
    expected.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        tags, expected,
        "the removed tag is closed, the new one open"
    );
    assert_eq!(state.chapters[1].title, "2. The Logbook (edited)");
    assert_eq!(state.chapters.len(), 2);
    assert_eq!(state.series, retagged.series);

    // Reordering is not a change.
    let mut reordered = retagged.clone();
    reordered.tags.reverse();
    assert!(
        !store
            .record_work(&reordered, t(30), None)
            .await
            .unwrap()
            .new_version
    );
}

async fn the_history_tells_what_each_version_changed(store: &dyn MetadataStore) {
    assert_eq!(store.work_history(work(5)).await.unwrap(), Vec::new());
    let first = observed_work(5);
    store.record_work(&first, t(10), None).await.unwrap();
    let mut second = first.clone();
    let dropped = second.tags.remove(2);
    let fluff = Tag {
        kind: TagKind::Freeform,
        name: "Fluff".into(),
    };
    second.tags.insert(0, fluff.clone());
    second.series[0].part = Some(3);
    second.facts.chapters_posted += 1;
    store.record_work(&second, t(20), None).await.unwrap();
    // Counters only: no version.
    let mut third = second.clone();
    third.stats.kudos = Some(9_999);
    store.record_work(&third, t(30), None).await.unwrap();

    let history = store.work_history(work(5)).await.unwrap();
    assert_eq!(history.len(), 2, "{history:#?}");
    let (v1, v2) = (&history[0], &history[1]);
    assert_eq!((v1.seen_at, v2.seen_at), (t(10), t(20)));
    assert_eq!(v1.facts, first.facts);
    assert_eq!(v2.facts, second.facts);
    assert_eq!(
        v1.tags.added, first.tags,
        "the first version adds everything, in order"
    );
    assert_eq!(v1.authors.added, first.authors);
    assert_eq!(v1.chapters.added, first.chapters);
    assert!(v1.tags.removed.is_empty() && v1.series.removed.is_empty());
    assert_eq!(v2.tags.added, vec![fluff]);
    assert_eq!(v2.tags.removed, vec![dropped]);
    assert_eq!(v2.series.added, second.series);
    assert_eq!(v2.series.removed, first.series);
    assert!(v2.authors.is_empty() && v2.chapters.is_empty());
}

async fn series_are_followed_once_and_named(store: &dyn MetadataStore) {
    let (a, b, c) = (series_id(1), series_id(2), series_id(3));
    assert_eq!(
        store.followed(&[a, b, c]).await.unwrap(),
        Vec::<SeriesId>::new()
    );
    store
        .follow_series(b, FollowSource::Mail, t(5))
        .await
        .unwrap();
    store
        .follow_series(b, FollowSource::Manual, t(6))
        .await
        .unwrap();
    store
        .follow_series(a, FollowSource::Manual, t(7))
        .await
        .unwrap();
    assert_eq!(
        store.followed(&[c, b, a]).await.unwrap(),
        [b, a],
        "in the order asked"
    );

    let listing = SeriesMetadata {
        series: a,
        facts: SeriesFacts {
            name: "The Harbor Saga".into(),
            summary_html: String::new(),
            complete: Some(false),
            works: vec![ao3(1), ao3(2)],
        },
        raw: serde_json::json!({"name": "The Harbor Saga"}),
    };
    assert!(
        store
            .record_series(&listing, t(10), None)
            .await
            .unwrap()
            .new_version
    );
    assert!(
        !store
            .record_series(&listing, t(11), None)
            .await
            .unwrap()
            .new_version
    );
    let mut grown = listing.clone();
    grown.facts.works.push(ao3(3));
    assert!(
        store
            .record_series(&grown, t(12), None)
            .await
            .unwrap()
            .new_version
    );

    // Series 2000001 was never listed, but a work's page named it.
    store
        .record_work(&observed_work(5), t(13), None)
        .await
        .unwrap();
    let names = store
        .series_names(&[a, series_id(2_000_001), c])
        .await
        .unwrap();
    assert_eq!(names.get(&a).map(String::as_str), Some("The Harbor Saga"));
    assert_eq!(
        names.get(&series_id(2_000_001)).map(String::as_str),
        Some("The Harbor Saga")
    );
    assert_eq!(names.get(&c), None);
}

async fn a_series_can_be_unfollowed_and_knows_its_members(store: &dyn MetadataFixture) {
    let saga = series_id(2_000_001);
    assert!(
        !store.unfollow_series(saga).await.unwrap(),
        "never followed"
    );
    store
        .follow_series(saga, FollowSource::Manual, t(1))
        .await
        .unwrap();
    // Work 5 names the series on its page (observed_work); 7 and 5 are in its listing.
    store
        .record_work(&observed_work(5), t(2), None)
        .await
        .unwrap();
    store
        .record_series(
            &SeriesMetadata {
                series: saga,
                facts: SeriesFacts {
                    name: "The Harbor Saga".into(),
                    summary_html: String::new(),
                    complete: None,
                    works: vec![ao3(7), ao3(5), ao3(8)],
                },
                raw: serde_json::Value::Null,
            },
            t(3),
            None,
        )
        .await
        .unwrap();
    known(store, 7).await;
    known(store, 5).await;
    let mut members = store.series_members(saga).await.unwrap();
    members.sort();
    assert_eq!(
        members,
        [work(5), work(7)],
        "page and listing, no duplicates; AO3's work 8 is no work of the library"
    );
    assert_eq!(
        store.series_members(series_id(1)).await.unwrap(),
        Vec::<WorkId>::new()
    );

    assert!(store.unfollow_series(saga).await.unwrap());
    assert_eq!(
        store.followed(&[saga]).await.unwrap(),
        Vec::<SeriesId>::new()
    );
    assert!(
        !store.unfollow_series(saga).await.unwrap(),
        "already unfollowed"
    );
    store
        .follow_series(saga, FollowSource::Mail, t(9))
        .await
        .unwrap();
    assert_eq!(
        store.followed(&[saga]).await.unwrap(),
        [saga],
        "it can be followed again"
    );
}

async fn a_series_folder_is_chosen_once(store: &dyn MetadataStore) {
    let s = series_id(9);
    assert_eq!(
        store.claim_series_folder(s, "First 9").await.unwrap(),
        "First 9"
    );
    assert_eq!(
        store.claim_series_folder(s, "Renamed 9").await.unwrap(),
        "First 9"
    );
    assert_eq!(
        store.followed(&[s]).await.unwrap(),
        Vec::<SeriesId>::new(),
        "choosing a folder does not follow"
    );
}

/// `claim_next_except` passes over the jobs of paused sites: a series is AO3's, a work
/// downloads from its chosen source, else its first link, and a work with no link is
/// never passed over.
pub async fn claim_by_site<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = (Arc<dyn JobRepository>, Arc<dyn WorkLinks>)>,
{
    let (jobs, links) = make().await;
    let on_ao3 = links
        .work_for_or_create(&Source::from_ao3(ao3(1)), t(0))
        .await
        .unwrap();
    let on_wattpad = links.work_for_or_create(&story(2), t(0)).await.unwrap();
    // First on AO3, but chosen to download from Wattpad.
    let moved = links
        .work_for_or_create(&Source::from_ao3(ao3(3)), t(0))
        .await
        .unwrap();
    links.link(moved, &story(3), t(1)).await.unwrap();
    links
        .set_preferred(
            moved,
            &SourceRecord {
                source: story(3),
                changed_at: t(1),
            },
        )
        .await
        .unwrap();
    let series = Target::Series(SeriesId::new(4).unwrap());
    let unlinked = Target::Work(work(5));
    for (i, target) in [
        Target::Work(on_ao3),
        Target::Work(on_wattpad),
        Target::Work(moved),
        series,
        unlinked,
    ]
    .into_iter()
    .enumerate()
    {
        let at = t(10 + i64::try_from(i).unwrap());
        jobs.enqueue(target, JobSource::Manual, at).await.unwrap();
    }
    let now = t(100);
    let claim = |paused: &'static [SiteRef]| {
        let jobs = Arc::clone(&jobs);
        async move {
            jobs.claim_next_except(now, paused)
                .await
                .unwrap()
                .map(|job| job.target)
        }
    };
    assert_eq!(
        claim(&[SiteRef::AO3]).await,
        Some(Target::Work(on_wattpad)),
        "AO3 works and series wait"
    );
    assert_eq!(claim(&[SiteRef::AO3]).await, Some(Target::Work(moved)));
    assert_eq!(
        claim(&[SiteRef::AO3]).await,
        Some(unlinked),
        "no site: not passed over"
    );
    assert_eq!(claim(&[SiteRef::AO3, SiteRef::WATTPAD]).await, None);
    assert_eq!(claim(&[SiteRef::WATTPAD]).await, Some(Target::Work(on_ao3)));
    assert_eq!(
        jobs.claim_next(now).await.unwrap().map(|j| j.target),
        Some(series)
    );
}

/// What the update watcher reads and writes: the books, the links, and its looks.
pub trait WatchFixture: WatchStore + WorkLinks + BookCatalog {}
impl<T: WatchStore + WorkLinks + BookCatalog> WatchFixture for T {}

/// Run the [`WatchStore`] contract against fresh instances from `make`.
///
/// Works with a book are watched on the site they download from (the chosen source, else
/// the first link), and a failed look keeps what an earlier one saw.
pub async fn watch_store<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn WatchFixture>>,
{
    works_are_watched_where_they_download_from(make().await).await;
    a_failed_look_keeps_what_was_seen(make().await).await;
}

/// Five works; returns the one first added from Wattpad.
async fn watched_library(store: &dyn WatchFixture) -> WorkId {
    // 1: on AO3 only. 2: first on Wattpad. 3: first on AO3, chosen to download from Wattpad.
    // 4: on Wattpad, but no book yet. 5: first on AO3, a Wattpad copy linked but not chosen.
    known(store, 1).await;
    let on_wattpad = store.work_for_or_create(&story(2), t(0)).await.unwrap();
    known(store, 3).await;
    store.link(work(3), &story(3), t(1)).await.unwrap();
    store
        .set_preferred(
            work(3),
            &SourceRecord {
                source: story(3),
                changed_at: t(1),
            },
        )
        .await
        .unwrap();
    store.work_for_or_create(&story(4), t(0)).await.unwrap();
    known(store, 5).await;
    store.link(work(5), &story(5), t(1)).await.unwrap();
    for n in [work(1), on_wattpad, work(3), work(5)] {
        store
            .upsert(&BookRecord {
                work: n,
                file_name: format!("single/somebody/book {n}.epub"),
                title: format!("book {n}"),
                updated_at: t(5),
            })
            .await
            .unwrap();
    }

    on_wattpad
}

async fn sorted_watched(store: &dyn WatchFixture, sites: &[SiteRef]) -> Vec<Watched> {
    let mut all = store.watched(sites).await.unwrap();
    all.sort_by_key(|w| w.work);
    all
}

async fn works_are_watched_where_they_download_from(store: Arc<dyn WatchFixture>) {
    let on_wattpad = watched_library(&*store).await;
    let unseen = |work, source| Watched {
        work,
        source,
        watch: Watch::default(),
    };
    assert_eq!(
        sorted_watched(&*store, &[SiteRef::WATTPAD]).await,
        vec![unseen(work(3), story(3)), unseen(on_wattpad, story(2))],
        "only works with a book that download from Wattpad"
    );
    assert_eq!(
        sorted_watched(&*store, &[SiteRef::AO3]).await,
        vec![
            unseen(work(1), Source::from_ao3(ao3(1))),
            unseen(work(5), Source::from_ao3(ao3(5))),
        ]
    );
    assert_eq!(sorted_watched(&*store, &[]).await, Vec::new());
}

async fn a_failed_look_keeps_what_was_seen(store: Arc<dyn WatchFixture>) {
    watched_library(&*store).await;
    let after = |source: Source| {
        let store = Arc::clone(&store);
        async move {
            sorted_watched(&*store, &[SiteRef::WATTPAD])
                .await
                .into_iter()
                .find(|w| w.source == source)
                .unwrap()
                .watch
        }
    };
    let seen = PageState {
        chapters: 7,
        last_published: Some(t(50)),
        complete: false,
    };
    store
        .record_look(&story(2), Some(seen), t(60))
        .await
        .unwrap();
    assert_eq!(
        after(story(2)).await,
        Watch {
            seen: Some(seen),
            looked_at: Some(t(60)),
        }
    );
    store.record_look(&story(2), None, t(70)).await.unwrap();
    assert_eq!(
        after(story(2)).await,
        Watch {
            seen: Some(seen),
            looked_at: Some(t(70)),
        },
        "a failed look keeps what was seen"
    );
    let later = PageState {
        chapters: 8,
        last_published: None,
        complete: true,
    };
    store
        .record_look(&story(2), Some(later), t(80))
        .await
        .unwrap();
    assert_eq!(
        after(story(2)).await,
        Watch {
            seen: Some(later),
            looked_at: Some(t(80)),
        }
    );
    store.record_look(&story(3), None, t(90)).await.unwrap();
    assert_eq!(
        after(story(3)).await,
        Watch {
            seen: None,
            looked_at: Some(t(90)),
        },
        "a work never seen keeps being never seen"
    );
    assert!(
        store.record_look(&story(99), None, t(90)).await.is_err(),
        "only a work's page is looked at"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::InMemoryJobs;

    #[tokio::test]
    async fn in_memory_watch_store_honours_the_contract() {
        watch_store(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn WatchFixture> }).await;
    }

    #[tokio::test]
    async fn in_memory_job_repository_honours_the_contract() {
        job_repository(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn JobRepository> }).await;
    }

    #[tokio::test]
    async fn in_memory_event_source_honours_the_contract() {
        event_source(|| async {
            let repo = Arc::new(InMemoryJobs::new());
            (
                repo.clone() as Arc<dyn JobRepository>,
                repo as Arc<dyn EventSource>,
            )
        })
        .await;
    }

    #[tokio::test]
    async fn in_memory_cursor_store_honours_the_contract() {
        cursor_store(|| async {
            Arc::new(crate::memory::InMemoryCursors::new()) as Arc<dyn CursorStore>
        })
        .await;
    }

    #[tokio::test]
    async fn in_memory_catalog_honours_the_contract() {
        book_catalog(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn BookCatalog> }).await;
    }

    #[tokio::test]
    async fn in_memory_metadata_store_honours_the_contract() {
        metadata_store(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn MetadataFixture> })
            .await;
    }

    #[tokio::test]
    async fn in_memory_claims_pass_over_paused_sites() {
        claim_by_site(|| async {
            let repo = Arc::new(InMemoryJobs::new());
            (
                repo.clone() as Arc<dyn JobRepository>,
                repo as Arc<dyn WorkLinks>,
            )
        })
        .await;
    }

    #[tokio::test]
    async fn in_memory_work_links_honour_the_contract() {
        work_links(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn WorkLinks> }).await;
    }

    #[tokio::test]
    async fn in_memory_library_honours_the_contract() {
        library_catalog(|| async { Arc::new(InMemoryJobs::new()) as Arc<dyn LibraryFixture> })
            .await;
    }
}

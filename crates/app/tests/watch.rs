//! The update watcher, against in-memory adapters: works on sites that send no mail are
//! looked at on a schedule, and only a change queues a download.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::clone_on_ref_ptr
)]

use std::{sync::Arc, time::Duration};

use fanfold_app::{
    error::LookError,
    ports::{
        BookCatalog, BookRecord, Clock, JobRepository, SiteStatus, SiteStatusSource, SitesHealth,
        WorkLinks,
    },
    watch::{WatchReport, Watcher},
};
use fanfold_domain::{
    Timestamp,
    job::{JobSource, Target},
    site::{SiteRef, SiteSet},
    source::Source,
    watch::{PageState, WatchSchedule},
    work::{Ao3WorkId, WorkId},
};
use fanfold_testkit::memory::{FakeClock, InMemoryJobs, ScriptedPages};

const HOUR: Duration = Duration::from_hours(1);

struct Rig {
    jobs: Arc<InMemoryJobs>,
    pages: Arc<ScriptedPages>,
    clock: Arc<FakeClock>,
}

fn rig() -> Rig {
    Rig {
        jobs: Arc::new(InMemoryJobs::new()),
        pages: Arc::new(ScriptedPages::new(&[SiteRef::WATTPAD])),
        clock: Arc::new(FakeClock::at_secs(1_000_000)),
    }
}

fn story(n: u64) -> Source {
    Source::new(SiteRef::WATTPAD, &n.to_string()).unwrap()
}

fn state(chapters: u32, complete: bool) -> PageState {
    PageState {
        chapters,
        last_published: Some(Timestamp::from_second(500_000).unwrap()),
        complete,
    }
}

impl Rig {
    fn watcher(&self) -> Watcher {
        Watcher::new(
            self.jobs.clone(),
            self.pages.clone(),
            self.jobs.clone(),
            self.clock.clone(),
            WatchSchedule::default(),
        )
    }

    /// A work in the library, downloaded from `source`.
    async fn book(&self, source: &Source) -> WorkId {
        let now = self.clock.now();
        let work = self.jobs.work_for_or_create(source, now).await.unwrap();
        self.jobs
            .upsert(&BookRecord {
                work,
                file_name: format!("single/somebody/book {work}.epub"),
                title: format!("book {work}"),
                updated_at: now,
            })
            .await
            .unwrap();
        work
    }

    /// The jobs the watcher queued, by work.
    fn queued(&self) -> Vec<Target> {
        self.jobs
            .all_jobs()
            .into_iter()
            .filter(|j| j.source == JobSource::Watch)
            .map(|j| j.target)
            .collect()
    }

    /// Finish every active job, as the worker would.
    async fn drain(&self) {
        while let Some(mut job) = self.jobs.claim_next(self.clock.now()).await.unwrap() {
            job.succeed(self.clock.now()).unwrap();
            self.jobs.save(&job).await.unwrap();
        }
    }
}

#[tokio::test]
async fn the_first_look_queues_an_update_and_then_only_a_change_does() {
    let rig = rig();
    let work = rig.book(&story(1)).await;
    let watcher = rig.watcher();
    rig.pages.answer(&story(1), Ok(state(3, false)));

    let report = watcher.run_once().await.unwrap();
    assert_eq!(
        report,
        WatchReport {
            watched: 1,
            looked: 1,
            changed: 1,
            queued: 1,
            ..WatchReport::default()
        },
        "nothing says the book has what the page shows"
    );
    assert_eq!(rig.queued(), vec![Target::Work(work)]);
    rig.drain().await;

    // Not due again for six hours.
    rig.clock.advance(5 * HOUR);
    assert_eq!(watcher.run_once().await.unwrap().looked, 0);
    rig.clock.advance(HOUR);
    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.looked, report.changed), (1, 0), "unchanged");
    assert_eq!(rig.queued().len(), 1);

    rig.pages.answer(&story(1), Ok(state(4, false)));
    rig.clock.advance(6 * HOUR);
    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.changed, report.queued), (1, 1), "a new chapter");
    assert_eq!(rig.queued(), vec![Target::Work(work), Target::Work(work)]);
}

#[tokio::test]
async fn complete_works_are_looked_at_weekly() {
    let rig = rig();
    rig.book(&story(1)).await;
    let watcher = rig.watcher();
    rig.pages.answer(&story(1), Ok(state(9, true)));
    assert_eq!(watcher.run_once().await.unwrap().looked, 1);
    rig.clock.advance(6 * 24 * HOUR);
    assert_eq!(watcher.run_once().await.unwrap().looked, 0);
    rig.clock.advance(24 * HOUR);
    assert_eq!(watcher.run_once().await.unwrap().looked, 1);
}

#[tokio::test]
async fn a_change_while_a_download_is_queued_queues_nothing_more() {
    let rig = rig();
    let work = rig.book(&story(1)).await;
    rig.jobs
        .enqueue(Target::Work(work), JobSource::Manual, rig.clock.now())
        .await
        .unwrap();
    rig.pages.answer(&story(1), Ok(state(3, false)));
    let report = rig.watcher().run_once().await.unwrap();
    assert_eq!(
        (report.changed, report.queued, report.already_active),
        (1, 0, 1)
    );
    assert_eq!(rig.jobs.all_jobs().len(), 1);
}

#[tokio::test]
async fn a_story_taken_down_queues_nothing_and_waits() {
    let rig = rig();
    rig.book(&story(1)).await;
    let watcher = rig.watcher();
    rig.pages.answer(&story(1), Err(LookError::Gone));
    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.looked, report.gone, report.queued), (1, 1, 0));
    assert_eq!(
        watcher.run_once().await.unwrap().looked,
        0,
        "not asked again at once"
    );
}

#[tokio::test]
async fn a_site_that_does_not_answer_is_left_alone_until_the_next_round() {
    let rig = rig();
    rig.book(&story(1)).await;
    rig.book(&story(2)).await;
    let watcher = rig.watcher();
    rig.pages
        .answer(&story(1), Err(LookError::Unavailable("HTTP 503".into())));
    rig.pages.answer(&story(1), Ok(state(1, false)));
    rig.pages.answer(&story(2), Ok(state(2, false)));

    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.looked, report.failed, report.skipped), (1, 1, 1));
    assert_eq!(rig.pages.looked(), vec![story(1)]);

    // Next round: the work that failed waits, the other is looked at.
    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.looked, report.queued), (1, 1));
    assert_eq!(rig.pages.looked(), vec![story(1), story(2)]);
}

#[tokio::test]
async fn only_works_downloaded_from_a_watched_site_are_looked_at() {
    let rig = rig();
    rig.book(&Source::from_ao3(Ao3WorkId::new(5).unwrap()))
        .await;
    rig.jobs
        .work_for_or_create(&story(3), rig.clock.now())
        .await
        .unwrap(); // no book yet: its first download is queued already
    let report = rig.watcher().run_once().await.unwrap();
    assert_eq!(report, WatchReport::default(), "AO3 mails its updates");
    assert_eq!(rig.pages.looked(), Vec::<Source>::new());

    rig.book(&story(1)).await;
    let off = rig.watcher().with_sites(SiteSet::only(&[SiteRef::AO3]));
    assert_eq!(off.sites(), Vec::<SiteRef>::new());
    assert_eq!(off.run_once().await.unwrap(), WatchReport::default());
    assert_eq!(
        rig.pages.looked(),
        Vec::<Source>::new(),
        "Wattpad turned off"
    );
}

/// Wattpad's downloads are paused until the time it holds.
struct WattpadPaused(Timestamp);
impl SiteStatusSource for WattpadPaused {
    fn site_status(&self) -> SitesHealth {
        SitesHealth::new(vec![
            (SiteRef::AO3, SiteStatus::Healthy),
            (SiteRef::WATTPAD, SiteStatus::Degraded { retry_at: self.0 }),
        ])
    }
}

#[tokio::test]
async fn a_site_whose_downloads_are_paused_is_not_looked_at() {
    let rig = rig();
    rig.book(&story(1)).await;
    let watcher = rig
        .watcher()
        .with_status(Arc::new(WattpadPaused(rig.clock.now())));
    let report = watcher.run_once().await.unwrap();
    assert_eq!((report.looked, report.skipped), (0, 1));
    assert_eq!(rig.pages.looked(), Vec::<Source>::new());
}

//! Use case: look at the pages of works on sites that send no update notifications, and
//! queue a download for each one that changed (see [`fanfold_domain::watch`]).

use std::{collections::HashSet, sync::Arc};

use fanfold_domain::{
    job::{JobSource, Target},
    site::{SiteRef, SiteSet},
    watch::{WatchSchedule, changed},
};

use crate::{
    error::{AppError, LookError},
    ports::{
        Clock, EnqueueOutcome, JobRepository, PageWatcher, SiteStatus, SiteStatusSource,
        WatchStore, Watched,
    },
};

/// Most pages looked at in one round; the rest stay due for the next.
pub const MAX_LOOKS_PER_ROUND: usize = 50;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WatchReport {
    /// Works watched, due or not.
    pub watched: usize,
    pub looked: usize,
    /// Pages that changed since the last look.
    pub changed: usize,
    pub queued: usize,
    pub already_active: usize,
    /// Pages the site no longer has.
    pub gone: usize,
    /// Looks the site did not answer; its other works wait for the next round.
    pub failed: usize,
    /// Due works not looked at: their site's downloads are paused, or it just failed a look.
    pub skipped: usize,
}

pub struct Watcher {
    store: Arc<dyn WatchStore>,
    pages: Arc<dyn PageWatcher>,
    jobs: Arc<dyn JobRepository>,
    status: Option<Arc<dyn SiteStatusSource>>,
    clock: Arc<dyn Clock>,
    sites: SiteSet,
    schedule: WatchSchedule,
}

impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watcher")
            .field("sites", &self.sites)
            .field("schedule", &self.schedule)
            .finish_non_exhaustive()
    }
}

impl Watcher {
    #[must_use]
    pub fn new(
        store: Arc<dyn WatchStore>,
        pages: Arc<dyn PageWatcher>,
        jobs: Arc<dyn JobRepository>,
        clock: Arc<dyn Clock>,
        schedule: WatchSchedule,
    ) -> Self {
        Self {
            store,
            pages,
            jobs,
            status: None,
            clock,
            sites: SiteSet::all(),
            schedule,
        }
    }

    /// Watch only works on `sites` (all of them by default) that the page watcher can look at.
    #[must_use]
    pub fn with_sites(mut self, sites: SiteSet) -> Self {
        self.sites = sites;
        self
    }

    /// Leave alone the sites whose downloads `status` says are paused: their works would
    /// only queue downloads that wait anyway, and a site in trouble is not asked more.
    #[must_use]
    pub fn with_status(mut self, status: Arc<dyn SiteStatusSource>) -> Self {
        self.status = Some(status);
        self
    }

    /// The sites watched: allowed, and looked at by the page watcher.
    #[must_use]
    pub fn sites(&self) -> Vec<SiteRef> {
        self.sites
            .iter()
            .filter(|site| self.pages.watches(*site))
            .collect()
    }

    fn paused(&self, site: SiteRef) -> bool {
        self.status.as_ref().is_some_and(|status| {
            status
                .site_status()
                .of(site)
                .is_some_and(|s| s != SiteStatus::Healthy)
        })
    }

    /// Look at every due work (at most [`MAX_LOOKS_PER_ROUND`], longest waiting first), and
    /// queue a download of each one whose page changed.
    pub async fn run_once(&self) -> Result<WatchReport, AppError> {
        let sites = self.sites();
        let mut report = WatchReport::default();
        if sites.is_empty() {
            return Ok(report);
        }
        let now = self.clock.now();
        let watched = self.store.watched(&sites).await?;
        report.watched = watched.len();
        let mut due: Vec<Watched> = watched
            .into_iter()
            .filter(|w| self.schedule.is_due(&w.watch, now))
            .collect();
        due.sort_by_key(|w| (self.schedule.next_look(&w.watch), w.work));
        let mut troubled: HashSet<SiteRef> = sites
            .iter()
            .copied()
            .filter(|site| self.paused(*site))
            .collect();
        for (n, watched) in due.into_iter().enumerate() {
            let site = watched.source.site();
            if n >= MAX_LOOKS_PER_ROUND || troubled.contains(&site) {
                report.skipped += 1;
                continue;
            }
            if !self.look(&watched, &mut report).await? {
                troubled.insert(site);
            }
        }
        Ok(report)
    }

    /// Look at one work's page; `false` when the site did not answer.
    async fn look(&self, watched: &Watched, report: &mut WatchReport) -> Result<bool, AppError> {
        let Watched {
            work,
            source,
            watch,
        } = watched;
        report.looked += 1;
        let result = self.pages.look(source).await;
        let now = self.clock.now();
        match result {
            Ok(state) => {
                if changed(watch.seen.as_ref(), &state) {
                    report.changed += 1;
                    // Queued before the look is recorded: if recording fails, the change is
                    // seen again next round rather than lost.
                    match self
                        .jobs
                        .enqueue(Target::Work(*work), JobSource::Watch, now)
                        .await?
                    {
                        EnqueueOutcome::Created(job) => {
                            report.queued += 1;
                            tracing::info!(
                                %work, job = %job.id, page = %source,
                                chapters = state.chapters, complete = state.complete,
                                first_look = watch.seen.is_none(),
                                "page changed; update queued"
                            );
                        }
                        EnqueueOutcome::AlreadyActive(_) => report.already_active += 1,
                    }
                }
                self.store.record_look(source, Some(state), now).await?;
                Ok(true)
            }
            Err(LookError::Gone) => {
                report.gone += 1;
                tracing::warn!(%work, page = %source, url = %source.url(),
                    "the site no longer has this page; the book is kept as it is");
                self.store.record_look(source, None, now).await?;
                Ok(true)
            }
            Err(LookError::Unavailable(why)) => {
                report.failed += 1;
                tracing::warn!(%work, page = %source, error = %why,
                    "could not look for updates; trying the site again next round");
                self.store.record_look(source, None, now).await?;
                Ok(false)
            }
        }
    }
}

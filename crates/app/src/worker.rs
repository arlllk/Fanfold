//! Use case: take one due job, download it, publish it, record the outcome.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use fanfold_domain::{
    breaker::{BreakerConfig, BreakerEvent, CircuitBreaker},
    failure::FailureKind,
    job::{Job, JobId, JobSource, Resolution, Target},
    library::{series_book_path, series_folder, single_book_path},
    metadata::FollowSource,
    retry::RetryPolicy,
    site::{SITES, SiteRef, SiteSet},
    source::Source,
    work::{SeriesId, WorkId},
};

use crate::{
    error::AppError,
    library::download_source,
    ports::{
        BookCatalog, BookExtras, BookFinisher, BookRecord, Clock, DownloadDetails, DownloadError,
        DownloadRequest, DownloadedBook, Downloader, EnqueueOutcome, Jitter, JobRepository,
        LibraryStore, LogEntry, LogLevel, MetadataStore, Notifier, NotifyEvent, SiteStatus,
        SiteStatusSource, SitesHealth, WorkLinks,
    },
    stats::WorkerStats,
};

/// Everything the worker talks to.
#[derive(Clone)]
pub struct Ports {
    pub jobs: Arc<dyn JobRepository>,
    pub catalog: Arc<dyn BookCatalog>,
    /// Each work's sources: what to download it from.
    pub links: Arc<dyn WorkLinks>,
    pub metadata: Arc<dyn MetadataStore>,
    pub downloader: Arc<dyn Downloader>,
    pub library: Arc<dyn LibraryStore>,
    /// Adds what Fanfold knows to each downloaded book before it is published.
    pub finisher: Arc<dyn BookFinisher>,
    pub notifier: Arc<dyn Notifier>,
    pub clock: Arc<dyn Clock>,
    pub jitter: Arc<dyn Jitter>,
}

impl fmt::Debug for Ports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ports").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerConfig {
    pub retry: RetryPolicy,
    pub breaker: BreakerConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(Resolution),
}

/// Result of one [`Worker::run_once`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Nothing due.
    Idle,
    /// A site's circuit breaker is open and nothing from the other sites is due: the
    /// queue is deliberately not being drained.
    BreakerOpen,
    Processed {
        job: JobId,
        outcome: Outcome,
    },
}

pub struct Worker {
    ports: Ports,
    retry: RetryPolicy,
    /// Each site's breaker: one site's trouble pauses only its own downloads.
    breakers: Mutex<BTreeMap<SiteRef, SiteBreaker>>,
    stats: Arc<WorkerStats>,
    /// The sites downloads may come from.
    sites: SiteSet,
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Worker")
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

/// A site's circuit breaker, and when its current trouble began (it tripped), for the
/// recovery notice.
#[derive(Debug, Clone)]
struct SiteBreaker {
    breaker: CircuitBreaker,
    down_since: Option<fanfold_domain::Timestamp>,
}

/// A finished download that has been published to the library.
struct Published {
    title: String,
    /// The page it was downloaded from.
    url: String,
    /// The library file was replaced by a newer version of an existing book.
    updated: bool,
    /// Whether the library changed at all.
    changed: bool,
    log: String,
    details: Option<Box<DownloadDetails>>,
}

/// A series that was listed, and what that queued.
struct Listed {
    name: String,
    works: usize,
    queued: usize,
    already_active: usize,
}

/// Every download attempt begins with a job-log line starting with this text; the
/// UI uses it to split a job's log into runs.
pub const ATTEMPT_START_PREFIX: &str = "starting attempt";

/// Logged at the start of a forced run.
pub const FORCED_NOTE: &str =
    "forced: downloading from scratch; the stored book is replaced only if this succeeds";

/// Logged when the stored book was made from the work's previous source.
pub const SOURCE_CHANGED_NOTE: &str = "the book was made from the work's previous source: \
     downloading from scratch; the stored book is replaced only if this succeeds";

/// Logged when a download found something about the work that changed.
pub const METADATA_CHANGED_NOTE: &str = "the work's details changed: recorded a new version";

const MAX_LOG_CHARS: usize = 20_000;

/// One chapter seen twice: AO3's chapter id when both have one, else number and title.
fn same_chapter(
    a: &fanfold_domain::metadata::Chapter,
    b: &fanfold_domain::metadata::Chapter,
) -> bool {
    match (a.ao3_id, b.ao3_id) {
        (Some(x), Some(y)) => x == y,
        _ => a.number == b.number && a.title == b.title,
    }
}

/// A copy of the work tells what its text is now; the work's record (`previous`, when the
/// work has a page on a site that keeps the record, `has_record`) keeps the rest
/// ([`WorkMetadata::over_record`]), and the book keeps the record's title. A work only known
/// from sites that keep no record is described by what it was downloaded from.
///
/// [`WorkMetadata::over_record`]: fanfold_domain::metadata::WorkMetadata::over_record
fn keep_record(
    source: &Source,
    has_record: bool,
    previous: Option<&fanfold_domain::metadata::WorkState>,
    book: &mut DownloadedBook,
) {
    if let Some(record) = previous.filter(|_| has_record && !source.keeps_record())
        && let Some(observed) = book.metadata.take()
    {
        let merged = observed.over_record(record);
        book.title.clone_from(&merged.facts.title);
        book.metadata = Some(merged);
    }
}

/// A failure of our own storage, not of the site: retried like a transient error.
const fn internal(message: String) -> DownloadError {
    DownloadError {
        kind: FailureKind::Transient,
        message,
        log: String::new(),
    }
}

impl Worker {
    #[must_use]
    pub fn new(ports: Ports, config: WorkerConfig) -> Self {
        Self {
            ports,
            retry: config.retry,
            breakers: Mutex::new(
                SITES
                    .iter()
                    .map(|site| {
                        let breaker = SiteBreaker {
                            breaker: CircuitBreaker::new(config.breaker),
                            down_since: None,
                        };
                        (*site, breaker)
                    })
                    .collect(),
            ),
            stats: Arc::new(WorkerStats::new()),
            sites: SiteSet::all(),
        }
    }

    /// Download only from `sites` (all of them by default): a work that downloads from
    /// another fails, saying so.
    #[must_use]
    pub fn with_sites(mut self, sites: SiteSet) -> Self {
        self.sites = sites;
        self
    }

    /// Counters for the metrics endpoint.
    #[must_use]
    pub fn stats(&self) -> Arc<WorkerStats> {
        Arc::clone(&self.stats)
    }

    fn breakers(&self) -> MutexGuard<'_, BTreeMap<SiteRef, SiteBreaker>> {
        // A poisoned breaker is still a valid state machine; keep going.
        self.breakers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change `site`'s breaker (nothing, for a job with no site: a work with no link).
    fn on_breaker(
        &self,
        site: Option<SiteRef>,
        change: impl FnOnce(&mut SiteBreaker) -> BreakerEvent,
    ) -> BreakerEvent {
        site.and_then(|site| self.breakers().get_mut(&site).map(change))
            .unwrap_or(BreakerEvent::Unchanged)
    }

    /// The site a job fetches from: AO3 for a series, else the work's download source.
    async fn site_of(&self, target: Target) -> Option<SiteRef> {
        match target {
            Target::Series(_) => Some(SiteRef::AO3),
            Target::Work(work) => download_source(self.ports.links.as_ref(), work)
                .await
                .ok()
                .flatten()
                .map(|(source, _)| source.site()),
        }
    }

    /// Call once at startup: jobs left `Running` by a dead process go back to the queue.
    pub async fn recover(&self) -> Result<u64, AppError> {
        let n = self
            .ports
            .jobs
            .recover_orphans(self.ports.clock.now())
            .await?;
        if n > 0 {
            tracing::warn!(count = n, "re-queued jobs orphaned by a previous run");
        }
        Ok(n)
    }

    pub async fn run_once(&self) -> Result<Tick, AppError> {
        let now = self.ports.clock.now();
        let paused: Vec<SiteRef> = {
            let breakers = self.breakers();
            self.sites
                .iter()
                .filter(|site| breakers.get(site).is_some_and(|b| !b.breaker.permits(now)))
                .collect()
        };
        if paused.len() == self.sites.iter().count() {
            return Ok(Tick::BreakerOpen);
        }
        let Some(mut job) = self.ports.jobs.claim_next_except(now, &paused).await? else {
            return Ok(if paused.is_empty() {
                Tick::Idle
            } else {
                Tick::BreakerOpen
            });
        };
        let site = self.site_of(job.target).await;
        self.on_breaker(site, |b| {
            b.breaker.begin(now);
            BreakerEvent::Unchanged
        });
        let outcome = self.process(&mut job, site).await?;
        Ok(Tick::Processed {
            job: job.id,
            outcome,
        })
    }

    async fn process(&self, job: &mut Job, site: Option<SiteRef>) -> Result<Outcome, AppError> {
        self.log(
            job,
            LogLevel::Info,
            format!("{ATTEMPT_START_PREFIX} {}", job.attempt + 1),
        )
        .await;
        let started = self.ports.clock.now();
        match job.target {
            Target::Work(work) => {
                if job.force {
                    self.log(job, LogLevel::Info, FORCED_NOTE.to_owned()).await;
                }
                let result = self.download_and_publish(job, work).await;
                let took = fanfold_domain::timestamp::since(self.ports.clock.now(), started);
                match result {
                    Ok(done) => self.on_success(job, site, work, done, took).await,
                    Err(err) => self.on_failure(job, site, err, took).await,
                }
            }
            Target::Series(series) => {
                let result = self.list_and_queue(job, series).await;
                let took = fanfold_domain::timestamp::since(self.ports.clock.now(), started);
                match result {
                    Ok(listed) => self.on_listed(job, site, listed).await,
                    Err(err) => self.on_failure(job, site, err, took).await,
                }
            }
        }
    }

    async fn download_and_publish(
        &self,
        job: &Job,
        work: WorkId,
    ) -> Result<Published, DownloadError> {
        let record = self
            .ports
            .catalog
            .get(work)
            .await
            .map_err(|e| internal(e.to_string()))?;
        let stored = self.stored_book(record.as_ref()).await;
        let updated = stored.is_some();
        let (source, other_site) = self
            .source_for(job, work, record.as_ref().filter(|_| updated))
            .await?;
        self.log(
            job,
            LogLevel::Info,
            format!(
                "{} {}",
                if updated {
                    "updating from"
                } else {
                    "downloading from"
                },
                source.url()
            ),
        )
        .await;
        // A forced retry replaces the stored book instead of updating it: it may be the one
        // that was downloaded wrong. It keeps its path (below) for the e-reader.
        let existing = if job.force || other_site {
            None
        } else {
            stored
        };

        let mut book = self
            .ports
            .downloader
            .download(&DownloadRequest {
                work,
                source: source.clone(),
                existing,
            })
            .await?;

        // The chapters recorded before this download tell what an update added.
        let previous = self.ports.metadata.work_state(work).await.ok().flatten();
        let has_record = self.has_record(work).await;
        keep_record(&source, has_record, previous.as_ref(), &mut book);
        // What the site said is recorded first, even when the book itself did not change.
        if let Err(err) = self.record_metadata(job, &book).await {
            self.ports.downloader.release(&book).await;
            return Err(err);
        }

        // An update that found nothing new: leave the library file alone, unless it lacks what
        // Fanfold adds to books (it predates that, or an older Fanfold finished it). Then it is
        // finished and published again, quietly: its chapters did not change.
        let refresh = !book.changed && updated;
        if refresh && (book.metadata.is_none() || self.ports.finisher.is_current(&book.path).await)
        {
            self.ports.downloader.release(&book).await;
            let title = record.map_or(book.title, |r| r.title);
            return Ok(Published {
                title,
                url: source.url(),
                updated: false,
                changed: false,
                log: book.log,
                details: None,
            });
        }

        // The path is fixed on first download and then reused, so the e-reader's reading
        // position survives title changes, renamed series and new co-authors.
        let file_name = match &record {
            Some(r) => r.file_name.clone(),
            None => match self.choose_path(&book, work).await {
                Ok(path) => path,
                Err(err) => {
                    self.ports.downloader.release(&book).await;
                    return Err(err);
                }
            },
        };
        self.finish_book(job, &book, &source, refresh).await;
        let published = self.ports.library.publish(&book.path, &file_name).await;
        // Scratch space goes whether or not publishing worked: a failed publish is
        // retried with a fresh download.
        self.ports.downloader.release(&book).await;
        published.map_err(|e| internal(e.to_string()))?;
        self.ports
            .catalog
            .upsert(&BookRecord {
                work,
                file_name: file_name.clone(),
                title: book.title.clone(),
                updated_at: self.ports.clock.now(),
            })
            .await
            .map_err(|e| internal(e.to_string()))?;
        let details = book.metadata.map(|metadata| {
            let new_chapters = match (&previous, updated) {
                (Some(before), true) => metadata
                    .chapters
                    .iter()
                    .filter(|c| !before.chapters.iter().any(|old| same_chapter(old, c)))
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            };
            Box::new(DownloadDetails {
                metadata,
                previous,
                new_chapters,
                path: file_name,
            })
        });
        Ok(Published {
            title: book.title,
            url: source.url(),
            updated,
            changed: !refresh,
            log: book.log,
            details,
        })
    }

    /// The library file of `record`, if it is still there.
    async fn stored_book(&self, record: Option<&BookRecord>) -> Option<std::path::PathBuf> {
        let record = record?;
        let library = &self.ports.library;
        library
            .exists(&record.file_name)
            .await
            .unwrap_or(false)
            .then(|| library.path_of(&record.file_name))
    }

    /// Where to download `work` from, and whether `stored` (the book in the library) was
    /// made from another site: a book made before the source changed is replaced from
    /// scratch, since updating it would append one site's chapters to the other's.
    async fn source_for(
        &self,
        job: &Job,
        work: WorkId,
        stored: Option<&BookRecord>,
    ) -> Result<(Source, bool), DownloadError> {
        let (source, record) = download_source(self.ports.links.as_ref(), work)
            .await
            .map_err(|e| internal(e.to_string()))?
            .ok_or_else(|| DownloadError {
                kind: FailureKind::Permanent,
                message: format!("work {work} has no page to download it from"),
                log: String::new(),
            })?;
        self.sites.check(&source).map_err(|e| DownloadError {
            kind: FailureKind::Permanent,
            message: format!("{e}; the work downloads from {}", source.url()),
            log: String::new(),
        })?;
        if !source.is_ao3() {
            let url = source.url();
            let line = format!("downloading from {}: {url}", source.name());
            self.log(job, LogLevel::Info, line).await;
        }
        let other_site = record
            .zip(stored)
            .is_some_and(|(changed, book)| changed.predates(book.updated_at));
        if other_site && !job.force {
            self.log(job, LogLevel::Info, SOURCE_CHANGED_NOTE.to_owned())
                .await;
        }
        Ok((source, other_site))
    }

    /// Write Fanfold's metadata and cover into the book. Best effort: a book
    /// without them is still a good book, so a failure is logged and the book published as
    /// downloaded.
    /// `refresh`: the chapters did not change, only Fanfold's additions are renewed.
    async fn finish_book(&self, job: &Job, book: &DownloadedBook, source: &Source, refresh: bool) {
        let Some(metadata) = &book.metadata else {
            return;
        };
        if refresh {
            self.log(
                job,
                LogLevel::Info,
                "no new chapters; adding the current cover and details to the book".to_owned(),
            )
            .await;
        }
        let history = match self.ports.metadata.work_history(metadata.work).await {
            Ok(history) => history,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the work's history for the book");
                Vec::new()
            }
        };
        // Grouped under the series the library files it under, as `choose_path` picks it.
        let candidates: Vec<SeriesId> = metadata.series.iter().map(|p| p.id).collect();
        let main_series = self
            .ports
            .metadata
            .followed(&candidates)
            .await
            .ok()
            .and_then(|followed| followed.first().copied());
        let links = match self.ports.links.sources(metadata.work).await {
            Ok(links) => links,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the work's links for the book");
                vec![source.clone()]
            }
        };
        let extras = BookExtras {
            metadata: metadata.clone(),
            ao3: links.iter().find_map(Source::ao3),
            source: source.clone(),
            links,
            history,
            main_series,
            fetched_at: self.ports.clock.now(),
        };
        if let Err(e) = self.ports.finisher.finish(&book.path, &extras).await {
            self.log(
                job,
                LogLevel::Warn,
                format!("{e}; the book is published as downloaded"),
            )
            .await;
        }
    }

    async fn record_metadata(&self, job: &Job, book: &DownloadedBook) -> Result<(), DownloadError> {
        let Some(metadata) = &book.metadata else {
            return Ok(());
        };
        let recorded = self
            .ports
            .metadata
            .record_work(metadata, self.ports.clock.now(), Some(job.id))
            .await
            .map_err(|e| internal(format!("cannot record the work's metadata: {e}")))?;
        if recorded.new_version {
            self.log(job, LogLevel::Info, METADATA_CHANGED_NOTE.to_owned())
                .await;
        }
        Ok(())
    }

    /// Where a new book goes: under the first followed series it belongs to (in the order
    /// AO3 lists them), otherwise under its byline.
    async fn choose_path(
        &self,
        book: &DownloadedBook,
        work: WorkId,
    ) -> Result<String, DownloadError> {
        let Some(metadata) = &book.metadata else {
            return Ok(single_book_path("", &book.title, work));
        };
        let title = if metadata.facts.title.trim().is_empty() {
            &book.title
        } else {
            &metadata.facts.title
        };
        let candidates: Vec<SeriesId> = metadata.series.iter().map(|p| p.id).collect();
        let followed = self
            .ports
            .metadata
            .followed(&candidates)
            .await
            .map_err(|e| internal(e.to_string()))?;
        let Some(part) = followed
            .first()
            .and_then(|id| metadata.series.iter().find(|p| p.id == *id))
        else {
            return Ok(single_book_path(&metadata.facts.byline, title, work));
        };
        let folder = self
            .ports
            .metadata
            .claim_series_folder(part.id, &series_folder(&part.name, part.id))
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(series_book_path(&folder, part.part, title, work))
    }

    /// List a series, follow it, and queue every work in it.
    async fn list_and_queue(&self, job: &Job, series: SeriesId) -> Result<Listed, DownloadError> {
        let listing = self.ports.downloader.list_series(series).await?;
        if listing.facts.works.is_empty() {
            // An error page in place of the series page lists nothing; never "succeed" on it.
            return Err(DownloadError {
                kind: FailureKind::SiteUnavailable,
                message: "the series page listed no works".into(),
                log: String::new(),
            });
        }
        let now = self.ports.clock.now();
        let store = |e: crate::error::RepoError| internal(e.to_string());
        self.ports
            .metadata
            .record_series(&listing, now, Some(job.id))
            .await
            .map_err(store)?;
        let by = match job.source {
            JobSource::Mail => FollowSource::Mail,
            JobSource::Manual => FollowSource::Manual,
        };
        self.ports
            .metadata
            .follow_series(series, by, now)
            .await
            .map_err(store)?;
        self.ports
            .metadata
            .claim_series_folder(series, &series_folder(&listing.facts.name, series))
            .await
            .map_err(store)?;
        let mut listed = Listed {
            name: listing.facts.name.clone(),
            works: listing.facts.works.len(),
            queued: 0,
            already_active: 0,
        };
        for ao3 in &listing.facts.works {
            let work = self
                .ports
                .links
                .work_for_or_create(&Source::from_ao3(*ao3), now)
                .await
                .map_err(store)?;
            match self
                .ports
                .jobs
                .enqueue(Target::Work(work), job.source, now)
                .await
                .map_err(store)?
            {
                EnqueueOutcome::Created(_) => listed.queued += 1,
                EnqueueOutcome::AlreadyActive(_) => listed.already_active += 1,
            }
        }
        Ok(listed)
    }

    async fn on_listed(
        &self,
        job: &mut Job,
        site: Option<SiteRef>,
        listed: Listed,
    ) -> Result<Outcome, AppError> {
        let event = self.on_breaker(site, |b| b.breaker.record_success());
        job.succeed(self.ports.clock.now())?;
        self.ports.jobs.save(job).await?;
        let line = format!(
            "listed \"{}\": {} works; queued {}, {} already queued",
            listed.name, listed.works, listed.queued, listed.already_active
        );
        self.log(job, LogLevel::Info, line).await;
        if let Target::Series(series) = job.target {
            self.announce(&NotifyEvent::SeriesListed {
                job: job.id,
                series,
                name: listed.name,
                works: listed.works,
                queued: listed.queued,
            })
            .await;
        }
        if event == BreakerEvent::Recovered {
            self.announce_recovery(site).await;
        }
        Ok(Outcome::Succeeded)
    }

    async fn on_success(
        &self,
        job: &mut Job,
        site: Option<SiteRef>,
        work: WorkId,
        done: Published,
        took: std::time::Duration,
    ) -> Result<Outcome, AppError> {
        let event = self.on_breaker(site, |b| b.breaker.record_success());
        self.stats
            .record_success(done.updated, done.changed, took, self.ports.clock.now());
        self.keep_output(job, LogLevel::Info, &done.log).await;
        job.succeed(self.ports.clock.now())?;
        self.ports.jobs.save(job).await?;
        if done.changed {
            let verb = if done.updated {
                "updated"
            } else {
                "downloaded"
            };
            self.log(job, LogLevel::Info, format!("{verb} \"{}\"", done.title))
                .await;
            self.announce(&NotifyEvent::Downloaded {
                job: job.id,
                work,
                url: done.url,
                title: done.title,
                updated: done.updated,
                details: done.details,
            })
            .await;
        } else {
            let line = format!("\"{}\" is already up to date", done.title);
            self.log(job, LogLevel::Info, line).await;
        }
        if event == BreakerEvent::Recovered {
            self.announce_recovery(site).await;
        }
        Ok(Outcome::Succeeded)
    }

    async fn on_failure(
        &self,
        job: &mut Job,
        site: Option<SiteRef>,
        err: DownloadError,
        took: std::time::Duration,
    ) -> Result<Outcome, AppError> {
        let now = self.ports.clock.now();
        let event = self.on_breaker(site, |b| {
            if err.kind.is_site_wide() {
                b.breaker.record_failure(now)
            } else {
                // The site answered (e.g. "no such work"): it is healthy.
                b.breaker.record_success()
            }
        });
        self.keep_output(job, LogLevel::Warn, &err.log).await;
        let resolution = job.fail(
            now,
            err.kind,
            err.message.clone(),
            &self.retry,
            self.ports.jitter.unit(),
        )?;
        self.ports.jobs.save(job).await?;
        self.stats
            .record_failure(err.kind, resolution == Resolution::GaveUp, took);
        match resolution {
            Resolution::Retrying { at } => {
                let line = format!("failed ({}): {}; retrying at {at}", err.kind, err.message);
                // A failure that will be retried is a warning in the process log; giving up
                // is the error.
                tracing::warn!(job = %job.id, target = %job.target, "{line}");
                self.store_log(job, LogLevel::Error, line).await;
            }
            Resolution::GaveUp => {
                let line = format!("failed ({}): {}; giving up", err.kind, err.message);
                self.log(job, LogLevel::Error, line).await;
            }
        }
        if let (BreakerEvent::Tripped, Some(site)) = (event, site) {
            self.stats.record_breaker_trip();
            self.announce_degraded(site, err.kind, &err.message, now)
                .await;
        }
        if resolution == Resolution::GaveUp {
            let title = self.target_name(job.target).await;
            let url = self.target_url(job.target).await;
            self.announce(&NotifyEvent::GaveUp {
                job: job.id,
                target: job.target,
                title,
                url,
                kind: err.kind,
                message: err.message,
                attempts: job.attempt,
                max_attempts: self.retry.max_attempts,
            })
            .await;
        }
        if event == BreakerEvent::Recovered {
            self.announce_recovery(site).await;
        }
        Ok(Outcome::Failed(resolution))
    }

    /// Whether the work has a page on a site that keeps the record (AO3).
    async fn has_record(&self, work: WorkId) -> bool {
        self.ports
            .links
            .sources(work)
            .await
            .is_ok_and(|sources| sources.iter().any(Source::keeps_record))
    }

    /// The page of what a job fetches: a series' AO3 page, a work's download source.
    async fn target_url(&self, target: Target) -> Option<String> {
        match target {
            Target::Series(series) => Some(series.canonical_url()),
            Target::Work(work) => download_source(self.ports.links.as_ref(), work)
                .await
                .ok()
                .flatten()
                .map(|(source, _)| source.url()),
        }
    }

    /// A line in the job's log, and in the process log (what `kubectl logs` shows), at the
    /// same level. Job logs are diagnostics: failing to write one must never fail the job.
    async fn log(&self, job: &Job, level: LogLevel, message: String) {
        let (id, target) = (job.id, job.target);
        match level {
            LogLevel::Info => tracing::info!(job = %id, %target, "{message}"),
            LogLevel::Warn => tracing::warn!(job = %id, %target, "{message}"),
            LogLevel::Error => tracing::error!(job = %id, %target, "{message}"),
        }
        self.store_log(job, level, message).await;
    }

    /// A line in the job's log only.
    async fn store_log(&self, job: &Job, level: LogLevel, message: String) {
        let entry = LogEntry {
            at: self.ports.clock.now(),
            attempt: job.attempt,
            level,
            message,
        };
        if let Err(e) = self.ports.jobs.append_log(job.id, &entry).await {
            tracing::warn!(job = %job.id, error = %e, "could not write job log");
        }
    }

    async fn keep_output(&self, job: &Job, level: LogLevel, output: &str) {
        let output = output.trim();
        if output.is_empty() {
            return;
        }
        let clipped: String = output.chars().take(MAX_LOG_CHARS).collect();
        // The downloader's own output is long: the process log has it only at debug.
        tracing::debug!(job = %job.id, target = %job.target, output = %clipped, "downloader output");
        self.store_log(job, level, clipped).await;
    }

    async fn announce_degraded(
        &self,
        site: SiteRef,
        kind: FailureKind,
        message: &str,
        now: fanfold_domain::Timestamp,
    ) {
        use fanfold_domain::breaker::BreakerState;
        let state = self.breakers().get_mut(&site).map(|b| {
            b.down_since.get_or_insert(now);
            b.breaker.state()
        });
        let retry_at = match state {
            Some(BreakerState::Open { until, .. }) => until,
            _ => now,
        };
        tracing::error!(
            site = site.key(),
            %kind,
            %retry_at,
            "{} looks unhealthy: its downloads are paused until {retry_at}; last error: {message}",
            site.name()
        );
        let waiting = self
            .ports
            .jobs
            .counts()
            .await
            .ok()
            .map(|c| c.queued + c.retrying);
        self.announce(&NotifyEvent::SiteDegraded {
            site,
            kind,
            message: message.to_owned(),
            retry_at,
            waiting,
        })
        .await;
    }

    async fn announce_recovery(&self, site: Option<SiteRef>) {
        let Some(site) = site else { return };
        let down_since = self
            .breakers()
            .get_mut(&site)
            .and_then(|b| b.down_since.take());
        tracing::info!(
            site = site.key(),
            "{} is responding again: its downloads resume",
            site.name()
        );
        self.announce(&NotifyEvent::SiteRecovered {
            site,
            down_since,
            at: self.ports.clock.now(),
        })
        .await;
    }

    /// A work's book title, or a series' name, when known. Best effort.
    async fn target_name(&self, target: Target) -> Option<String> {
        match target {
            Target::Work(work) => self
                .ports
                .catalog
                .get(work)
                .await
                .ok()
                .flatten()
                .map(|b| b.title),
            Target::Series(series) => self
                .ports
                .metadata
                .series_names(&[series])
                .await
                .ok()
                .and_then(|mut names| names.remove(&series)),
        }
    }

    /// Notifications are best-effort: a Discord outage must not affect downloads.
    async fn announce(&self, event: &NotifyEvent) {
        if let Err(e) = self.ports.notifier.notify(event).await {
            tracing::warn!(error = %e, "notification failed");
        }
    }
}

impl SiteStatusSource for Worker {
    fn site_status(&self) -> SitesHealth {
        use fanfold_domain::breaker::BreakerState;
        let breakers = self.breakers();
        SitesHealth::new(
            self.sites
                .iter()
                .map(|site| {
                    let status = match breakers.get(&site).map(|b| b.breaker.state()) {
                        Some(BreakerState::Open { until, .. }) => {
                            SiteStatus::Degraded { retry_at: until }
                        }
                        Some(BreakerState::HalfOpen { .. }) => SiteStatus::Probing,
                        Some(BreakerState::Closed { .. }) | None => SiteStatus::Healthy,
                    };
                    (site, status)
                })
                .collect(),
        )
    }
}

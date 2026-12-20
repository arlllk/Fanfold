//! Deterministic in-memory fakes of the ports.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use fanfold_app::{
    error::{LookError, MailError, NotifyError, RepoError, StoreError},
    ports::{
        BookCatalog, BookExtras, BookFinisher, BookRecord, Checkpoint, Clock, CursorStore,
        DownloadError, DownloadRequest, DownloadedBook, Downloader, EnqueueOutcome, Event,
        EventSource, FinishError, Jitter, JobCounts, JobFilter, JobRepository, LibraryCatalog,
        LibraryEntry, LibraryRevision, LibraryStore, LogEntry, MailBatch, MailSource,
        MetadataStore, Notifier, NotifyEvent, PageWatcher, Readiness, Recorded, SeriesShelf,
        SeriesWork, WatchStore, Watched, WorkLinks,
    },
};
use fanfold_domain::{
    Timestamp,
    failure::FailureKind,
    job::{Job, JobId, JobSource, JobState, Target},
    metadata::{
        Author, Changes, FollowSource, SeriesFacts, SeriesMetadata, SeriesPart, Tag, WorkFacts,
        WorkMetadata, WorkState, WorkStats, WorkVersionChanges, plan_work_update,
    },
    site::SiteRef,
    source::{Source, SourceRecord},
    timestamp,
    watch::{PageState, Watch},
    work::{Ao3WorkId, FIRST_ALLOCATED, SeriesId, WorkId},
};
use tokio::sync::broadcast;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------------ clock etc.

/// A clock that only moves when told to.
#[derive(Debug)]
pub struct FakeClock(AtomicI64);

impl FakeClock {
    #[must_use]
    pub const fn at_millis(ms: i64) -> Self {
        Self(AtomicI64::new(ms))
    }

    #[must_use]
    pub const fn at_secs(secs: i64) -> Self {
        Self::at_millis(secs * 1000)
    }

    pub fn advance(&self, by: Duration) {
        let ms = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn set_secs(&self, secs: i64) {
        self.0.store(secs * 1000, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        timestamp::from_millis(self.0.load(Ordering::SeqCst)).expect("fake clock out of range")
    }
}

/// Always returns the same jitter value.
#[derive(Debug, Clone, Copy)]
pub struct FixedJitter(pub f64);

impl Jitter for FixedJitter {
    fn unit(&self) -> f64 {
        self.0
    }
}

// ------------------------------------------------------------------- job queue

#[derive(Debug, Default)]
struct JobsState {
    next_id: i64,
    jobs: BTreeMap<JobId, Job>,
    logs: HashMap<JobId, Vec<LogEntry>>,
    books: HashMap<WorkId, BookRecord>,
    /// Every source, with its work, in the order they were linked.
    links: Vec<(Source, WorkId)>,
    preferred: HashMap<WorkId, SourceRecord>,
    /// What the update watcher knows about each page it looked at.
    looks: HashMap<Source, Watch>,
    /// The last id allocated to a work not numbered after AO3 (0: none yet).
    last_allocated: u64,
    works: HashMap<WorkId, MemWork>,
    series: HashMap<SeriesId, MemSeries>,
    next_version: u64,
    broken: Option<RepoError>,
    metadata_broken: Option<RepoError>,
}

/// One recorded version of a work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkVersion {
    pub id: u64,
    pub seen_at: Timestamp,
    pub job: Option<JobId>,
    pub facts: WorkFacts,
}

/// One list item's lifetime, between the version that added it and the one that removed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span<T> {
    pub item: T,
    pub position: u32,
    pub added_in: u64,
    pub removed_in: Option<u64>,
}

/// Everything recorded about one work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkHistory {
    pub first_seen: Option<Timestamp>,
    pub last_checked: Option<Timestamp>,
    pub versions: Vec<WorkVersion>,
    pub authors: Vec<Span<Author>>,
    pub tags: Vec<Span<Tag>>,
    pub series: Vec<Span<SeriesPart>>,
    pub chapters: Vec<Span<fanfold_domain::metadata::Chapter>>,
    pub stats: Vec<(Timestamp, WorkStats)>,
}

type MemWork = WorkHistory;

/// Everything recorded about one series.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesHistory {
    pub followed: Option<(FollowSource, Timestamp)>,
    pub folder: Option<String>,
    pub versions: Vec<(Timestamp, SeriesFacts)>,
}

type MemSeries = SeriesHistory;

fn open_items<T: Clone>(spans: &[Span<T>]) -> Vec<T> {
    let mut open: Vec<&Span<T>> = spans.iter().filter(|s| s.removed_in.is_none()).collect();
    open.sort_by_key(|s| s.position);
    open.into_iter().map(|s| s.item.clone()).collect()
}

fn apply<T: Clone + PartialEq>(
    spans: &mut Vec<Span<T>>,
    changes: &fanfold_domain::metadata::SpanChanges<T>,
    version: u64,
) {
    for gone in &changes.closed {
        if let Some(span) = spans
            .iter_mut()
            .find(|s| s.removed_in.is_none() && &s.item == gone)
        {
            span.removed_in = Some(version);
        }
    }
    for (position, item) in &changes.opened {
        spans.push(Span {
            item: item.clone(),
            position: *position,
            added_in: version,
            removed_in: None,
        });
    }
}

impl WorkHistory {
    /// Every version with what it changed, as `MetadataStore::work_history` returns it.
    fn history(&self) -> Vec<WorkVersionChanges> {
        fn changes<T: Clone>(spans: &[Span<T>], version: u64) -> Changes<T> {
            let mut ordered: Vec<&Span<T>> = spans.iter().collect();
            ordered.sort_by_key(|s| (s.position, s.added_in));
            Changes {
                added: ordered
                    .iter()
                    .filter(|s| s.added_in == version)
                    .map(|s| s.item.clone())
                    .collect(),
                removed: ordered
                    .iter()
                    .filter(|s| s.removed_in == Some(version))
                    .map(|s| s.item.clone())
                    .collect(),
            }
        }
        self.versions
            .iter()
            .map(|v| WorkVersionChanges {
                seen_at: v.seen_at,
                facts: v.facts.clone(),
                authors: changes(&self.authors, v.id),
                tags: changes(&self.tags, v.id),
                series: changes(&self.series, v.id),
                chapters: changes(&self.chapters, v.id),
            })
            .collect()
    }

    fn state(&self) -> Option<WorkState> {
        let latest = self.versions.last()?;
        Some(WorkState {
            facts: latest.facts.clone(),
            authors: open_items(&self.authors),
            tags: open_items(&self.tags),
            series: open_items(&self.series),
            chapters: open_items(&self.chapters),
        })
    }
}

/// In-memory [`JobRepository`], [`BookCatalog`], [`EventSource`] and [`Readiness`].
#[derive(Debug)]
pub struct InMemoryJobs {
    state: Mutex<JobsState>,
    events: broadcast::Sender<Event>,
}

impl Default for InMemoryJobs {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            events: broadcast::channel(256).0,
        }
    }
}

impl InMemoryJobs {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Make every subsequent call fail with `error`, or heal with `None`.
    pub fn break_with(&self, error: Option<RepoError>) {
        lock(&self.state).broken = error;
    }

    /// Make only the [`MetadataStore`] calls fail with `error`, or heal with `None`.
    pub fn break_metadata_with(&self, error: Option<RepoError>) {
        lock(&self.state).metadata_broken = error;
    }

    fn metadata_state(&self) -> Result<MutexGuard<'_, JobsState>, RepoError> {
        let state = self.state()?;
        match &state.metadata_broken {
            Some(e) => Err(e.clone()),
            None => Ok(state),
        }
    }

    /// Everything recorded about a work (empty if nothing was).
    #[must_use]
    pub fn work_history(&self, work: WorkId) -> WorkHistory {
        lock(&self.state)
            .works
            .get(&work)
            .cloned()
            .unwrap_or_default()
    }

    /// Everything recorded about a series (empty if nothing was).
    #[must_use]
    pub fn series_history(&self, series: SeriesId) -> SeriesHistory {
        lock(&self.state)
            .series
            .get(&series)
            .cloned()
            .unwrap_or_default()
    }

    /// Snapshot of every job, by id.
    #[must_use]
    pub fn all_jobs(&self) -> Vec<Job> {
        lock(&self.state).jobs.values().cloned().collect()
    }

    fn state(&self) -> Result<MutexGuard<'_, JobsState>, RepoError> {
        let state = lock(&self.state);
        match &state.broken {
            Some(e) => Err(e.clone()),
            None => Ok(state),
        }
    }

    fn emit(&self, event: Event) {
        // Having no subscribers is fine.
        let _ = self.events.send(event);
    }
}

impl EventSource for InMemoryJobs {
    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

#[async_trait]
impl Readiness for InMemoryJobs {
    async fn check(&self) -> Result<(), RepoError> {
        self.state().map(|_| ())
    }
}

#[async_trait]
impl JobRepository for InMemoryJobs {
    async fn enqueue(
        &self,
        target: Target,
        source: JobSource,
        now: Timestamp,
    ) -> Result<EnqueueOutcome, RepoError> {
        let mut state = self.state()?;
        if let Some(active) = state
            .jobs
            .values()
            .find(|j| j.target == target && j.state.is_active())
        {
            return Ok(EnqueueOutcome::AlreadyActive(active.id));
        }
        state.next_id += 1;
        let job = Job::new(JobId::new(state.next_id), target, source, now);
        state.jobs.insert(job.id, job.clone());
        drop(state);
        self.emit(Event::JobChanged(job.id));
        Ok(EnqueueOutcome::Created(job))
    }

    async fn claim_next_except(
        &self,
        now: Timestamp,
        paused: &[SiteRef],
    ) -> Result<Option<Job>, RepoError> {
        let mut state = self.state()?;
        let due = state
            .jobs
            .values()
            .filter(|j| j.state == JobState::Queued && j.next_attempt_at <= now)
            .filter(|j| {
                state
                    .site_of(j.target)
                    .is_none_or(|site| !paused.contains(&site))
            })
            .min_by_key(|j| (j.next_attempt_at, j.id))
            .map(|j| j.id);
        let Some(id) = due else { return Ok(None) };
        let job = state.jobs.get_mut(&id).ok_or(RepoError::NotFound(id))?;
        job.start(now)
            .map_err(|e| RepoError::Backend(e.to_string()))?;
        let claimed = job.clone();
        drop(state);
        self.emit(Event::JobChanged(id));
        Ok(Some(claimed))
    }

    async fn save(&self, job: &Job) -> Result<(), RepoError> {
        let mut state = self.state()?;
        if !state.jobs.contains_key(&job.id) {
            return Err(RepoError::NotFound(job.id));
        }
        let clashes = job.state.is_active()
            && state.jobs.values().any(|other| {
                other.id != job.id && other.target == job.target && other.state.is_active()
            });
        if clashes {
            return Err(RepoError::Conflict(format!(
                "{} already has an active job",
                job.target
            )));
        }
        let mut saved = job.clone();
        saved.resolved_by = match (job.state, state.jobs.get(&job.id)) {
            (JobState::Failed, Some(stored)) => stored.resolved_by,
            _ => None,
        };
        state.jobs.insert(job.id, saved);
        let mut resolved = Vec::new();
        if job.state == JobState::Succeeded {
            for other in state.jobs.values_mut() {
                if other.target == job.target && other.needs_attention() {
                    other.resolved_by = Some(job.id);
                    resolved.push(other.id);
                }
            }
        }
        drop(state);
        self.emit(Event::JobChanged(job.id));
        for id in resolved {
            self.emit(Event::JobChanged(id));
        }
        Ok(())
    }

    async fn get(&self, id: JobId) -> Result<Option<Job>, RepoError> {
        Ok(self.state()?.jobs.get(&id).cloned())
    }

    async fn list(
        &self,
        filter: JobFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Job>, RepoError> {
        let state = self.state()?;
        let mut jobs: Vec<Job> = state
            .jobs
            .values()
            .filter(|j| filter.matches(j))
            .cloned()
            .collect();
        jobs.sort_by_key(|j| std::cmp::Reverse((j.updated_at, j.id)));
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        let take = usize::try_from(limit).unwrap_or(usize::MAX);
        Ok(jobs.into_iter().skip(skip).take(take).collect())
    }

    async fn counts(&self) -> Result<JobCounts, RepoError> {
        let state = self.state()?;
        let mut counts = JobCounts::default();
        for job in state.jobs.values() {
            match (job.state, job.last_error.is_some()) {
                (JobState::Queued, false) => counts.queued += 1,
                (JobState::Queued, true) => counts.retrying += 1,
                (JobState::Running, _) => counts.running += 1,
                (JobState::Succeeded, _) => counts.succeeded += 1,
                (JobState::Failed, _) if job.needs_attention() => counts.failed += 1,
                (JobState::Failed, _) => counts.resolved += 1,
                (JobState::Cancelled, _) => counts.cancelled += 1,
            }
        }
        Ok(counts)
    }

    async fn recover_orphans(&self, now: Timestamp) -> Result<u64, RepoError> {
        let mut state = self.state()?;
        let mut revived = Vec::new();
        for job in state.jobs.values_mut() {
            if job.requeue_orphan(now).is_ok() {
                revived.push(job.id);
            }
        }
        drop(state);
        for id in &revived {
            self.emit(Event::JobChanged(*id));
        }
        Ok(revived.len() as u64)
    }

    async fn append_log(&self, job: JobId, entry: &LogEntry) -> Result<(), RepoError> {
        let mut state = self.state()?;
        if !state.jobs.contains_key(&job) {
            return Err(RepoError::NotFound(job));
        }
        state.logs.entry(job).or_default().push(entry.clone());
        drop(state);
        self.emit(Event::LogAppended(job));
        Ok(())
    }

    async fn logs(&self, job: JobId) -> Result<Vec<LogEntry>, RepoError> {
        Ok(self.state()?.logs.get(&job).cloned().unwrap_or_default())
    }
}

#[async_trait]
impl BookCatalog for InMemoryJobs {
    async fn get(&self, work: WorkId) -> Result<Option<BookRecord>, RepoError> {
        Ok(self.state()?.books.get(&work).cloned())
    }

    async fn upsert(&self, record: &BookRecord) -> Result<(), RepoError> {
        let mut state = self.state()?;
        match state.books.get_mut(&record.work) {
            // Mirrors the database: the file name is fixed at first insert.
            Some(existing) => {
                existing.title.clone_from(&record.title);
                existing.updated_at = record.updated_at;
            }
            None => {
                state.books.insert(record.work, record.clone());
            }
        }
        Ok(())
    }

    async fn titles(&self, works: &[WorkId]) -> Result<HashMap<WorkId, String>, RepoError> {
        let state = self.state()?;
        Ok(works
            .iter()
            .filter_map(|w| state.books.get(w).map(|b| (*w, b.title.clone())))
            .collect())
    }

    async fn remove(&self, work: WorkId) -> Result<bool, RepoError> {
        Ok(self.state()?.books.remove(&work).is_some())
    }
}

impl JobsState {
    /// The site a job fetches from: AO3 for a series, else the work's download source
    /// (the chosen one, else its first link).
    fn site_of(&self, target: Target) -> Option<SiteRef> {
        match target {
            Target::Series(_) => Some(SiteRef::AO3),
            Target::Work(work) => self.preferred.get(&work).map_or_else(
                || {
                    self.links
                        .iter()
                        .find(|(_, w)| *w == work)
                        .map(|(s, _)| s.site())
                },
                |chosen| Some(chosen.source.site()),
            ),
        }
    }

    fn work_for(&self, source: &Source) -> Option<WorkId> {
        self.links
            .iter()
            .find(|(s, _)| s == source)
            .map(|(_, work)| *work)
    }
}

#[async_trait]
impl WorkLinks for InMemoryJobs {
    async fn work_for(&self, source: &Source) -> Result<Option<WorkId>, RepoError> {
        Ok(self.state()?.work_for(source))
    }

    async fn work_for_or_create(
        &self,
        source: &Source,
        _now: Timestamp,
    ) -> Result<WorkId, RepoError> {
        let mut state = self.state()?;
        if let Some(work) = state.work_for(source) {
            return Ok(work);
        }
        let work = if let Some(work) = source.ao3().and_then(WorkId::numbered_after) {
            work
        } else {
            state.last_allocated = state.last_allocated.max(FIRST_ALLOCATED - 1) + 1;
            WorkId::new(state.last_allocated)
                .ok_or_else(|| RepoError::Backend("out of work ids".into()))?
        };
        state.links.push((source.clone(), work));
        Ok(work)
    }

    async fn link(&self, work: WorkId, source: &Source, _now: Timestamp) -> Result<(), RepoError> {
        let mut state = self.state()?;
        match state.work_for(source) {
            Some(owner) if owner == work => Ok(()),
            Some(owner) => Err(RepoError::Conflict(format!(
                "{source} belongs to work {owner}"
            ))),
            None => {
                state.links.push((source.clone(), work));
                Ok(())
            }
        }
    }

    async fn sources(&self, work: WorkId) -> Result<Vec<Source>, RepoError> {
        Ok(self
            .state()?
            .links
            .iter()
            .filter(|(_, w)| *w == work)
            .map(|(s, _)| s.clone())
            .collect())
    }

    async fn preferred(&self, work: WorkId) -> Result<Option<SourceRecord>, RepoError> {
        Ok(self.state()?.preferred.get(&work).cloned())
    }

    async fn set_preferred(&self, work: WorkId, record: &SourceRecord) -> Result<(), RepoError> {
        let mut state = self.state()?;
        if state.work_for(&record.source) != Some(work) {
            return Err(RepoError::Conflict(format!(
                "{} is not a source of work {work}",
                record.source
            )));
        }
        state.preferred.insert(work, record.clone());
        Ok(())
    }
}

fn library_entry(state: &JobsState, book: &BookRecord) -> LibraryEntry {
    let history = state.works.get(&book.work);
    LibraryEntry {
        book: book.clone(),
        facts: history
            .and_then(|h| h.versions.last())
            .map(|v| v.facts.clone()),
        authors: history.map_or_default(|h| open_items(&h.authors)),
        tags: history.map_or_default(|h| open_items(&h.tags)),
        series: history.map_or_default(|h| open_items(&h.series)),
        // The latest observation; on equal times the one recorded last (as the database).
        stats: history
            .and_then(|h| {
                h.stats
                    .iter()
                    .enumerate()
                    .max_by_key(|(i, (at, _))| (*at, *i))
                    .map(|(_, (_, s))| *s)
            })
            .unwrap_or_default(),
        last_checked: history.and_then(|h| h.last_checked),
        sites: state
            .links
            .iter()
            .filter(|(_, w)| *w == book.work)
            .map(|(s, _)| s.site())
            .fold(Vec::new(), |mut sites, site| {
                if !sites.contains(&site) {
                    sites.push(site);
                }
                sites
            }),
    }
}

/// The name a series is known by: its latest listing's, else the latest a work's page gave.
fn series_name(state: &JobsState, id: SeriesId) -> Option<String> {
    if let Some((_, facts)) = state.series.get(&id).and_then(|s| s.versions.last()) {
        return Some(facts.name.clone());
    }
    state
        .works
        .values()
        .flat_map(|w| w.series.iter())
        .filter(|s| s.item.id == id)
        .max_by_key(|s| s.added_in)
        .map(|s| s.item.name.clone())
}

fn as_i64(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

#[async_trait]
impl WatchStore for InMemoryJobs {
    async fn watched(&self, sites: &[SiteRef]) -> Result<Vec<Watched>, RepoError> {
        let state = self.state()?;
        let mut watched: Vec<Watched> = state
            .books
            .keys()
            .filter_map(|work| {
                let source = state.preferred.get(work).map_or_else(
                    || {
                        state
                            .links
                            .iter()
                            .find(|(_, w)| w == work)
                            .map(|(s, _)| s.clone())
                    },
                    |chosen| Some(chosen.source.clone()),
                )?;
                sites.contains(&source.site()).then(|| Watched {
                    work: *work,
                    watch: state.looks.get(&source).copied().unwrap_or_default(),
                    source,
                })
            })
            .collect();
        watched.sort_by_key(|w| w.work);
        Ok(watched)
    }

    async fn record_look(
        &self,
        source: &Source,
        seen: Option<PageState>,
        at: Timestamp,
    ) -> Result<(), RepoError> {
        let mut state = self.state()?;
        if state.work_for(source).is_none() {
            return Err(RepoError::Conflict(format!("{source} is no work's page")));
        }
        let watch = state.looks.entry(source.clone()).or_default();
        watch.looked_at = Some(at);
        if seen.is_some() {
            watch.seen = seen;
        }
        Ok(())
    }
}

#[async_trait]
impl LibraryCatalog for InMemoryJobs {
    async fn revision(&self) -> Result<LibraryRevision, RepoError> {
        let state = self.metadata_state()?;
        // Everything a listing shows, summed up: any change moves at least one number.
        let mut parts = vec![as_i64(state.books.len()), as_i64(state.next_version)];
        let mut books: Vec<&BookRecord> = state.books.values().collect();
        books.sort_by_key(|b| b.work);
        for b in books {
            parts.push(b.work.to_i64());
            parts.push(timestamp::to_millis(b.updated_at));
        }
        let mut works: Vec<(&WorkId, &MemWork)> = state.works.iter().collect();
        works.sort_by_key(|(id, _)| **id);
        for (id, w) in works {
            parts.push(id.to_i64());
            parts.push(as_i64(w.stats.len()));
            parts.push(w.last_checked.map_or(0, timestamp::to_millis));
        }
        let mut series: Vec<(&SeriesId, &MemSeries)> = state.series.iter().collect();
        series.sort_by_key(|(id, _)| **id);
        for (id, s) in series {
            parts.push(id.to_i64());
            parts.push(as_i64(s.versions.len()));
            parts.push(i64::from(s.followed.is_some()));
        }
        parts.push(as_i64(state.links.len()));
        Ok(LibraryRevision(parts))
    }

    async fn shelf(&self) -> Result<Vec<LibraryEntry>, RepoError> {
        let state = self.metadata_state()?;
        let mut books: Vec<&BookRecord> = state.books.values().collect();
        books.sort_by_key(|b| b.work);
        Ok(books
            .into_iter()
            .map(|b| library_entry(&state, b))
            .collect())
    }

    async fn entry(&self, work: WorkId) -> Result<Option<LibraryEntry>, RepoError> {
        let state = self.metadata_state()?;
        Ok(state.books.get(&work).map(|b| library_entry(&state, b)))
    }

    async fn series_shelf(&self) -> Result<Vec<SeriesShelf>, RepoError> {
        let state = self.metadata_state()?;
        let mut ids: Vec<SeriesId> = state
            .series
            .iter()
            .filter(|(_, s)| s.followed.is_some())
            .map(|(id, _)| *id)
            .collect();
        for book in state.books.values() {
            if let Some(w) = state.works.get(&book.work) {
                ids.extend(open_items(&w.series).iter().map(|p| p.id));
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids
            .into_iter()
            .map(|id| {
                let mem = state.series.get(&id);
                let listing = mem.and_then(|s| s.versions.last()).map(|(_, f)| f);
                SeriesShelf {
                    id,
                    name: series_name(&state, id).unwrap_or_default(),
                    summary_html: listing.map_or_else(String::new, |f| f.summary_html.clone()),
                    complete: listing.and_then(|f| f.complete),
                    listed: listing.map_or_else(Vec::new, |f| {
                        f.works
                            .iter()
                            .map(|ao3| {
                                let work = state.work_for(&Source::from_ao3(*ao3));
                                SeriesWork {
                                    ao3: *ao3,
                                    work,
                                    title: work
                                        .and_then(|w| state.works.get(&w))
                                        .and_then(|h| h.versions.last())
                                        .map(|v| v.facts.title.clone()),
                                }
                            })
                            .collect()
                    }),
                    followed: mem.is_some_and(|s| s.followed.is_some()),
                }
            })
            .collect())
    }
}

#[async_trait]
impl MetadataStore for InMemoryJobs {
    async fn record_work(
        &self,
        metadata: &WorkMetadata,
        seen_at: Timestamp,
        job: Option<JobId>,
    ) -> Result<Recorded, RepoError> {
        let mut state = self.metadata_state()?;
        let next_version = state.next_version + 1;
        let work = state.works.entry(metadata.work).or_default();
        work.first_seen.get_or_insert(seen_at);
        work.last_checked = Some(seen_at);
        work.stats.push((seen_at, metadata.stats));
        let observed = metadata.state();
        let update = plan_work_update(work.state().as_ref(), &observed);
        if update.new_version {
            work.versions.push(WorkVersion {
                id: next_version,
                seen_at,
                job,
                facts: observed.facts,
            });
            apply(&mut work.authors, &update.authors, next_version);
            apply(&mut work.tags, &update.tags, next_version);
            apply(&mut work.series, &update.series, next_version);
            apply(&mut work.chapters, &update.chapters, next_version);
            state.next_version = next_version;
        }
        Ok(Recorded {
            new_version: update.new_version,
        })
    }

    async fn record_series(
        &self,
        metadata: &SeriesMetadata,
        seen_at: Timestamp,
        _job: Option<JobId>,
    ) -> Result<Recorded, RepoError> {
        let mut state = self.metadata_state()?;
        let series = state.series.entry(metadata.series).or_default();
        let changed = series.versions.last().map(|(_, f)| f) != Some(&metadata.facts);
        if changed {
            series.versions.push((seen_at, metadata.facts.clone()));
        }
        Ok(Recorded {
            new_version: changed,
        })
    }

    async fn work_state(&self, work: WorkId) -> Result<Option<WorkState>, RepoError> {
        Ok(self
            .metadata_state()?
            .works
            .get(&work)
            .and_then(WorkHistory::state))
    }

    async fn work_history(&self, work: WorkId) -> Result<Vec<WorkVersionChanges>, RepoError> {
        Ok(self
            .metadata_state()?
            .works
            .get(&work)
            .map_or_else(Vec::new, WorkHistory::history))
    }

    async fn follow_series(
        &self,
        series: SeriesId,
        by: FollowSource,
        at: Timestamp,
    ) -> Result<(), RepoError> {
        let mut state = self.metadata_state()?;
        state
            .series
            .entry(series)
            .or_default()
            .followed
            .get_or_insert((by, at));
        Ok(())
    }

    async fn unfollow_series(&self, series: SeriesId) -> Result<bool, RepoError> {
        let mut state = self.metadata_state()?;
        Ok(state
            .series
            .get_mut(&series)
            .and_then(|s| s.followed.take())
            .is_some())
    }

    async fn series_members(&self, series: SeriesId) -> Result<Vec<WorkId>, RepoError> {
        let state = self.metadata_state()?;
        let mut members: Vec<WorkId> = state
            .works
            .iter()
            .filter(|(_, w)| {
                w.series
                    .iter()
                    .any(|s| s.removed_in.is_none() && s.item.id == series)
            })
            .map(|(id, _)| *id)
            .collect();
        if let Some((_, listing)) = state.series.get(&series).and_then(|s| s.versions.last()) {
            members.extend(
                listing
                    .works
                    .iter()
                    .filter_map(|ao3| state.work_for(&Source::from_ao3(*ao3))),
            );
        }
        members.sort();
        members.dedup();
        Ok(members)
    }

    async fn followed(&self, candidates: &[SeriesId]) -> Result<Vec<SeriesId>, RepoError> {
        let state = self.metadata_state()?;
        Ok(candidates
            .iter()
            .copied()
            .filter(|id| state.series.get(id).is_some_and(|s| s.followed.is_some()))
            .collect())
    }

    async fn claim_series_folder(
        &self,
        series: SeriesId,
        proposed: &str,
    ) -> Result<String, RepoError> {
        let mut state = self.metadata_state()?;
        Ok(state
            .series
            .entry(series)
            .or_default()
            .folder
            .get_or_insert_with(|| proposed.to_owned())
            .clone())
    }

    async fn series_names(
        &self,
        series: &[SeriesId],
    ) -> Result<HashMap<SeriesId, String>, RepoError> {
        let state = self.metadata_state()?;
        let from_works = |id: SeriesId| {
            state.works.values().find_map(|w| {
                w.series
                    .iter()
                    .rev()
                    .find(|s| s.item.id == id)
                    .map(|s| s.item.name.clone())
            })
        };
        Ok(series
            .iter()
            .filter_map(|id| {
                state
                    .series
                    .get(id)
                    .and_then(|s| s.versions.last().map(|(_, f)| f.name.clone()))
                    .or_else(|| from_works(*id))
                    .map(|name| (*id, name))
            })
            .collect())
    }
}

/// Plausible metadata for a work, as a download would report it: one author, one fandom,
/// no series. Tests adjust what they need.
#[must_use]
pub fn sample_metadata(work: WorkId, title: &str) -> WorkMetadata {
    WorkMetadata {
        work,
        facts: WorkFacts {
            title: title.to_owned(),
            byline: "Author".to_owned(),
            summary_html: String::new(),
            language: "English".to_owned(),
            rating: "General Audiences".to_owned(),
            restricted: false,
            status: "In-Progress".to_owned(),
            published_on: None,
            updated_on: None,
            chapters_posted: 1,
            chapters_total: None,
            words: 1000,
        },
        authors: vec![Author {
            user: "Author".to_owned(),
            pseud: "Author".to_owned(),
        }],
        tags: vec![Tag {
            kind: fanfold_domain::metadata::TagKind::Fandom,
            name: "Some Fandom".to_owned(),
        }],
        series: vec![],
        chapters: vec![],
        stats: WorkStats::default(),
        raw: serde_json::Value::Null,
    }
}

// --------------------------------------------------------------------- cursors

/// In-memory [`CursorStore`].
#[derive(Debug, Default)]
pub struct InMemoryCursors {
    values: Mutex<HashMap<String, String>>,
    broken: Mutex<Option<RepoError>>,
}

impl InMemoryCursors {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn break_with(&self, error: Option<RepoError>) {
        *lock(&self.broken) = error;
    }
}

#[async_trait]
impl CursorStore for InMemoryCursors {
    async fn get(&self, name: &str) -> Result<Option<String>, RepoError> {
        let broken = lock(&self.broken).clone();
        if let Some(e) = broken {
            return Err(e);
        }
        Ok(lock(&self.values).get(name).cloned())
    }

    async fn set(&self, name: &str, value: &str) -> Result<(), RepoError> {
        let broken = lock(&self.broken).clone();
        if let Some(e) = broken {
            return Err(e);
        }
        lock(&self.values).insert(name.to_owned(), value.to_owned());
        Ok(())
    }
}

// --------------------------------------------------------------------- library

#[derive(Debug, Default)]
struct LibraryState {
    files: HashMap<String, PathBuf>,
    removed: Vec<String>,
    publish_log: Vec<(String, PathBuf)>,
    fail_publish: bool,
}

/// A library that records what was published without touching the disk.
#[derive(Debug, Default)]
pub struct InMemoryLibrary {
    state: Mutex<LibraryState>,
}

impl InMemoryLibrary {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pretend `file_name` is already in the library.
    pub fn seed(&self, file_name: &str) {
        lock(&self.state)
            .files
            .insert(file_name.to_owned(), PathBuf::from("seed"));
    }

    /// Simulate the user deleting a book from the folder behind our back.
    pub fn forget(&self, file_name: &str) {
        lock(&self.state).files.remove(file_name);
    }

    pub fn fail_publish(&self, fail: bool) {
        lock(&self.state).fail_publish = fail;
    }

    /// Every file `remove` was asked for, in order.
    #[must_use]
    pub fn removed(&self) -> Vec<String> {
        lock(&self.state).removed.clone()
    }

    /// The files in the library now.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        let mut files: Vec<String> = lock(&self.state).files.keys().cloned().collect();
        files.sort();
        files
    }

    /// Every `(file_name, source)` ever published, in order.
    #[must_use]
    pub fn published(&self) -> Vec<(String, PathBuf)> {
        lock(&self.state).publish_log.clone()
    }
}

#[async_trait]
impl LibraryStore for InMemoryLibrary {
    fn path_of(&self, file_name: &str) -> PathBuf {
        PathBuf::from("/library").join(file_name)
    }

    async fn exists(&self, file_name: &str) -> Result<bool, StoreError> {
        Ok(lock(&self.state).files.contains_key(file_name))
    }

    async fn publish(&self, source: &Path, file_name: &str) -> Result<(), StoreError> {
        let mut state = lock(&self.state);
        if state.fail_publish {
            return Err(StoreError::Io("disk full".into()));
        }
        state
            .files
            .insert(file_name.to_owned(), source.to_path_buf());
        state
            .publish_log
            .push((file_name.to_owned(), source.to_path_buf()));
        Ok(())
    }

    async fn remove(&self, file_name: &str) -> Result<bool, StoreError> {
        let mut state = lock(&self.state);
        state.removed.push(file_name.to_owned());
        Ok(state.files.remove(file_name).is_some())
    }
}

// ------------------------------------------------------------------ downloader

#[derive(Debug, Default)]
struct DownloaderState {
    script: VecDeque<Result<DownloadedBook, DownloadError>>,
    listings: VecDeque<Result<SeriesMetadata, DownloadError>>,
    requests: Vec<DownloadRequest>,
    listed: Vec<SeriesId>,
    released: Vec<PathBuf>,
}

/// A downloader that plays back a script of results.
#[derive(Debug, Default)]
pub struct ScriptedDownloader {
    state: Mutex<DownloaderState>,
}

impl ScriptedDownloader {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A successful download; its metadata is [`sample_metadata`] for the requested work.
    pub fn push_ok(&self, title: &str) {
        self.push_ok_with(title, |_| {});
    }

    /// A successful download whose [`sample_metadata`] `adjust` changes first.
    pub fn push_ok_with(&self, title: &str, adjust: impl FnOnce(&mut WorkMetadata)) {
        // The real work id is filled in when the download is requested.
        let Some(placeholder) = WorkId::new(1) else {
            return;
        };
        let mut metadata = sample_metadata(placeholder, title);
        adjust(&mut metadata);
        lock(&self.state).script.push_back(Ok(DownloadedBook {
            path: PathBuf::from(format!("/scratch/{title}.epub")),
            title: title.to_owned(),
            changed: true,
            log: String::new(),
            metadata: Some(metadata),
        }));
    }

    /// The next `list_series` answer: a series with these works.
    pub fn push_listing(&self, name: &str, works: &[u64]) {
        // The real series id is filled in when the listing is requested.
        let Some(placeholder) = SeriesId::new(1) else {
            return;
        };
        lock(&self.state).listings.push_back(Ok(SeriesMetadata {
            series: placeholder,
            facts: SeriesFacts {
                name: name.to_owned(),
                summary_html: String::new(),
                complete: Some(false),
                works: works.iter().filter_map(|w| Ao3WorkId::new(*w)).collect(),
            },
            raw: serde_json::Value::Null,
        }));
    }

    /// The next `list_series` answer: a failure.
    pub fn push_listing_err(&self, kind: FailureKind, message: &str) {
        lock(&self.state).listings.push_back(Err(DownloadError {
            kind,
            message: message.to_owned(),
            log: String::new(),
        }));
    }

    /// Every series `list_series` was asked for, in order.
    #[must_use]
    pub fn listed(&self) -> Vec<SeriesId> {
        lock(&self.state).listed.clone()
    }

    /// An update that found nothing new.
    /// An update that found nothing new; like the real downloader, it still reports what the
    /// site said ([`sample_metadata`]).
    pub fn push_unchanged(&self, title: &str) {
        let metadata = WorkId::new(1).map(|placeholder| sample_metadata(placeholder, title));
        lock(&self.state).script.push_back(Ok(DownloadedBook {
            path: PathBuf::from(format!("/library/{title}.epub")),
            title: title.to_owned(),
            changed: false,
            log: "already contains all chapters".to_owned(),
            metadata,
        }));
    }

    pub fn push_err(&self, kind: FailureKind, message: &str) {
        lock(&self.state).script.push_back(Err(DownloadError {
            kind,
            message: message.to_owned(),
            log: format!("worker output for: {message}"),
        }));
    }

    #[must_use]
    pub fn requests(&self) -> Vec<DownloadRequest> {
        lock(&self.state).requests.clone()
    }

    /// Paths of every book handed back through `release`, in order.
    #[must_use]
    pub fn released(&self) -> Vec<PathBuf> {
        lock(&self.state).released.clone()
    }
}

#[async_trait]
impl Downloader for ScriptedDownloader {
    async fn download(&self, request: &DownloadRequest) -> Result<DownloadedBook, DownloadError> {
        let mut state = lock(&self.state);
        state.requests.push(request.clone());
        state
            .script
            .pop_front()
            .unwrap_or_else(|| {
                Err(DownloadError {
                    kind: FailureKind::Permanent,
                    message: "script exhausted".into(),
                    log: String::new(),
                })
            })
            .map(|mut book| {
                if let Some(metadata) = &mut book.metadata {
                    metadata.work = request.work;
                }
                book
            })
    }

    async fn list_series(&self, series: SeriesId) -> Result<SeriesMetadata, DownloadError> {
        let mut state = lock(&self.state);
        state.listed.push(series);
        state
            .listings
            .pop_front()
            .unwrap_or_else(|| {
                Err(DownloadError {
                    kind: FailureKind::Permanent,
                    message: "listing script exhausted".into(),
                    log: String::new(),
                })
            })
            .map(|mut listing| {
                listing.series = series;
                listing
            })
    }

    async fn release(&self, book: &DownloadedBook) {
        lock(&self.state).released.push(book.path.clone());
    }
}

// -------------------------------------------------------------------- finisher

/// A [`BookFinisher`] that records what it was given and leaves the book alone.
#[derive(Debug, Default)]
pub struct RecordingFinisher {
    calls: Mutex<Vec<(PathBuf, BookExtras)>>,
    failing: Mutex<bool>,
    /// Whether stored books count as already finished (default: yes).
    outdated: Mutex<bool>,
}

impl RecordingFinisher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fail(&self, failing: bool) {
        *lock(&self.failing) = failing;
    }

    /// Make every book look finished by an older version (or never).
    pub fn outdate(&self, outdated: bool) {
        *lock(&self.outdated) = outdated;
    }

    #[must_use]
    pub fn calls(&self) -> Vec<(PathBuf, BookExtras)> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl BookFinisher for RecordingFinisher {
    async fn finish(&self, book: &Path, extras: &BookExtras) -> Result<(), FinishError> {
        lock(&self.calls).push((book.to_path_buf(), extras.clone()));
        if *lock(&self.failing) {
            return Err(FinishError("cover renderer broke".into()));
        }
        Ok(())
    }

    async fn is_current(&self, _book: &Path) -> bool {
        !*lock(&self.outdated)
    }
}

// -------------------------------------------------------------------- notifier

/// A page watcher for the sites it is given, answering each look from a script per page.
///
/// Answers are given in order, and the last one again until another is added. A page
/// without a script is [`LookError::Gone`].
#[derive(Debug)]
pub struct ScriptedPages {
    sites: Vec<SiteRef>,
    script: Mutex<HashMap<Source, Script>>,
    looked: Mutex<Vec<Source>>,
}

#[derive(Debug, Default)]
struct Script {
    answers: VecDeque<Result<PageState, LookError>>,
    /// Whether the front answer was given already (so a new answer replaces it).
    given: bool,
}

impl ScriptedPages {
    #[must_use]
    pub fn new(sites: &[SiteRef]) -> Self {
        Self {
            sites: sites.to_vec(),
            script: Mutex::new(HashMap::new()),
            looked: Mutex::new(Vec::new()),
        }
    }

    /// A later look at `source` answers `answer`.
    pub fn answer(&self, source: &Source, answer: Result<PageState, LookError>) {
        let mut script = lock(&self.script);
        let script = script.entry(source.clone()).or_default();
        if script.given {
            script.answers.pop_front();
            script.given = false;
        }
        script.answers.push_back(answer);
    }

    /// Every page looked at, in order.
    #[must_use]
    pub fn looked(&self) -> Vec<Source> {
        lock(&self.looked).clone()
    }
}

#[async_trait]
impl PageWatcher for ScriptedPages {
    fn watches(&self, site: SiteRef) -> bool {
        self.sites.contains(&site)
    }

    async fn look(&self, source: &Source) -> Result<PageState, LookError> {
        lock(&self.looked).push(source.clone());
        let mut script = lock(&self.script);
        let Some(script) = script.get_mut(source) else {
            return Err(LookError::Gone);
        };
        if script.given && script.answers.len() > 1 {
            script.answers.pop_front();
        }
        script.given = true;
        script
            .answers
            .front()
            .cloned()
            .unwrap_or(Err(LookError::Gone))
    }
}

#[derive(Debug, Default)]
pub struct RecordingNotifier {
    events: Mutex<Vec<NotifyEvent>>,
    failing: Mutex<bool>,
}

impl RecordingNotifier {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fail(&self, failing: bool) {
        *lock(&self.failing) = failing;
    }

    #[must_use]
    pub fn events(&self) -> Vec<NotifyEvent> {
        lock(&self.events).clone()
    }
}

#[async_trait]
impl Notifier for RecordingNotifier {
    async fn notify(&self, event: &NotifyEvent) -> Result<(), NotifyError> {
        if *lock(&self.failing) {
            return Err(NotifyError("webhook down".into()));
        }
        lock(&self.events).push(event.clone());
        Ok(())
    }
}

// ------------------------------------------------------------------------ mail

#[derive(Debug, Default)]
struct MailState {
    pending: VecDeque<MailBatch>,
    committed: Vec<Checkpoint>,
    broken: bool,
}

/// Mail with real at-least-once semantics: a batch is re-delivered until its
/// checkpoint is committed.
#[derive(Debug, Default)]
pub struct InMemoryMail {
    state: Mutex<MailState>,
}

impl InMemoryMail {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, batch: MailBatch) {
        lock(&self.state).pending.push_back(batch);
    }

    pub fn break_fetch(&self, broken: bool) {
        lock(&self.state).broken = broken;
    }

    #[must_use]
    pub fn committed(&self) -> Vec<Checkpoint> {
        lock(&self.state).committed.clone()
    }

    #[must_use]
    pub fn pending_batches(&self) -> usize {
        lock(&self.state).pending.len()
    }
}

#[async_trait]
impl MailSource for InMemoryMail {
    async fn fetch_new(&self) -> Result<MailBatch, MailError> {
        let state = lock(&self.state);
        if state.broken {
            return Err(MailError::Backend("connection refused".into()));
        }
        Ok(state.pending.front().cloned().unwrap_or_else(|| MailBatch {
            messages: Vec::new(),
            checkpoint: Checkpoint("idle".into()),
        }))
    }

    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), MailError> {
        let mut state = lock(&self.state);
        if state
            .pending
            .front()
            .is_some_and(|b| &b.checkpoint == checkpoint)
        {
            state.pending.pop_front();
        }
        state.committed.push(checkpoint.clone());
        Ok(())
    }
}

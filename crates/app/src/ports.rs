//! Ports: everything the application needs from the world outside it.
//!
//! Every trait here can be mocked with `mockall` (feature `mocks`), and has an
//! in-memory fake in `fanfold-testkit`. Real implementations live in the
//! `fanfold-adapter-*` crates.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use fanfold_domain::{
    Timestamp,
    failure::FailureKind,
    job::{Job, JobId, JobSource, Target},
    metadata::{
        Author, Chapter, FollowSource, SeriesMetadata, SeriesPart, Tag, TagKind, WorkFacts,
        WorkMetadata, WorkState, WorkStats, WorkVersionChanges,
    },
    site::{SiteRef, SiteSet},
    source::{Source, SourceRecord},
    watch::{PageState, Watch},
    work::{Ao3WorkId, SeriesId, WorkId},
};
use tokio::sync::broadcast;

use crate::{
    error::{LookError, MailError, NotifyError, RepoError, SearchError, StoreError},
    search::{SearchQuery, TextField},
};

// ---------------------------------------------------------------- time, chance

/// The only way application code learns the time.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

/// The only source of randomness: a unit value in `[0, 1)` for retry jitter.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait Jitter: Send + Sync {
    fn unit(&self) -> f64;
}

// ------------------------------------------------------------------------ mail

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailMessage {
    pub id: String,
    pub from: String,
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Opaque resume token (for example a JMAP state string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailBatch {
    pub messages: Vec<MailMessage>,
    pub checkpoint: Checkpoint,
}

/// Incoming mail with at-least-once semantics.
///
/// A checkpoint is only committed after every message in the batch has been
/// handled, so a crash replays the batch rather than losing it. Handling must
/// therefore be idempotent.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait MailSource: Send + Sync {
    async fn fetch_new(&self) -> Result<MailBatch, MailError>;
    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), MailError>;
}

// ------------------------------------------------------------------- job queue

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub at: Timestamp,
    pub attempt: u32,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Created(Job),
    /// A queued or running job for this target already exists.
    AlreadyActive(JobId),
}

/// Which jobs a listing returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobFilter {
    All,
    /// Queued or running.
    Active,
    /// Queued again after a failure: has an error and is waiting for its next attempt.
    Retrying,
    /// Failed and not resolved: no later job for the same target has succeeded.
    Failed,
    Succeeded,
    /// Succeeded, failed or cancelled.
    Finished,
}

impl JobFilter {
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Active,
        Self::Retrying,
        Self::Failed,
        Self::Succeeded,
        Self::Finished,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Active => "active",
            Self::Retrying => "retrying",
            Self::Failed => "failed",
            Self::Succeeded => "succeeded",
            Self::Finished => "finished",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == s)
    }

    /// The single definition of what each filter means. Adapters implement it in
    /// their own query language and the contract suite checks they agree.
    #[must_use]
    pub fn matches(self, job: &Job) -> bool {
        use fanfold_domain::job::JobState as S;
        match self {
            Self::All => true,
            Self::Active => job.state.is_active(),
            Self::Retrying => job.state == S::Queued && job.last_error.is_some(),
            Self::Failed => job.needs_attention(),
            Self::Succeeded => job.state == S::Succeeded,
            Self::Finished => matches!(job.state, S::Succeeded | S::Failed | S::Cancelled),
        }
    }
}

/// Job totals for the dashboard and metrics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JobCounts {
    /// Queued and never failed.
    pub queued: u64,
    pub running: u64,
    /// Queued again after a failure.
    pub retrying: u64,
    pub succeeded: u64,
    /// Failed and not resolved since.
    pub failed: u64,
    /// Failed, then fixed by a later job for the same target.
    pub resolved: u64,
    pub cancelled: u64,
}

/// Durable job queue and per-job log.
///
/// Contract (checked by `fanfold_testkit::contracts::job_repository`):
/// * at most one *active* (queued or running) job per work;
/// * `claim_next` atomically moves exactly one due `Queued` job to `Running`,
///   oldest `next_attempt_at` first, and is safe under concurrent callers;
/// * `claim_next_except` does the same, passing over jobs that download from a paused
///   site: a series job's site is AO3, a work job's the source it downloads from (the
///   chosen one, else its first link); a work with no link is never passed over;
/// * `save` overwrites a job's mutable fields, and fails with
///   [`RepoError::Conflict`] if that would leave two active jobs for one target;
/// * `resolved_by` belongs to the repository: saving a `Succeeded` job sets it on every
///   unresolved `Failed` job for the same target, and `save` keeps it only while the job
///   it is saving stays `Failed` (whatever the given job carries).
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait JobRepository: Send + Sync {
    async fn enqueue(
        &self,
        target: Target,
        source: JobSource,
        now: Timestamp,
    ) -> Result<EnqueueOutcome, RepoError>;

    async fn claim_next(&self, now: Timestamp) -> Result<Option<Job>, RepoError> {
        self.claim_next_except(now, &[]).await
    }

    /// [`Self::claim_next`], passing over jobs that would download from a `paused` site.
    async fn claim_next_except(
        &self,
        now: Timestamp,
        paused: &[SiteRef],
    ) -> Result<Option<Job>, RepoError>;

    async fn save(&self, job: &Job) -> Result<(), RepoError>;

    async fn get(&self, id: JobId) -> Result<Option<Job>, RepoError>;

    /// Matching jobs, most recently updated first.
    async fn list(&self, filter: JobFilter, limit: u32, offset: u32)
    -> Result<Vec<Job>, RepoError>;

    async fn counts(&self) -> Result<JobCounts, RepoError>;

    /// Re-queue jobs left `Running` by a process that died. Returns how many.
    async fn recover_orphans(&self, now: Timestamp) -> Result<u64, RepoError>;

    async fn append_log(&self, job: JobId, entry: &LogEntry) -> Result<(), RepoError>;

    /// Oldest first.
    async fn logs(&self, job: JobId) -> Result<Vec<LogEntry>, RepoError>;
}

// --------------------------------------------------------------------- library

/// What we remember about a book already in the library. The file name is chosen
/// once and never changes: e-readers key reading progress on the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookRecord {
    pub work: WorkId,
    pub file_name: String,
    pub title: String,
    pub updated_at: Timestamp,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait BookCatalog: Send + Sync {
    async fn get(&self, work: WorkId) -> Result<Option<BookRecord>, RepoError>;
    async fn upsert(&self, record: &BookRecord) -> Result<(), RepoError>;
    /// Known titles for these works; works without a book are simply absent.
    async fn titles(&self, works: &[WorkId]) -> Result<HashMap<WorkId, String>, RepoError>;
    /// Forget a work's book. Returns whether there was one.
    async fn remove(&self, work: WorkId) -> Result<bool, RepoError>;
}

// ------------------------------------------------------------------- work links

/// Which pages (sources) each work is known by, and the one it is downloaded from.
///
/// A source belongs to at most one work. A work is created by its first source: one first
/// added from AO3 is numbered as AO3 numbers it ([`WorkId::numbered_after`]), any other gets
/// the next id from [`fanfold_domain::work::FIRST_ALLOCATED`] up. Links outlive the book:
/// they belong to the work.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait WorkLinks: Send + Sync {
    /// The work `source` belongs to, if any.
    async fn work_for(&self, source: &Source) -> Result<Option<WorkId>, RepoError>;
    /// The work `source` belongs to, created and linked to it if there is none.
    async fn work_for_or_create(
        &self,
        source: &Source,
        now: Timestamp,
    ) -> Result<WorkId, RepoError>;
    /// Link `source` to `work` too (nothing if it already is). [`RepoError::Conflict`] if it
    /// belongs to another work.
    async fn link(&self, work: WorkId, source: &Source, now: Timestamp) -> Result<(), RepoError>;
    /// Every source of the work, in the order they were linked.
    async fn sources(&self, work: WorkId) -> Result<Vec<Source>, RepoError>;
    /// The source chosen to download the work from, if one ever was (else it is downloaded
    /// from its first source, which needs no record: no book predates it).
    async fn preferred(&self, work: WorkId) -> Result<Option<SourceRecord>, RepoError>;
    /// Choose the source the work is downloaded from: one of its own
    /// ([`RepoError::Conflict`] otherwise).
    async fn set_preferred(&self, work: WorkId, record: &SourceRecord) -> Result<(), RepoError>;
}

// --------------------------------------------------------------------- library

/// One book in the library, with what AO3 last said about its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    pub book: BookRecord,
    /// The latest recorded facts; `None` for a book whose work was never observed.
    pub facts: Option<WorkFacts>,
    /// The work's current creators, in AO3's order.
    pub authors: Vec<Author>,
    /// Every current tag, in AO3's order.
    pub tags: Vec<Tag>,
    pub series: Vec<SeriesPart>,
    /// The latest counters.
    pub stats: WorkStats,
    pub last_checked: Option<Timestamp>,
    /// The sites the work has a page on, each once, in the order they were linked.
    pub sites: Vec<SiteRef>,
}

impl LibraryEntry {
    /// The title to show: AO3's latest, else the one the book was saved with.
    #[must_use]
    pub fn title(&self) -> &str {
        self.facts.as_ref().map_or(&self.book.title, |f| &f.title)
    }

    /// Whether every planned chapter is posted (`None`: never observed).
    #[must_use]
    pub fn complete(&self) -> Option<bool> {
        self.facts
            .as_ref()
            .map(|f| f.chapters_total == Some(f.chapters_posted))
    }

    /// The current tags of one kind, in AO3's order.
    pub fn tags_of(&self, kind: TagKind) -> impl Iterator<Item = &str> {
        self.tags
            .iter()
            .filter(move |t| t.kind == kind)
            .map(|t| t.name.as_str())
    }
}

/// Changes whenever anything [`LibraryCatalog`] returns may have changed (a book saved or
/// deleted, a work or series observed, a series followed). Opaque: only compared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LibraryRevision(pub Vec<i64>);

/// One work of a series listing, with its title if it was ever observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesWork {
    /// As the listing names it.
    pub ao3: Ao3WorkId,
    /// The work in the library's records, when it is known there.
    pub work: Option<WorkId>,
    pub title: Option<String>,
}

/// A series that a book in the library belongs to, or that is followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesShelf {
    pub id: SeriesId,
    /// Its latest listing's name, else the name a member work's page gave it.
    pub name: String,
    /// From its latest listing (empty if it was never listed).
    pub summary_html: String,
    /// `None`: never listed, or the listing did not say.
    pub complete: Option<bool>,
    /// The works of its latest listing, in series order (empty if it was never listed).
    pub listed: Vec<SeriesWork>,
    pub followed: bool,
}

/// The library, read whole: it is small enough (thousands of books at most), and every
/// rule about searching, filtering and ordering it then lives in one place, the application.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait LibraryCatalog: Send + Sync {
    /// Cheap to ask: a listing is rebuilt only when it changes.
    async fn revision(&self) -> Result<LibraryRevision, RepoError>;
    /// Every book, in work order.
    async fn shelf(&self) -> Result<Vec<LibraryEntry>, RepoError>;
    /// One book, as listed (`None` when the work has no book).
    async fn entry(&self, work: WorkId) -> Result<Option<LibraryEntry>, RepoError>;
    /// Every series a book belongs to or that is followed, in id order.
    async fn series_shelf(&self) -> Result<Vec<SeriesShelf>, RepoError>;
}

// ---------------------------------------------------------------------- search

/// One book a search found, with its relevance (higher is better; equal for pure filters).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub work: WorkId,
    pub score: f32,
}

/// What a suggestion would add to a search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SuggestionKind {
    Author,
    Series,
    Fandom,
    Relationship,
    Character,
    Tag,
    Warning,
    Language,
    /// A book: picking it opens it.
    Book,
}

impl SuggestionKind {
    /// The field a picked suggestion filters on (`None` for a book).
    #[must_use]
    pub const fn field(self) -> Option<TextField> {
        Some(match self {
            Self::Author => TextField::Author,
            Self::Series => TextField::Series,
            Self::Fandom => TextField::Fandom,
            Self::Relationship => TextField::Relationship,
            Self::Character => TextField::Character,
            Self::Tag => TextField::Tag,
            Self::Warning => TextField::Warning,
            Self::Language => TextField::Language,
            Self::Book => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    /// As shown: "quillandink", "The Harbor Saga".
    pub label: String,
    /// The exact value a picked suggestion filters on (lower-cased).
    pub value: String,
    /// How many books have it.
    pub books: u32,
    /// The book, for [`SuggestionKind::Book`].
    pub work: Option<WorkId>,
}

/// The library as a search index, built from [`LibraryCatalog::shelf`].
#[async_trait]
pub trait SearchIndexer: Send + Sync {
    async fn build(&self, shelf: &[LibraryEntry]) -> Result<Arc<dyn SearchIndex>, SearchError>;
}

/// One built index. Read-only, so any number of requests use it at once.
pub trait SearchIndex: Send + Sync + std::fmt::Debug {
    /// Every book the query matches, best first. The order of equal scores is unspecified.
    fn find(&self, query: &SearchQuery) -> Result<Vec<Hit>, SearchError>;
    /// Values of `field` (any field, for [`TextField::Any`], books included) that start
    /// like `partial` or are close to it, most books first.
    fn suggest(
        &self,
        field: TextField,
        partial: &str,
        limit: usize,
    ) -> Result<Vec<Suggestion>, SearchError>;
}

/// The folder the e-reader syncs from.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait LibraryStore: Send + Sync {
    fn path_of(&self, file_name: &str) -> PathBuf;

    async fn exists(&self, file_name: &str) -> Result<bool, StoreError>;

    /// Atomically place `source` at `file_name`, replacing any previous file, so a
    /// syncing reader never observes a partial book. Consumes `source`.
    async fn publish(&self, source: &Path, file_name: &str) -> Result<(), StoreError>;

    /// Delete a book, and the folders it leaves empty. Returns whether the file existed.
    async fn remove(&self, file_name: &str) -> Result<bool, StoreError>;
}

// -------------------------------------------------------------------- metadata

/// Result of recording an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// A new version was written: something changed since the last observation.
    pub new_version: bool,
}

/// The history of what AO3 said about works and series, and which series are followed.
/// See `fanfold_domain::metadata` for the version-and-span model.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait MetadataStore: Send + Sync {
    /// Record one observation of a work, atomically: always its statistics and "last
    /// checked" time; a new version and span changes only when something changed.
    async fn record_work(
        &self,
        metadata: &WorkMetadata,
        seen_at: Timestamp,
        job: Option<JobId>,
    ) -> Result<Recorded, RepoError>;

    /// Record one listing of a series; a new series version only when it changed.
    async fn record_series(
        &self,
        metadata: &SeriesMetadata,
        seen_at: Timestamp,
        job: Option<JobId>,
    ) -> Result<Recorded, RepoError>;

    /// The latest recorded version and open spans of a work.
    async fn work_state(&self, work: WorkId) -> Result<Option<WorkState>, RepoError>;

    /// Every recorded version of a work with what it changed, oldest first (empty for a
    /// work never observed). Lists keep the order the work's page showed them in.
    async fn work_history(&self, work: WorkId) -> Result<Vec<WorkVersionChanges>, RepoError>;

    /// Start following a series. Idempotent: the first follow's time and source are kept.
    async fn follow_series(
        &self,
        series: SeriesId,
        by: FollowSource,
        at: Timestamp,
    ) -> Result<(), RepoError>;

    /// Stop following a series. Returns whether it was followed.
    async fn unfollow_series(&self, series: SeriesId) -> Result<bool, RepoError>;

    /// The works a series contains, as far as is known: those whose page currently names
    /// it, and those its latest listing showed.
    async fn series_members(&self, series: SeriesId) -> Result<Vec<WorkId>, RepoError>;

    /// The followed series among `candidates`, in the order given.
    async fn followed(&self, candidates: &[SeriesId]) -> Result<Vec<SeriesId>, RepoError>;

    /// The series' library folder, chosen once: the stored one if there is one, otherwise
    /// `proposed`, which is stored.
    async fn claim_series_folder(
        &self,
        series: SeriesId,
        proposed: &str,
    ) -> Result<String, RepoError>;

    /// Best known names: the latest listing's, else the name a work's page showed.
    async fn series_names(
        &self,
        series: &[SeriesId],
    ) -> Result<HashMap<SeriesId, String>, RepoError>;
}

// ------------------------------------------------------------------ downloader

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    pub work: WorkId,
    /// Where to fetch it: the work's AO3 page, or a copy elsewhere.
    pub source: Source,
    /// Existing library file to update incrementally, when there is one.
    pub existing: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedBook {
    /// Finished EPUB in the downloader's scratch space.
    pub path: PathBuf,
    pub title: String,
    /// `false` when an update found nothing new: the file is identical to the one
    /// handed in, so there is nothing to publish or announce.
    pub changed: bool,
    /// Diagnostic output worth keeping in the job log.
    pub log: String,
    /// What the site said about the work during this download.
    pub metadata: Option<WorkMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind}: {message}")]
pub struct DownloadError {
    pub kind: FailureKind,
    pub message: String,
    pub log: String,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait Downloader: Send + Sync {
    async fn download(&self, request: &DownloadRequest) -> Result<DownloadedBook, DownloadError>;

    /// List a series: its facts and its works in order. Fails like a download does.
    async fn list_series(&self, series: SeriesId) -> Result<SeriesMetadata, DownloadError>;

    /// Discard whatever scratch space backs `book`. Called exactly once for every
    /// book `download` returned, after it was published or abandoned. Best effort:
    /// it cannot fail, only log. Whoever creates scratch space removes it.
    async fn release(&self, book: &DownloadedBook);
}

// ---------------------------------------------------------------- book finisher

/// What Fanfold knows about a book's work beyond what the downloader wrote into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookExtras {
    /// What the site said during this download.
    pub metadata: WorkMetadata,
    /// The work's number on AO3, when it has a page there.
    pub ao3: Option<Ao3WorkId>,
    /// The page this download came from.
    pub source: Source,
    /// The work's pages on every site, in the order they were linked.
    pub links: Vec<Source>,
    /// The work's recorded versions, oldest first (this download's included).
    pub history: Vec<WorkVersionChanges>,
    /// The series the book is grouped under when a reader takes only one: the followed
    /// series the library files it under, else the first the work's page names.
    pub main_series: Option<SeriesId>,
    /// When this download happened (the counters are as of then).
    pub fetched_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot finish the book: {0}")]
pub struct FinishError(pub String);

/// Adds what Fanfold knows to a downloaded book before it is published.
///
/// Structured metadata and a cover. Must be idempotent: an update hands the
/// downloader the finished book, and the downloader may carry parts of it over.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait BookFinisher: Send + Sync {
    /// Rewrite the EPUB at `book` in place. On error the file is left as it was.
    async fn finish(&self, book: &Path, extras: &BookExtras) -> Result<(), FinishError>;

    /// Whether `book` already carries what this version of the finisher adds; `false` for a
    /// book finished by an older version, never finished, or unreadable.
    async fn is_current(&self, book: &Path) -> bool;
}

// --------------------------------------------------------------------- cursors

/// A small durable key/value store for resume tokens, such as the mail cursor.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CursorStore: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<String>, RepoError>;
    async fn set(&self, name: &str, value: &str) -> Result<(), RepoError>;
}

// ---------------------------------------------------------------------- events

/// Something changed that a live view may want to refetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    JobChanged(JobId),
    LogAppended(JobId),
    /// Events may have been missed (reconnect, slow consumer): refetch everything.
    Resync,
}

/// A stream of change notifications. Delivery is best effort; consumers refetch
/// state on [`Event::Resync`] instead of relying on seeing every event.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait EventSource: Send + Sync {
    fn subscribe(&self) -> broadcast::Receiver<Event>;
}

/// Can the service do its job right now (is the database reachable)?
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait Readiness: Send + Sync {
    async fn check(&self) -> Result<(), RepoError>;
}

/// How a site downloads come from is doing, as seen by the circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteStatus {
    Healthy,
    /// Downloads are paused; the next probe is due at `retry_at`.
    Degraded {
        retry_at: Timestamp,
    },
    /// A single probe request is in flight.
    Probing,
}

/// The health of each site downloads come from, in the order of `SITES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitesHealth(Vec<(SiteRef, SiteStatus)>);

impl SitesHealth {
    #[must_use]
    pub const fn new(sites: Vec<(SiteRef, SiteStatus)>) -> Self {
        Self(sites)
    }

    /// Every site of `sites` in the same `status`.
    #[must_use]
    pub fn uniform(sites: &SiteSet, status: SiteStatus) -> Self {
        Self(sites.iter().map(|site| (site, status)).collect())
    }

    pub fn iter(&self) -> impl Iterator<Item = (SiteRef, SiteStatus)> + '_ {
        self.0.iter().copied()
    }

    /// The status of `site`, when downloads come from it.
    #[must_use]
    pub fn of(&self, site: SiteRef) -> Option<SiteStatus> {
        self.iter()
            .find(|(s, _)| *s == site)
            .map(|(_, status)| status)
    }

    /// Whether every site is healthy.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.iter().all(|(_, status)| status == SiteStatus::Healthy)
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait SiteStatusSource: Send + Sync {
    fn site_status(&self) -> SitesHealth;
}

// -------------------------------------------------------------------- watching

/// Looks at works' pages on sites that send no update notifications (see
/// [`fanfold_domain::watch`]).
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait PageWatcher: Send + Sync {
    /// Whether pages on `site` can be looked at.
    fn watches(&self, site: SiteRef) -> bool;
    /// What `source`'s page shows now. Only asked for sources on a site it [`watches`].
    ///
    /// [`watches`]: PageWatcher::watches
    async fn look(&self, source: &Source) -> Result<PageState, LookError>;
}

/// One work the watcher looks after: a work in the library, the page it downloads from, and
/// what was seen there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    pub work: WorkId,
    pub source: Source,
    pub watch: Watch,
}

/// What the watcher remembers about each page it looks at.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait WatchStore: Send + Sync {
    /// Every work with a book in the library whose download source (the chosen one, else its
    /// first) is on one of `sites`, with what is known about that page.
    async fn watched(&self, sites: &[SiteRef]) -> Result<Vec<Watched>, RepoError>;
    /// A look at `source` at `at`: it showed `seen`, or failed (`None`, which keeps what an
    /// earlier look saw).
    async fn record_look(
        &self,
        source: &Source,
        seen: Option<PageState>,
        at: Timestamp,
    ) -> Result<(), RepoError>;
}

// -------------------------------------------------------------------- notifier

/// What a finished download brought, for notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadDetails {
    pub metadata: WorkMetadata,
    /// What was recorded about the work before this download (`None` on a first download, or
    /// after the history was started afresh): what an update changed is the difference.
    pub previous: Option<WorkState>,
    /// The chapters this update added, in order. Empty on a first download.
    pub new_chapters: Vec<Chapter>,
    /// Where the book is in the library.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyEvent {
    Downloaded {
        job: JobId,
        work: WorkId,
        /// The page it was downloaded from.
        url: String,
        title: String,
        updated: bool,
        /// Present when the site told us about the work during the download.
        details: Option<Box<DownloadDetails>>,
    },
    /// A series was listed and its works queued.
    SeriesListed {
        job: JobId,
        series: SeriesId,
        name: String,
        works: usize,
        queued: usize,
    },
    GaveUp {
        job: JobId,
        target: Target,
        /// The work's or series' name, when known.
        title: Option<String>,
        /// Its page, when known.
        url: Option<String>,
        kind: FailureKind,
        message: String,
        /// Failures that counted against the job, and how many it was allowed.
        attempts: u32,
        max_attempts: u32,
    },
    /// A site's circuit breaker opened: the site is having trouble.
    SiteDegraded {
        site: SiteRef,
        kind: FailureKind,
        /// The failure that tipped it over.
        message: String,
        /// When the next probe download may run.
        retry_at: Timestamp,
        /// Jobs waiting meanwhile, when known.
        waiting: Option<u64>,
    },
    SiteRecovered {
        site: SiteRef,
        /// When the trouble began, when known.
        down_since: Option<Timestamp>,
        at: Timestamp,
    },
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify(&self, event: &NotifyEvent) -> Result<(), NotifyError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adapters persist these strings (the database has a CHECK on them).
    #[test]
    fn log_levels_have_stable_names() {
        assert_eq!(LogLevel::Info.as_str(), "info");
        assert_eq!(LogLevel::Warn.as_str(), "warn");
        assert_eq!(LogLevel::Error.as_str(), "error");
    }

    fn job(state: fanfold_domain::job::JobState, error: Option<&str>) -> Job {
        use fanfold_domain::{
            job::{JobId, JobSource},
            work::WorkId,
        };
        let t = Timestamp::from_second(1).unwrap();
        let mut job = Job::new(JobId::new(1), WorkId::new(1).unwrap(), JobSource::Mail, t);
        job.state = state;
        job.last_error = error.map(str::to_owned);
        job
    }

    #[test]
    fn filters_have_one_definition() {
        use fanfold_domain::job::JobState::{Cancelled, Failed, Queued, Running, Succeeded};
        // state, last_error -> which filters match
        let table: [(_, Option<&str>, &[JobFilter]); 7] = [
            (Queued, None, &[JobFilter::All, JobFilter::Active]),
            (
                Queued,
                Some("503"),
                &[JobFilter::All, JobFilter::Active, JobFilter::Retrying],
            ),
            (Running, None, &[JobFilter::All, JobFilter::Active]),
            (
                Running,
                Some("old error"),
                &[JobFilter::All, JobFilter::Active],
            ),
            (
                Succeeded,
                None,
                &[JobFilter::All, JobFilter::Succeeded, JobFilter::Finished],
            ),
            (
                Failed,
                Some("x"),
                &[JobFilter::All, JobFilter::Failed, JobFilter::Finished],
            ),
            (Cancelled, None, &[JobFilter::All, JobFilter::Finished]),
        ];
        for (state, error, expected) in table {
            let j = job(state, error);
            for filter in JobFilter::ALL {
                assert_eq!(
                    filter.matches(&j),
                    expected.contains(&filter),
                    "{state} {error:?} {filter:?}"
                );
            }
        }
    }

    #[test]
    fn filter_names_roundtrip() {
        for f in JobFilter::ALL {
            assert_eq!(JobFilter::parse(f.as_str()), Some(f));
        }
        assert_eq!(JobFilter::parse("nope"), None);
    }
}

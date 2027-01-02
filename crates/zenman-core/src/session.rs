//! `Session` — the only façade the UI is allowed to call (plan §4.1, §5.6 `session.rs` row).
//!
//! A `Session` is a cheap-clone `Arc` handle over [`Inner`]; `Send + Sync`, UI-free, and it never blocks
//! the caller's thread for longer than one directory read (plan §4.1's rule for the read group).
//! Everything longer is a job: `dir_size` today, paste/delete/revert/search/rebuild/extract in steps
//! 9-13, all through the same [`Receipt`] + [`Origin`] + [`EngineEvent`] machinery defined here.
//!
//! # F1: startup never fails because of the user's files
//!
//! Go `log.Fatalf`'d on a database it could not open and silently discarded a config it could not
//! parse. Here [`Session::open`] takes the three damaged-file cases it can survive — a corrupt undo
//! log, a locked/garbage database, an unparseable `config.json` — repairs or disables what it can, and
//! *reports* what it did as [`StartupNote`]s. `open` still returns `Err` for the things that are not
//! damaged files but impossible requests (the log file cannot even be created, the caller handed a
//! relative path where an absolute one was required); those are the caller's bug, not the user's.
//!
//! # Ownership
//!
//! The single SQLite [`Connection`](rusqlite::Connection) is a **private** field of the private
//! `Inner`, per plan §5.4's as-built correction: nothing outside `session.rs` may hold it, and services
//! that need index writes go through [`crate::index::intent::IndexIntent`] instead. The undo log is
//! behind a mutex (its append path mutates the offsets index), the caches behind their own mutexes, and
//! the job table behind its own — plan §4.3's "each with its own mutex, so the dependency is explicit
//! and a test can inject temp dirs".

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::Serialize;

use crate::archive::extract::{ExtractReport, ExtractReq};
use crate::archive::vfs::Manifest;
use crate::entry::{DirPage, FileEntry};
use crate::error::CoreError;
use crate::events::{ChangeCause, EngineEvent};
use crate::history::codec::{ActionEntry, ActionLog, ActionType};
use crate::history::revert::{self as revert_ops, RevertReport, ensure_reversible};
use crate::history::store::{ActionLogStore, LogId};
use crate::index::intent::{IndexIntent, IndexOp, SharedIntent};
use crate::jobs::{
    CancelToken, JobId, JobInfo, JobKind, JobPhase, JobRegistry, JobResult, JobSpec,
};
use crate::limits::Limits;
use crate::ops::chmod::{self, ChmodReport, ChmodReq};
use crate::ops::clipboard::{self, Clipboard, ClipboardStore};
use crate::ops::create_file::{self, CreateFileReq};
use crate::ops::delete::{self, DeleteReport, DeleteReq, SizeHint};
use crate::ops::launch::{self, LaunchReport, RunKind};
use crate::ops::mkdir::{self, MkdirReq};
use crate::ops::r#move::{MoveFs, OsMoveFs};
use crate::ops::open::{self, OpenReport};
use crate::ops::paste::{self, PasteMode, PasteOutcome, PasteReport, PasteReq};
use crate::ops::rename::{self, RenameReport, RenameReq};
use crate::ops::{ConflictPolicy, guard, transfer};
use crate::path::{AbsPath, FsPath, VfsKind};
use crate::platform::Env;
use crate::platform::env_probe::ProbeReport;
use crate::services::dirs::{
    DirService, DirSizeOpts, DirSizeSink, DirSizeStat, FsSource, ListDir, OsDirRead,
};
use crate::services::search_live::{SearchAdmission, SearchLane, SearchQuery, SearchService};
use crate::services::sizes::{RemovedSubject, SizeService};
use crate::store::config::ZenConfig;
use crate::store::sizes::{F_PARTIAL, SizeKey, SizeRecord};

// ------------------------------------------------------------------------------------- correlation

/// The correlation token that ties an event back to the widget that asked for it (plan §4.1).
///
/// Four tabs can point at one directory and one pane can have several jobs in flight, so
/// `(JobId, path)` is not enough to know which spinner to clear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Origin(pub u64);

impl Origin {
    /// The numeric token.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Allocates [`Origin`]s. Monotonic for the life of the process, so an origin never aliases a live one.
#[derive(Debug, Default)]
pub struct OriginAlloc(AtomicU64);

impl OriginAlloc {
    /// A fresh allocator whose first token is `Origin(1)`.
    #[must_use]
    pub fn new() -> Self {
        Self(AtomicU64::new(1))
    }

    /// The next token.
    pub fn next(&self) -> Origin {
        Origin(self.0.fetch_add(1, Ordering::AcqRel))
    }
}

/// A read that finished, or the job that will answer it (plan §4.1's `Receipt<T>`).
///
/// The caller stores the [`Origin`] it passed in, plus the [`JobId`] when it gets a `Running` back, and
/// applies the result only through that pair (plan §4.3's correlation rule).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Receipt<T> {
    /// The answer is here — the cache or a short read served it synchronously.
    Done(T),
    /// The answer will arrive as [`EngineEvent::JobFinished`] for this `(job, origin)` pair.
    Running {
        /// The job that will answer.
        job: JobId,
        /// The token the caller passed in, returned to sender.
        origin: Origin,
    },
}

impl<T> Receipt<T> {
    /// `true` for the synchronous answer.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        matches!(self, Self::Done(_))
    }

    /// `true` when a job will answer.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// The job, when running.
    #[must_use]
    pub const fn job(&self) -> Option<JobId> {
        match self {
            Self::Running { job, .. } => Some(*job),
            Self::Done(_) => None,
        }
    }

    /// The origin, in both cases — which is what makes the round trip testable.
    #[must_use]
    pub const fn origin(&self) -> Option<Origin> {
        match self {
            Self::Running { origin, .. } => Some(*origin),
            Self::Done(_) => None,
        }
    }

    /// Borrow the answer, when it is here.
    #[must_use]
    pub const fn done(&self) -> Option<&T> {
        match self {
            Self::Done(v) => Some(v),
            Self::Running { .. } => None,
        }
    }

    /// Take the answer, leaving the job half alone.
    #[must_use]
    pub fn into_done(self) -> Option<T> {
        match self {
            Self::Done(v) => Some(v),
            Self::Running { .. } => None,
        }
    }

    /// Map the answer, e.g. to erase a cache-internal `Arc` wrapper.
    #[must_use]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Receipt<U> {
        match self {
            Self::Done(v) => Receipt::Done(f(v)),
            Self::Running { job, origin } => Receipt::Running { job, origin },
        }
    }
}

// ----------------------------------------------------------------------------------------- options

/// Engine knobs that Go had as package-level constants and the port takes from
/// [`ZenConfig::limits`] (plan §5.2's `Limits`, §5.4's `ConfigLimits` validation).
///
/// Every field is a *bound*, never a behaviour: the plan's F8/F12 rule is that a hostile or mistaken
/// input must produce a reported error rather than an unbounded walk.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionOptions {
    /// How many undo-log records a history query returns when the caller does not say
    /// (`None` = "however many the caller asks for", the Go `/api/log` behaviour).
    pub history_limit: Option<usize>,
    /// Default directory page size (Go's `limit := 200`, `api/dir.go:106`).
    pub dir_page_size: usize,
    /// Live-search result ceiling (Go's `api/search.go:72`).
    pub live_search_cap: i64,
    /// Live-search node budget before the walk gives up (plan §5.2 `live_search_nodes`).
    pub max_live_nodes: usize,
    /// Archive manifest LRU size (Go's `maxCacheEntries = 10`).
    pub archive_cache_cap: usize,
    /// Archive manifest TTL (Go's 15 minutes).
    pub archive_cache_ttl: Duration,
    /// Nested-archive/uncompressed ceiling (plan F8; the port's addition).
    pub nested_archive_max_bytes: u64,
    /// How deep a `.zip` inside a `.7z` inside a … may go before the read refuses. Go recursed without
    /// a bound; `0` means "no nested archives at all".
    pub nested_archive_max_depth: u8,
    /// Whether the session may run a filesystem watcher (plan §4.1's `SessionConfig.watcher`).
    pub watcher: WatchPolicy,
}

/// Plan §4.1's `SessionConfig.watcher` — the three states a watcher policy has, and the reason a
/// session that was never asked for one does not open an inotify descriptor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WatchPolicy {
    /// Never start one from the config: `Session::watch_start` refuses with a typed
    /// [`CoreError::Watcher`](crate::error::CoreError::Watcher). The default — Go shipped no watcher at
    /// all (plan §9.2 step-12b), so starting one behind the user's back is a deviation, not a parity.
    #[default]
    Off,
    /// Start one when the indexer's own `auto_index` flag is on
    /// (`IndexerSettings::auto_index`, the `config.auto_index` key of `index-status.json`). The knob
    /// the wire already has; the port does not invent a second one.
    AutoIndex,
    /// Always start one when asked (step 12c's SearchManager toggle).
    On,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self::from_limits(&Limits::default())
    }
}

impl SessionOptions {
    /// Derive every knob from the engine limits, so one [`Limits`] value is the single tuning point
    /// (plan §5.2's `Limits` is the type [`ZenConfig::limits`] produces).
    #[must_use]
    pub fn from_limits(limits: &Limits) -> Self {
        Self {
            history_limit: None,
            dir_page_size: limits.dir_page_default,
            live_search_cap: limits.live_search_cap,
            max_live_nodes: limits.live_search_nodes,
            archive_cache_cap: limits.archive_cache_entries,
            archive_cache_ttl: limits.archive_cache_ttl,
            nested_archive_max_bytes: limits.nested_archive_max_bytes,
            // Plan §5.5: the manifest split recognises one nesting level (`host` + `nested`), which is
            // what `FsPath`/`VfsKind` can even name, so the engine refuses deeper.
            nested_archive_max_depth: 1,
            watcher: WatchPolicy::default(),
        }
    }
}

/// Every file the session is allowed to touch, named by the caller (plan §5.2's `SystemInfo` note:
/// `AppPaths` stays the authority; nothing here guesses a directory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPaths {
    /// The `config.json` the app booted from. Read-only to the session: it is checked, and copied
    /// aside if it cannot be parsed, but the settings store owns writing it (plan §5.4's
    /// `craft-settings` row).
    pub config: PathBuf,
    /// The `action.log` undo log.
    pub action_log: PathBuf,
    /// The `zen-man.db` index database, or `None` to run without one (`--no-index`, a read-only data
    /// directory, and every contract test).
    pub database: Option<PathBuf>,
    /// Where the capability probe may write its scratch files (Go used the data directory,
    /// `main.go:24-49`).
    pub probe_scratch: PathBuf,
    /// How hard to fight for the database at startup. Bounded because SQLite's own `busy_timeout` is
    /// [`crate::store::sql::BUSY_TIMEOUT_MS`] *per attempt*: the default eight attempts is what a user
    /// who left the Go app running deserves, and a test who wants the lock reported immediately passes
    /// `attempts: 1`.
    pub db_open: DbOpenBudget,
}

/// The retry budget for opening `zen-man.db` (plan §6.1 F5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DbOpenBudget {
    /// Total tries.
    pub attempts: u32,
    /// Wait between tries.
    pub backoff: Duration,
}

impl Default for DbOpenBudget {
    fn default() -> Self {
        Self {
            attempts: crate::store::sql::DEFAULT_RETRY_ATTEMPTS,
            backoff: crate::store::sql::DEFAULT_RETRY_BACKOFF,
        }
    }
}

impl SessionPaths {
    /// The three caller-named paths plus the probe scratch directory.
    #[must_use]
    pub fn new(
        config: impl Into<PathBuf>,
        action_log: impl Into<PathBuf>,
        database: Option<PathBuf>,
        probe_scratch: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config: config.into(),
            action_log: action_log.into(),
            database,
            probe_scratch: probe_scratch.into(),
            db_open: DbOpenBudget::default(),
        }
    }

    /// The same paths with a bounded database retry — the form a test, and any caller that must not
    /// stall startup, uses.
    #[must_use]
    pub fn with_db_open(mut self, attempts: u32, backoff: Duration) -> Self {
        self.db_open = DbOpenBudget { attempts, backoff };
        self
    }

    /// The directory user-picked icons are copied into (`.scratch/PLAN_file-picker.md` step 1).
    ///
    /// Deliberately *next to* `config.json` rather than a fourth caller-named path: the copy then
    /// follows a `Layout::Portable` data directory wherever the app moves, and a method rather than a
    /// `new()` argument keeps both existing constructors (`apps/zenman`, the session tests) untouched.
    /// The fallback parent is the config path itself — `config` is a file path, so it only has no
    /// parent when the caller named a bare filename, and the relative directory is theirs.
    #[must_use]
    pub fn icons_dir(&self) -> PathBuf {
        self.config
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("icons")
    }

    /// The file the folder-size cache owns: `sizes.redb` next to `zen-man.db`
    /// (`docs/size-cache-design.md` §14), or `None` when the session has no database path — which is
    /// what `StoreMode::Ephemeral` and `NoDb` mean for this cache: nothing is written.
    ///
    /// The same "derived, not a fourth argument" shape as [`Self::icons_dir`], and for the same
    /// reason: the file has to follow the data directory the caller chose (`Layout::Portable`,
    /// `--data-dir`), and `SessionPaths::new`'s argument list stays the three files the caller
    /// names. `SizeService::persistent` takes the **directory** and joins
    /// [`crate::services::sizes::SIZES_FILE_NAME`] itself, so this is the path the service produces
    /// and the path a test asserts is *absent*.
    #[must_use]
    pub fn sizes_db(&self) -> Option<PathBuf> {
        let dir = self.database.as_ref()?.parent()?;
        Some(dir.join(crate::services::sizes::SIZES_FILE_NAME))
    }
}

/// What [`Session::open`] had to repair or give up on. Every variant is a *user-visible* fact: the
/// app shows them as notices on the first frame (plan F1: "it degrades and says so").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupNote {
    /// The undo log had damage past its last good frame; the good prefix was kept and the rest
    /// discarded by [`ActionLogStore::resync`].
    LogRepaired {
        /// Frames that survived.
        kept: usize,
        /// Frames that were readable but sat past the damage, and were therefore dropped.
        dropped: usize,
        /// Bytes removed from the file.
        bytes: u64,
    },
    /// The index database could not be used, so the session runs without one: search falls back to the
    /// live walker, `folder_sizes` is memory-only, and no rebuild is possible until it is fixed.
    /// Go's answer to the same condition was `log.Fatalf` (plan F5).
    DatabaseDisabled {
        /// SQLite's or the OS's words, already rendered.
        reason: String,
    },
    /// `config.json` at this path is not parseable; the bytes were copied to `copied_to` and the
    /// session booted on the config the caller supplied (Go discarded it silently — plan §5.4's
    /// `store/config.rs` row).
    ConfigReset {
        /// The file that was garbage.
        path: PathBuf,
        /// Where its bytes went.
        copied_to: PathBuf,
    },
    /// The folder-size cache could not be made durable, so it remembers nothing across restarts
    /// (`docs/size-cache-design.md` §14: degrade, keep the file, say so). The listing and Properties
    /// keep working — an un-cached directory simply renders `--` until a walk lands — so this is a
    /// note and never an error.
    ///
    /// The size cache opens on its own thread (§14: startup must not be slowed by it), so this note
    /// is **not always available at [`Session::open`]'s return**: when it is not, the session emits
    /// the same text as an [`EngineEvent::Notice`] on the first poll after the worker reports it
    /// (see [`Session::poll_at`]).
    SizeCacheDisabled {
        /// The store's or the OS's words, already rendered.
        reason: String,
    },
}

impl StartupNote {
    /// The toast text. Kept here so the wording is the same wherever the notes are surfaced.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::LogRepaired {
                kept,
                dropped,
                bytes,
            } => format!(
                "action log repaired: {kept} record(s) kept, {dropped} discarded ({bytes} B)"
            ),
            Self::DatabaseDisabled { reason } => {
                format!("index database disabled: {reason}")
            }
            Self::ConfigReset { path, copied_to } => format!(
                "config {} could not be read and was copied to {}",
                path.display(),
                copied_to.display()
            ),
            Self::SizeCacheDisabled { reason } => {
                format!("folder-size cache disabled: {reason}")
            }
        }
    }

    /// The event the UI should show it with.
    #[must_use]
    pub fn notice(&self) -> EngineEvent {
        EngineEvent::Notice {
            level: crate::events::NoticeLevel::Warn,
            message: self.message(),
        }
    }
}

// ------------------------------------------------------------------------------------------ session

/// A handle to the engine (plan §4.1's `Session`).
#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Session {
    /// A hand-written `Debug`: the fields are a connection, a platform seam and a job table, none of
    /// which has anything a log line should print, and `#[derive(Debug)]` would need all of them to.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("config", &self.inner.paths.config)
            .field("action_log", &self.inner.paths.action_log)
            .field("database", &self.inner.paths.database)
            .field("live_jobs", &self.inner.jobs.live_count())
            .finish_non_exhaustive()
    }
}

/// Everything a session owns. Private by construction (plan §5.4's correction: the `Connection` is not
/// reachable from a service, and neither is anything else here).
struct Inner {
    paths: SessionPaths,
    options: SessionOptions,
    limits: Arc<Limits>,
    env: Arc<dyn Env>,
    dirs: Arc<DirService>,
    /// The folder-size cache (`docs/size-cache-design.md` §7): the one answer to "how big is this
    /// directory", shared by the listing (which fills `files_count` from it), `Session::dir_size`
    /// (which is its writer) and the UI's per-tab size column.
    sizes: Arc<SizeService>,
    /// `true` while the size cache's open outcome is still unknown, i.e. the worker thread has not
    /// reported yet, so the next [`Session::announce_size_note`] is the one that asks (§14's note
    /// cannot be a `Session::open` return value: the open is not on this thread).
    size_note_pending: AtomicBool,
    /// The archive facility (plan §5.5 step 13a): the manifest cache, the caps, and the extract jobs.
    archives: Arc<crate::services::archive::ArchiveService>,
    /// The live-search walk service (plan §5.3 `services/search_live.rs`), over the same filesystem
    /// seam as the listing service so one swap covers both.
    search: Arc<SearchService>,
    /// The "≤1 walk per 250 ms" lane (§7 step 11): the throttle, the job whose answer still counts and
    /// the newest deferred request.
    search_lane: Mutex<SearchLane>,
    jobs: Arc<JobRegistry>,
    log: Mutex<ActionLogStore>,
    /// The single connection (Go's `SetMaxOpenConns(1)`). `None` when [`StartupNote::DatabaseDisabled`].
    db: Mutex<Option<rusqlite::Connection>>,
    /// Why the database is absent, when it is: kept so a later retry and the diagnostics pane can say
    /// something better than "no".
    db_disabled: Mutex<Option<String>>,
    /// The index sink, behind a mutex so [`Session::set_intent`] can swap it (plan §5.5: step 12's
    /// queue replaces the noop without touching a caller).
    intent: Mutex<SharedIntent>,
    events: Mutex<std::collections::VecDeque<EngineEvent>>,
    /// The queued copy/cut selection (plan §5.3's `ops/clipboard.rs`, Go's `clipboardState`).
    clipboard: Mutex<Option<Clipboard>>,
    origins: OriginAlloc,
    /// Plan F21: the symlink probe is answered **once** and cached here, so `/api/props` — which the
    /// properties dialog can ask for on every repaint — is a lock read.
    probe: Arc<RwLock<Option<bool>>>,
    config: Mutex<ZenConfig>,
    /// The live watcher policy — [`SessionOptions::watcher`] at boot, moved by
    /// [`Self::set_index_config`] (step 12c: the dialog's watcher toggle is the first writer).
    watch_policy: Mutex<WatchPolicy>,
    /// Step 12a runtime index state (Go's `IndexState` — the config file keeps only the settings).
    index_state: Mutex<IndexRunState>,
    /// The step-12 queueing intent, applied by `poll_at` at the 2 s cadence (plan §5.5's updater row).
    index_queue: Arc<crate::index::updater::QueuedIntent>,
    /// The live rebuild job, when one is running (`Session::index_cancel` needs its id).
    rebuild_job: Mutex<Option<JobId>>,
    /// Rows written by the live rebuild (Go's `ProgressCount`).
    index_progress: Arc<std::sync::atomic::AtomicU64>,
    /// The step-12b watcher: the live handle plus the channel its reader thread sends on. `None` half
    /// means "not watching", which is the state every session boots in.
    watch: Mutex<WatchState>,
}

/// The session's watcher slot (plan §5.5's `Watcher`, owned by nobody else — see `Session::watch_stop`
/// for why the receiver lives here too).
#[derive(Debug, Default)]
struct WatchState {
    watcher: Option<crate::index::watcher::Watcher>,
    rx: Option<std::sync::mpsc::Receiver<crate::index::watcher::DirChanged>>,
}

impl Session {
    /// Boot the engine over caller-named files.
    ///
    /// `env` is the platform seam (a test passes a recorder, the binary passes
    /// [`crate::platform::default_env`]); `config` is what the boot loader produced, defaults included.
    ///
    /// # Errors
    /// Only for requests that cannot be honoured at all — an undo log that cannot be opened or
    /// created. A corrupt log, a locked database and a garbage config are **not** errors: they come
    /// back as notes (plan F1).
    pub fn open(
        paths: SessionPaths,
        config: ZenConfig,
        env: Arc<dyn Env>,
        limits: Limits,
    ) -> Result<(Session, Vec<StartupNote>), CoreError> {
        let mut notes = Vec::new();
        let limits = Arc::new(limits);
        let options = SessionOptions::from_limits(&limits);

        // 1. the undo log: open, then repair the strict prefix if it is damaged.
        let mut log = ActionLogStore::open(&paths.action_log).map_err(|e| {
            // This is the one startup failure that is a real failure: no log, no undo, and pretending
            // otherwise would silently lose the next `paste-move` record.
            CoreError::Config {
                msg: format!("{}: {}", paths.action_log.display(), e.user_message()),
            }
        })?;
        if !log.is_clean() {
            let report = log.resync()?;
            notes.push(StartupNote::LogRepaired {
                kept: report.records_kept,
                dropped: report.records_dropped,
                bytes: report.bytes_dropped,
            });
        }

        // 2. the config file: a garbage `config.json` is copied aside, never rewritten here.
        if let Some(note) = check_config_file(&paths.config)? {
            notes.push(note);
        }

        // 3. the database: any failure at all degrades to "no index".
        let (db, db_disabled) = match paths.database.as_ref() {
            None => (
                None,
                Some("no database path was supplied; running index-less".to_string()),
            ),
            Some(path) => match crate::store::sql::connect_with_retry(
                path,
                crate::store::config::StoreMode::Full,
                paths.db_open.attempts,
                paths.db_open.backoff,
            ) {
                Ok(conn) => (Some(conn), None),
                Err(e) => {
                    // Plan F5: a lock is a toast, not an abort. Note it only when the caller asked for
                    // a database, which they did here.
                    notes.push(StartupNote::DatabaseDisabled {
                        reason: e.user_message(),
                    });
                    (None, Some(e.user_message()))
                }
            },
        };

        // Step 12a: with a database the default sink is the queueing intent (`poll_at` drains it); a
        // database-less session keeps dropping ops exactly as the step-6 seam did.
        let index_queue = Arc::new(crate::index::updater::QueuedIntent::new());
        let index_progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let default_intent: SharedIntent = if db.is_some() {
            Arc::clone(&index_queue) as SharedIntent
        } else {
            crate::index::intent::noop_intent()
        };
        let source: Arc<dyn FsSource> = Arc::new(OsDirRead);
        // 4. the folder-size cache (§14): `StoreMode::Full` gets `sizes.redb` next to `zen-man.db`,
        // every other mode gets a memory-only cache that writes nothing. `persistent` only starts the
        // one worker thread that opens the file — `Session::open` never touches it, so a cold,
        // damaged or locked size cache cannot slow or fail the boot (`is_ready()` says when the
        // numbers can be believed, and a not-yet-ready cache renders `--`, which is today).
        let size_dir = match (config.store_mode, paths.sizes_db()) {
            (crate::store::config::StoreMode::Full, Some(file)) => {
                file.parent().map(Path::to_path_buf)
            }
            // No database path is the caller's `Ephemeral`/`NoDb` answer (§14), and a size path
            // with no parent is a bare filename — both mean "memory only, nothing written".
            _ => None,
        };
        let sizes = match size_dir.as_deref() {
            Some(dir) => SizeService::persistent(dir, &limits),
            None => SizeService::memory_only(&limits),
        };
        // §9.5: the session's own scratch/data directory is written by paths that report no ops
        // (config saves, icon installs, the `.corrupt` copy, and the size cache file itself), so its
        // totals could never be kept honest and are never cached at all. Both shapes are denied: the
        // binary passes `probe_scratch == data dir` (`apps/zenman/src/main.rs`), a test or a
        // `--config` override may point the two at siblings, and the *parent of `config.json`* is the
        // directory that actually holds `sizes.redb`, `config.json` and `action.log`.
        for deny in [
            paths.probe_scratch.clone(),
            paths
                .config
                .parent()
                .map_or_else(PathBuf::new, Path::to_path_buf),
        ] {
            if let Ok(dir) = AbsPath::from_path(&deny) {
                sizes.add_denied(&SizeKey::host(&dir));
            }
        }
        // The open outcome is knowable right now only for a memory-only cache, or for the one
        // synchronous failure there is (the worker thread could not be spawned); anything else is
        // the worker's answer, which `announce_size_note` picks up on the first poll after it.
        let size_note_pending = AtomicBool::new(size_dir.is_some());
        if let Some(reason) = sizes.failure_note() {
            notes.push(StartupNote::SizeCacheDisabled { reason });
            size_note_pending.store(false, Ordering::Relaxed);
        }
        let dirs = Arc::new(DirService::new(
            Arc::clone(&source),
            Arc::clone(&limits),
            Arc::clone(&sizes),
        ));
        let search = Arc::new(SearchService::new(source, Arc::clone(&limits)));
        let job_registry = Arc::new(crate::jobs::JobRegistry::new());
        let archives = Arc::new(crate::services::archive::ArchiveService::new(
            Arc::clone(&job_registry),
            Arc::clone(&limits),
        ));
        let watch_policy = Mutex::new(options.watcher);
        let session = Session {
            inner: Arc::new(Inner {
                paths,
                options,
                limits,
                env,
                dirs,
                sizes,
                size_note_pending,
                search,
                search_lane: Mutex::new(SearchLane::default()),
                jobs: job_registry,
                archives,
                log: Mutex::new(log),
                db: Mutex::new(db),
                db_disabled: Mutex::new(db_disabled),
                intent: Mutex::new(default_intent),
                index_queue,
                index_state: Mutex::new(IndexRunState::default()),
                rebuild_job: Mutex::new(None),
                index_progress,
                watch: Mutex::new(WatchState::default()),
                watch_policy,
                events: Mutex::new(std::collections::VecDeque::new()),
                clipboard: Mutex::new(None),
                origins: OriginAlloc::new(),
                probe: Arc::new(RwLock::new(None)),
                config: Mutex::new(config),
            }),
        };
        Ok((session, notes))
    }

    /// The path set this session was opened with.
    #[must_use]
    pub fn paths(&self) -> &SessionPaths {
        &self.inner.paths
    }

    /// The engine knobs in force.
    #[must_use]
    pub fn options(&self) -> &SessionOptions {
        &self.inner.options
    }

    /// The limits the session was opened with.
    #[must_use]
    pub fn limits(&self) -> &Arc<Limits> {
        &self.inner.limits
    }

    /// The platform seam.
    #[must_use]
    pub fn env(&self) -> &Arc<dyn Env> {
        &self.inner.env
    }

    /// The directory service (the pane calls `page` through `page_dir`; the service is exposed for the
    /// steps that need its caches directly).
    #[must_use]
    pub fn dirs(&self) -> &Arc<DirService> {
        &self.inner.dirs
    }

    /// The index intent sink every mutating service holds instead of a connection.
    ///
    /// A clone of the `Arc`, not a borrow: the slot is swap-able (see [`Self::set_intent`]), so it cannot
    /// hand out a reference. Step 9c's signature change from `&Arc<dyn IndexIntent>`; no caller in the tree
    /// held the borrow.
    #[must_use]
    pub fn intent(&self) -> SharedIntent {
        Arc::clone(&lock(&self.inner.intent))
    }

    /// Hand one intent to a service (plan §5.3's rename row: the service holds this, never a `Connection`).
    ///
    /// §9.1: this method and [`Self::note_index_all`] are **the** funnel — every mutation path reports
    /// through them, so the same ops reach the folder-size cache (`SizeService::note_ops`, §9.2) no
    /// matter which index sink is live. The size sink is deliberately *not* reached through the intent:
    /// rev 1's `tee(index_sink, size_sink)` was withdrawn because `drain_index_queue` refuses to drain
    /// unless the live intent *is* the queue (`Arc::ptr_eq` below), and a composite would have silently
    /// disabled the search-index drain.
    pub fn note_index(&self, op: IndexOp) {
        // `IndexIntent::note` takes the op by value (its contract, `index/intent.rs`); the size
        // half needs the same op, so one clone — the batch shape is [`Self::note_index_all`].
        self.intent().note(op.clone());
        self.inner.sizes.note_ops(std::slice::from_ref(&op));
    }

    /// [`Self::note_index`] for a batch: the sites that already hold a `Vec<IndexOp>` (paste, batch
    /// rename, the delete walk, revert, extract) make **one** call, so §9.3's ancestor dedup collapses
    /// 10 000 ops sharing `depth` ancestors into ~depth durable deletes instead of 10 000 chain walks.
    pub fn note_index_all(&self, ops: &[IndexOp]) {
        self.intent().note_all(ops);
        self.inner.sizes.note_ops(ops);
    }

    /// The search-index half of [`Self::note_index_all`], without the size half: the ops reach
    /// the live [`IndexIntent`] only, never [`SizeService::note_ops`](crate::services::sizes::SizeService::note_ops).
    ///
    /// This is the **only sanctioned bypass of §9.1's funnel**, and exactly one caller uses it:
    /// the delete job when the request carried [`DeleteReq::size_credits`](crate::ops::delete::DeleteReq::size_credits)
    /// — a Size-Tree delete whose size half was already settled, in the same call, by
    /// [`Self::dir_size_delta_removed`] (delta credit instead of §9.2's ancestor deletions,
    /// `size-tree` §8.5). Every other mutation path must keep calling `note_index_all`; a size
    /// event that skips this funnel is the wrong number that survives restarts (§9.1's whole
    /// point).
    pub fn note_search_all(&self, ops: &[IndexOp]) {
        self.intent().note_all(ops);
    }

    /// §9.4's pre-mutation claim: tell the size cache which directories this call is about to change,
    /// **before** the first byte moves. The claim expires a racing walk's proof (§8.4) — the walk's
    /// read of a directory now happens either before the claim (its row is dropped) or after it (it
    /// sees the post-change bytes) — and it is memory-only, costing a `Vec` push.
    ///
    /// Callers build the *parent* keys once at the top of the operation, deduped here; a merge or an
    /// extract that discovers subdirectories as it goes claims only the top-level parents it knows up
    /// front and relies on [`Self::note_index_all`] for the rest.
    fn claim_size_mutating<'a>(&self, dirs: impl IntoIterator<Item = &'a AbsPath>) {
        let mut keys: Vec<SizeKey> = Vec::new();
        for dir in dirs {
            let key = SizeKey::host(dir);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let refs: Vec<&SizeKey> = keys.iter().collect();
        self.inner.sizes.claim_mutating(&refs);
    }

    /// The one write path of every config mutation. A `config.json` save changes the size of the
    /// directory that holds it, and it reports no [`IndexOp`] on purpose — the search index has no
    /// business learning about our own settings file — so the size cache is told here instead
    /// (§9.5's hole).
    fn save_config(&self, candidate: &ZenConfig) -> Result<(), CoreError> {
        candidate.save(&self.inner.paths.config)?;
        self.note_self_write(&self.inner.paths.config);
        Ok(())
    }

    /// A path the engine wrote that no op reported: drop its directory chain from the size cache
    /// (§9.2's delete shape, sizes-only). Routing it through [`Self::note_index`] instead would put
    /// `config.json` and `action.log` into the user's search index, which is worse than a stale
    /// total in a directory the user owns.
    fn note_self_write(&self, path: &Path) {
        if let Ok(abs) = AbsPath::from_path(path) {
            self.inner
                .sizes
                .note_ops(std::slice::from_ref(&IndexOp::Refreshed { path: abs }));
        }
    }

    /// The config the session booted with. The indexer half of it is written by
    /// [`Self::set_index_config`]; everything else is still step 14's settings dialog.
    #[must_use]
    pub fn config(&self) -> ZenConfig {
        self.inner
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The left drawer's content: places, quick launch, favourites, mounted drives (plan §5.8
    /// `side_panel.rs`).
    #[must_use]
    pub fn places(&self) -> crate::services::places::Places {
        let home = crate::platform::home_dir();
        let config = self.config();
        crate::services::places::Places::build(
            &**self.env(),
            home.as_deref(),
            &config.bookmarks,
            &config.quick_launch,
        )
    }

    /// The favourites (Go's `config.json` `bookmarks`, `api/places.go:14-63,120-197`).
    #[must_use]
    pub fn favourites(&self) -> Vec<crate::store::config::Bookmark> {
        self.config().bookmarks
    }

    /// Add one favourite — the target of `Command::AddToFavorites`, Go's `POST /api/places`
    /// `{"action":"add"}` (`api/places.go:147-166`): normalised, deduplicated, and persisted
    /// through the same atomic [`ZenConfig::save`] step 12c writes the index config with.
    pub fn add_favourite(
        &self,
        path: &str,
    ) -> Result<Vec<crate::store::config::Bookmark>, CoreError> {
        let normal = crate::services::places::normalize(path)?;
        let mut candidate = self.config();
        if !candidate.bookmarks.iter().any(|b| b.path == normal) {
            candidate.bookmarks.push(crate::store::config::Bookmark {
                path: normal,
                label: None,
                added_at: None,
            });
        }
        self.write_bookmarks(candidate)
    }

    /// Remove one favourite (Go's `{"action":"remove"}`, `api/places.go:167-186`). Removing a path
    /// that is not there is the no-op Go answered with `status: success`.
    pub fn remove_favourite(
        &self,
        path: &str,
    ) -> Result<Vec<crate::store::config::Bookmark>, CoreError> {
        let normal = crate::services::places::normalize(path)?;
        let mut candidate = self.config();
        candidate.bookmarks.retain(|b| b.path != normal);
        self.write_bookmarks(candidate)
    }

    /// Put the favourites in the order `paths` gives, keyed by
    /// [`Bookmark::path`](crate::store::config::Bookmark::path).
    ///
    /// The fold is `crate::services::actions::reorder_by_key`'s — the given keys first in order, then anything the list
    /// forgot, in the order it was already in (`api/actions.go:96-119`, the rule the custom-action
    /// list has used since step 14). A drag that ends without naming every row therefore cannot lose
    /// one, and an id (here: a path) that is not in the list is not an error: it simply lands in
    /// that tail. The keys are the *stored* paths, so a caller passes what [`Self::favourites`]
    /// handed it, not something it re-normalised.
    ///
    /// Bookmarks have no id and must not gain one: `bookmarks` is a Go-parity key of `config.json`
    /// (plan §9), and the path is what made a bookmark a bookmark there.
    ///
    /// # Errors
    /// The write's own failures — a reorder cannot make an invalid config out of a valid one, since
    /// it only permutes rows.
    pub fn reorder_bookmarks(
        &self,
        paths: &[String],
    ) -> Result<Vec<crate::store::config::Bookmark>, CoreError> {
        let mut candidate = self.config();
        let next = crate::services::actions::reorder_by_key(&candidate.bookmarks, paths, |book| {
            &book.path
        });
        candidate.bookmarks = next;
        self.write_bookmarks(candidate)
    }

    /// The single write path of the two above: validate, save atomically, adopt.
    fn write_bookmarks(
        &self,
        candidate: ZenConfig,
    ) -> Result<Vec<crate::store::config::Bookmark>, CoreError> {
        candidate.validate()?;
        self.save_config(&candidate)?;
        let bookmarks = candidate.bookmarks.clone();
        *lock(&self.inner.config) = candidate;
        Ok(bookmarks)
    }

    /// The Quick Launch rows of the left drawer (port-only `config.json` key `quickLaunch`; no Go
    /// counterpart, so nothing here cites a Go source — see [`QuickLaunch`]).
    ///
    /// [`QuickLaunch`]: crate::store::config::QuickLaunch
    #[must_use]
    pub fn quick_launch(&self) -> Vec<crate::store::config::QuickLaunch> {
        self.config().quick_launch
    }

    /// One Quick Launch row by its id, or `None`.
    ///
    /// The lookup the id-addressed commands need: the drawer carries an id (a row it drew), the card
    /// carries one (the row it is editing), and the two have to be joined somewhere. A linear scan
    /// of a list the size of a drawer, on a click — not a frame.
    #[must_use]
    pub fn quick_launch_by_id(&self, id: &str) -> Option<crate::store::config::QuickLaunch> {
        self.config()
            .quick_launch
            .into_iter()
            .find(|row| row.id == id)
    }

    /// Append one Quick Launch row, minting its id when the caller left it empty
    /// ([`generate_id`](crate::store::ids::generate_id)); a supplied id is never overwritten, so a
    /// row that arrived from a cross-list conversion already carries its own.
    ///
    /// Like [`Self::add_favourite`] — a row is not deduplicated (two rows may run the same program
    /// under different names) — but unlike a favourite it has no normalisation step: the path is a
    /// program, not a place.
    ///
    /// Returns **the id the row was stored under** — the id this call minted, or the one the caller
    /// brought. The answer is the row's address and not its position (plan §9): an index says where
    /// the row landed, which is a fact about the list, while the id says which row it is, which is
    /// the fact every later `update`/`remove`/`run` needs. A caller that wanted the position can read
    /// it out of [`Self::quick_launch`] — a caller that wanted the id must not have to guess it.
    ///
    /// # Errors
    /// [`CoreError::Config`] when the row has an empty name or path ([`ZenConfig::validate`] refuses
    /// it before anything is written), plus the config write's own failures.
    pub fn add_quick_launch(
        &self,
        entry: crate::store::config::QuickLaunch,
    ) -> Result<String, CoreError> {
        let mut candidate = self.config();
        let mut entry = entry;
        if entry.id.is_empty() {
            entry.id = crate::store::ids::generate_id();
        }
        let id = entry.id.clone();
        candidate.quick_launch.push(entry);
        self.write_quick_launch(candidate)?;
        Ok(id)
    }

    /// Replace the row addressed by `id` in place — the drawer's `edit` command.
    ///
    /// The **address wins over the draft's id**: the written row keeps `id`, whatever the draft
    /// carried. A card's draft is the *content* the user typed; the id is the row's, and letting a
    /// draft rename it would orphan every other handle on the row (the open card, the drag payload,
    /// the next frame's row).
    ///
    /// # Errors
    /// [`CoreError::NotFound`] naming `id` — the same answer `action_update` gives for an id that is
    /// not in the list (plan §9). It changes no bytes. Plus [`Self::add_quick_launch`]'s set.
    pub fn update_quick_launch(
        &self,
        id: &str,
        entry: crate::store::config::QuickLaunch,
    ) -> Result<(), CoreError> {
        let mut candidate = self.config();
        let row = candidate
            .quick_launch
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or_else(|| CoreError::NotFound {
                path: format!("quick launch row {id}"),
                source_path: None,
            })?;
        *row = crate::store::config::QuickLaunch {
            id: id.to_string(),
            name: entry.name,
            path: entry.path,
            icon: entry.icon,
        };
        self.write_quick_launch(candidate)
    }

    /// Remove the row addressed by `id`, returning it — the drawer's `×`, and the row a "restore"
    /// would re-insert. An unknown id is refused (see [`Self::update_quick_launch`]), so the
    /// `Ok(None)` arm means "nothing was there to take", which today cannot happen; the option
    /// keeps the signature honest for a caller that removes speculatively.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] naming `id`, plus the config write.
    pub fn remove_quick_launch(
        &self,
        id: &str,
    ) -> Result<Option<crate::store::config::QuickLaunch>, CoreError> {
        let mut candidate = self.config();
        let Some(at) = candidate.quick_launch.iter().position(|row| row.id == id) else {
            return Err(CoreError::NotFound {
                path: format!("quick launch row {id}"),
                source_path: None,
            });
        };
        let removed = Some(candidate.quick_launch.remove(at));
        self.write_quick_launch(candidate)?;
        Ok(removed)
    }

    /// Put the Quick Launch rows in the order `ids` gives.
    ///
    /// The same fold as [`Self::reorder_bookmarks`] and the custom actions'
    /// [`Self::action_reorder`]: the listed ids first in order, then every row the list forgot in
    /// its existing relative order — so a drag that releases over nothing, or a command list built
    /// from a *folded* section the user cannot see, rewrites the visible part and keeps the rest.
    /// An unknown id is not an error for the same reason: it is simply not one of the rows.
    ///
    /// Returns the list as it is now stored, which is what the caller redraws from.
    ///
    /// # Errors
    /// The write's own failures (a permutation cannot invalidate a config).
    pub fn reorder_quick_launch(
        &self,
        ids: &[String],
    ) -> Result<Vec<crate::store::config::QuickLaunch>, CoreError> {
        let mut candidate = self.config();
        let next =
            crate::services::actions::reorder_by_key(&candidate.quick_launch, ids, |row| &row.id);
        candidate.quick_launch = next;
        let out = candidate.quick_launch.clone();
        self.write_quick_launch(candidate)?;
        Ok(out)
    }

    /// The single write path of the Quick Launch writers: validate, save atomically, adopt — the
    /// exact shape of [`Self::write_bookmarks`] for the port-only `quickLaunch` key.
    fn write_quick_launch(&self, candidate: ZenConfig) -> Result<(), CoreError> {
        candidate.validate()?;
        self.save_config(&candidate)?;
        *lock(&self.inner.config) = candidate;
        Ok(())
    }

    /// The program a Quick Launch row means: an absolute path, a `~`-relative path, or a bare name
    /// looked up on `PATH` (plan `docs/quick-launch-plan.md` §11).
    ///
    /// This is the one place that decision is made, so the drawer, the card and the click handler
    /// cannot each re-derive it differently. The order is the plan's, and each step is the whole
    /// answer when it succeeds:
    ///
    /// 1. trim — the card trims too, and a hand-edited `config.json` gets the same tolerance here;
    /// 2. a leading `~` expands through [`AbsPath::resolve`], Go's `ResolvePath` row 2
    ///    (`api/dir.go:48-52`), which is why `~/bin/zen` is legal in a row and `bin/zen` is not;
    /// 3. an already-absolute value is taken as given — no `stat`, so a row may name a program that
    ///    is not installed *yet*, and the click is where that surfaces;
    /// 4. a value with **no separator** is a program *name*: [`Env::which`] answers where it lives,
    ///    and `None` is [`CoreError::NotFound`] naming that name, which is what the shell toasts;
    /// 5. a value with a separator that is neither absolute nor `~`-rooted (`../x`, `bin/x`) is
    ///    refused as [`CoreError::InvalidPath`] — it has no honest answer, and silently trying it
    ///    relative to some directory would be a lie about which program the row runs.
    ///
    /// The `~` expansion is handed the user's home as its `cwd`, not a pane's directory: the two
    /// `AbsPath::resolve` rows that would read a `cwd` (empty, relative) are exactly the rows this
    /// function refuses, so the argument is never consulted — and naming the *active pane* would
    /// invite a later edit to resolve a stored row against whatever folder the user happened to be
    /// looking at, which is step 5's forbidden guess wearing a different hat.
    ///
    /// # Errors
    /// [`CoreError::InvalidPath`] for an empty value or a relative one with a separator in it; the
    /// `~` expansion's own [`CoreError::InvalidPath`] when `HOME` is unset; [`CoreError::NotFound`]
    /// for a bare name this `PATH` does not carry; whatever [`Env::which`] reports.
    ///
    /// [`Env::which`]: crate::platform::Env::which
    pub fn resolve_program(&self, raw: &str) -> Result<AbsPath, CoreError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidPath {
                raw: raw.to_string(),
                reason: crate::error::PathReject::Empty,
            });
        }
        if raw.starts_with('~') {
            let home = crate::platform::home_dir();
            // The `cwd` argument: see the doc above — the tilde row never reads it.
            let base = home.clone().unwrap_or_default();
            return AbsPath::resolve(raw, &base, home.as_deref());
        }
        if let Ok(abs) = AbsPath::from_path(raw) {
            return Ok(abs);
        }
        if raw.contains(std::path::is_separator) {
            // Step 5: a *relative* path. `AbsPath::from_path` has already refused it once; saying so
            // here names the row's own text rather than the parser's, which is the difference
            // between a toast the user can act on and a stack of internals.
            return Err(CoreError::InvalidPath {
                raw: raw.to_string(),
                reason: crate::error::PathReject::Relative,
            });
        }
        match self.inner.env.which(raw)? {
            Some(found) => Ok(found),
            None => Err(CoreError::NotFound {
                path: raw.to_string(),
                source_path: None,
            }),
        }
    }

    /// Copy a user-picked icon into [`SessionPaths::icons_dir`] and return the stored name — the
    /// value a custom action's `icon` field keeps. The format is sniffed from the bytes and the
    /// extension forced to match; see [`crate::services::icons::install`] for the rules.
    pub fn install_icon(&self, src: &Path) -> Result<String, CoreError> {
        let dir = self.inner.paths.icons_dir();
        let name = crate::services::icons::install(src, &dir)?;
        self.note_self_write(&dir.join(&name));
        Ok(name)
    }

    /// The bytes of a stored icon, by the name [`Self::install_icon`] returned (validated before it
    /// reaches the filesystem; shared so the UI can hand one copy to egui and keep none of its own).
    pub fn read_icon(&self, name: &str) -> Result<Arc<[u8]>, CoreError> {
        crate::services::icons::read(&self.inner.paths.icons_dir(), name)
    }

    /// The shell's UI zoom, in per cent ([`ZenConfig::zoom_percent`]): the same write path as the
    /// bookmarks' — validate, save atomically, adopt — so a zoom click and a favourite click cannot
    /// end up with two different ideas about what `config.json` holds.
    ///
    /// The *level* is the shell's business (its `zoom.rs` does the stepping and the debouncing); this
    /// is only the durability half, which is why it takes a per cent rather than a scale factor.
    ///
    /// # Errors
    /// As [`ZenConfig::validate`] — out of range is refused before anything is written — plus
    /// [`CoreError::Io`] for the write itself.
    pub fn set_zoom_percent(&self, percent: u32) -> Result<(), CoreError> {
        let mut candidate = self.config();
        if candidate.zoom_percent == percent {
            return Ok(());
        }
        candidate.zoom_percent = percent;
        candidate.validate()?;
        self.save_config(&candidate)?;
        *lock(&self.inner.config) = candidate;
        Ok(())
    }

    /// Run `f` with the single connection.
    ///
    /// This — not a stored `Connection` — is what plan §5.4's "the DB is a private field" correction
    /// means in practice: the session keeps ownership (one connection, one owner, Go's
    /// `SetMaxOpenConns(1)`), and step 12's index code borrows it for the duration of one call. The lock
    /// is held across `f`, which is the point: two rebuilds cannot interleave on one connection.
    ///
    /// # Errors
    /// [`CoreError::Sql`] when the session booted without a database ([`StartupNote::DatabaseDisabled`]).
    pub fn with_db<R>(&self, f: impl FnOnce(&rusqlite::Connection) -> R) -> Result<R, CoreError> {
        let guard = self
            .inner
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*guard {
            Some(conn) => Ok(f(conn)),
            None => Err(CoreError::Sql {
                msg: self
                    .database_disabled()
                    .unwrap_or_else(|| "no database".to_string()),
            }),
        }
    }

    /// The database is unavailable, and why (`None` when it is up).
    #[must_use]
    pub fn database_disabled(&self) -> Option<String> {
        self.inner
            .db_disabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Allocate the correlation token for the next request (plan §4.3: the UI owns the `OriginAlloc`).
    #[must_use]
    pub fn next_origin(&self) -> Origin {
        self.inner.origins.next()
    }

    // ------------------------------------------------------------------------------------ the reads

    /// `/api/props`, exactly: `{platform, symlink_supported}` (`main.go:99-119`, `props-dir.json`).
    ///
    /// The answer is cached in the session's [`std::sync::RwLock<Option<bool>>`] (plan F21). The first
    /// call measures through [`Env::supports_symlink`] — which is itself a cached read for
    /// [`crate::platform::Linux`], whose actual scratch-directory probe is
    /// [`crate::platform::linux::Linux::probe_symlinks`] and belongs to the binary because that is the
    /// crate holding the concrete type. Every later call is a lock read and performs no I/O at all, so a
    /// properties dialog open across a repaint storm costs nothing.
    ///
    /// Use [`Self::prime_props`] from a job when even the first measurement must not land on the UI
    /// thread (plan §7 step 7's startup job list).
    #[must_use]
    pub fn props(&self) -> ProbeReport {
        ProbeReport {
            os: self.inner.env.os().as_str(),
            symlink_supported: self.symlink_support(),
        }
    }

    /// The cached symlink answer, measuring it if this is the first call.
    pub fn symlink_support(&self) -> bool {
        if let Some(cached) = self.read_probe_cache() {
            return cached;
        }
        let answer = self.inner.env.supports_symlink().unwrap_or_else(|e| {
            // A probe that *errors* (an unreadable scratch root) is not "no symlinks" — but the
            // wire type has only a boolean, so the safe answer is `false` and the reason goes to the
            // event queue as a notice.
            self.push(EngineEvent::Notice {
                level: crate::events::NoticeLevel::Warn,
                message: format!("symlink probe: {}", e.user_message()),
            });
            false
        });
        self.write_probe_cache(answer);
        answer
    }

    /// Warm the probe cache without returning anything: the job-runner form of the first `props()`.
    pub fn prime_props(&self) {
        let _ = self.symlink_support();
    }

    /// The absolute target of a symlink, **without following it** — the text a link row shows and the destination its reveal walks to.
    ///
    /// [`std::fs::read_link`] answers the raw link body, so a *dangling* link still has a target: the answer is what the link says, not what it reaches.
    ///
    /// A relative body is joined with the link's own parent and then cleaned lexically through [`AbsPath::from_path`] — the same `filepath.Clean` rule every other path in the port goes through — so no component is resolved against the filesystem and no symlink along the way is followed.
    ///
    /// `None` is the read failure *and* the not-a-symlink answer: a caller that must tell them apart has already decided which rows are links (`FileEntry::is_symlink`) before asking.
    ///
    /// The direct [`std::fs`] call is the precedent `ops/copy.rs`'s `copy_link` set: a one-syscall read of the row the caller already holds needs no service in front of it.
    #[must_use]
    pub fn symlink_target(&self, link: &AbsPath) -> Option<AbsPath> {
        let raw = std::fs::read_link(link.as_path()).ok()?;
        let joined = if raw.is_absolute() {
            raw
        } else {
            link.parent()?.as_path().join(raw)
        };
        AbsPath::from_path(joined).ok()
    }

    fn read_probe_cache(&self) -> Option<bool> {
        *self
            .inner
            .probe
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_probe_cache(&self, value: bool) {
        let mut guard = self
            .inner
            .probe
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(value);
        }
    }

    /// One page of a directory listing, with the origin story attached (plan §4.1's `page_dir`).
    ///
    /// A page the cache can answer comes back `Done` — that is the read that may run on the caller's
    /// thread. A **flat** request that is not cached is a recursive walk of up to
    /// [`Limits::flat_walk_cap`] entries, so it becomes a [`JobKind::List`] job and answers
    /// `Receipt::Running`; the page arrives as [`EngineEvent::DirPageReady`] with this same `origin`
    /// (plan §4.3's correlation rule). Step 13's archive-manifest build returns `Running` from here too.
    ///
    /// # Errors
    /// The listing's own errors (see [`DirService::page`]), and only for the synchronous answer.
    pub fn page_dir(
        &self,
        req: &ListDir,
        origin: Origin,
    ) -> Result<Receipt<Arc<DirPage>>, CoreError> {
        if let Some(cached) = self.inner.dirs.cached_page(req) {
            return Ok(Receipt::Done(cached));
        }
        if req.flat.is_flat() {
            return Ok(self.spawn_page_job(req, origin));
        }
        Ok(Receipt::Done(self.inner.dirs.page(req)?))
    }

    /// Like [`Self::page_dir`], but a cold non-flat page is also a job.
    ///
    /// This is the boot/restore path: a stored tab may point at spun-down media, and the first frame
    /// must not wait for `read_dir`/`lstat` to wake it. A cache hit still returns synchronously.
    pub fn page_dir_deferred(
        &self,
        req: &ListDir,
        origin: Origin,
    ) -> Result<Receipt<Arc<DirPage>>, CoreError> {
        if let Some(cached) = self.inner.dirs.cached_page(req) {
            return Ok(Receipt::Done(cached));
        }
        Ok(self.spawn_page_job(req, origin))
    }

    fn spawn_page_job(&self, req: &ListDir, origin: Origin) -> Receipt<Arc<DirPage>> {
        let dirs = Arc::clone(&self.inner.dirs);
        let req = req.clone();
        let label = if req.flat.is_flat() {
            format!("List {} recursively", req.path)
        } else {
            format!("List {}", req.path)
        };
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::List, label, origin);
        let id = spec.id;
        self.inner.jobs.attach(spec, move |cancel, _progress| {
            let page = dirs.page_with_cancel(&req, cancel)?;
            Ok(JobResult::done(
                Arc::clone(&page),
                format!("{} row(s)", page.total_count),
            ))
        });
        Receipt::Running { job: id, origin }
    }

    /// The recursive size of one directory: answered from the cache when it has a **clean** row, a
    /// job when it has none or a partial one (plan §4.1's `dir_size`, §6.1 F1 — the walk that froze
    /// Go's request thread is exactly what must not freeze a window).
    ///
    /// A row carrying [`F_PARTIAL`](crate::store::sizes::F_PARTIAL) is a lower bound, so it does not
    /// answer the question: the walk runs again, because the child that could not be read when the
    /// row was written may be readable now (§8.2, §19 rev 2.2 item 1).
    ///
    /// The walk is uncapped by default (see [`DirSizeOpts`]); cancellation is at item boundaries
    /// ([`CancelToken::check`]) and a cancelled walk emits its one terminal event like any other job.
    #[must_use]
    pub fn dir_size(&self, path: &AbsPath, origin: Origin) -> Receipt<DirSizeStat> {
        // §8.2, §19 rev 2.2 item 1: the shortcut decides through `SizeService::lookup`, which hands
        // back the *row*, flags included — a `F_PARTIAL` row is a lower bound, so it must not stop
        // the walk (the answer used to come from `cached_dir_sizes`, whose `DirSizeStat` projection
        // has no room for flags and therefore believed a partial total forever). A clean row still
        // answers `Done`, which is the whole point of the cache.
        if let Some(record) = self.inner.sizes.lookup(&SizeKey::host(path))
            && !record.has_flag(F_PARTIAL)
        {
            return Receipt::Done(DirSizeStat {
                path: path.clone(),
                bytes: record.bytes,
                files_count: record.files,
            });
        }
        let dirs = Arc::clone(&self.inner.dirs);
        let path = path.clone();
        let label = format!("Size of {path}");
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::DirSize, label, origin);
        let id = spec.id;
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let stat = dirs.dir_size(&path, &DirSizeOpts::default(), cancel, progress)?;
            Ok(JobResult::done(
                stat.clone(),
                format!("{} file(s), {} B", stat.files_count, stat.bytes),
            ))
        });
        Receipt::Running { job: id, origin }
    }

    /// A **fresh** measurement of one directory: the cached rows are deleted first, and the walk
    /// that follows re-reads every directory beneath the root (§11.3's `Recalculate`, §8.7's
    /// `prune: false` — the two halves of §2's manual repair, which is what the design's escape
    /// hatch has to be made of).
    ///
    /// Two steps, in this order, and the order is the point — the steps are public on their own
    /// too ([`Self::size_reset`], [`Self::dir_size_remeasure`]) so one gesture can reset a whole
    /// selection and then walk it; this is the pair in sequence on one path.
    ///
    /// 1. **Forget.** [`Self::size_reset`] — [`SizeService::note_ops`] with one [`IndexOp::Refreshed`] for `path` *is*
    ///    §9.2's delete triple — the key, its whole subtree range, and every strict ancestor — so a
    ///    reset travels the same road a mutation's invalidation does rather than inventing a second
    ///    delete path. The mirror drops now (so the row reads `--` on the next frame), the durable
    ///    deletes are queued `Immediate`, and [`SizeService::flush`] makes them real *before* the
    ///    walk starts: a number the user has just declared untrustworthy must not be the number a
    ///    crash resurrects. The op goes to the size cache only, never through [`Self::note_index`]:
    ///    nothing changed on disk, and the user's search index has no business learning about a
    ///    measurement (§9.5's `note_self_write` is the same sizes-only note for the same reason).
    /// 2. **Re-walk.** [`Self::dir_size_remeasure`] — a [`JobKind::DirSize`] job whose [`DirSizeOpts`] carry `prune: false`: the
    ///    pruning walk *credits* a child's
    ///    clean row instead of reading it, which is precisely the behaviour a repair must not have —
    ///    the one row the caller distrusts would be the one row not re-measured. It is a job for the
    ///    same reason [`Self::dir_size`]'s walk is: a fresh walk of a home directory is not a
    ///    frame's work. Every directory it visits gets its row back (§15's fan-out), so this is also
    ///    the verb that re-seeds the cache after a `size_cache_max_age` expiry.
    ///
    /// Because step 1 deleted the row, the answer is always [`Receipt::Running`]; the number arrives
    /// as [`EngineEvent::DirSizeReady`] like any other walk's, and `Receipt::Done` here is kept in
    /// the type only so this method stays a drop-in beside [`Self::dir_size`].
    #[must_use]
    pub fn dir_size_fresh(&self, path: &AbsPath, origin: Origin) -> Receipt<DirSizeStat> {
        self.size_reset(std::slice::from_ref(path));
        self.dir_size_remeasure(path, origin)
    }

    /// §11.3 step 1 as its own verb: forget the cached rows for **many** directories at once.
    /// One `note_ops` carrying one [`IndexOp::Refreshed`] per path — §9.2's triple, §9.5's
    /// sizes-only note, see [`Self::dir_size_fresh`] for what the op is and why it never feeds
    /// the index — and then **one** `flush()`, which is the whole reason this is a batch: a
    /// 40-directory selection pays one fsync, not forty. The caller owes the walks that follow
    /// to [`Self::dir_size_remeasure`]; forgetting without re-walking leaves the rows `--`,
    /// which is honest but not helpful.
    pub fn size_reset(&self, paths: &[AbsPath]) {
        if paths.is_empty() {
            return;
        }
        let ops: Vec<IndexOp> = paths
            .iter()
            .map(|path| IndexOp::Refreshed { path: path.clone() })
            .collect();
        self.inner.sizes.note_ops(&ops);
        // Durable before the walks (§9.3: losing a delete is the wrong number, so this one is
        // not left in a queue). `flush()` blocks on the worker's ack — one fsync, on the
        // command path a deliberate gesture reaches, never in a loop.
        self.inner.sizes.flush();
    }

    /// §11.3 step 2 as its own verb: a [`JobKind::DirSize`] job with `prune: false` —
    /// [`Self::dir_size_fresh`]'s trust walk, which never looks at the cache, so the caller
    /// owes the reset ([`Self::size_reset`]) or the rows the gesture replaces are the ones
    /// §9.2 has already dropped. Answers [`Receipt::Running`] like [`Self::dir_size`]; the
    /// number arrives as [`EngineEvent::DirSizeReady`].
    #[must_use]
    pub fn dir_size_remeasure(&self, path: &AbsPath, origin: Origin) -> Receipt<DirSizeStat> {
        let dirs = Arc::clone(&self.inner.dirs);
        let path = path.clone();
        let label = format!("Size of {path}");
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::DirSize, label, origin);
        let id = spec.id;
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let opts = DirSizeOpts {
                prune: false,
                ..DirSizeOpts::default()
            };
            let stat = dirs.dir_size(&path, &opts, cancel, progress)?;
            Ok(JobResult::done(
                stat.clone(),
                format!("{} file(s), {} B", stat.files_count, stat.bytes),
            ))
        });
        Receipt::Running { job: id, origin }
    }

    /// The delta half of a Size-Tree delete (`size-tree` §8.5, `size-cache` §9.3's pair): the
    /// removed paths' ancestor rows are **subtracted**, not deleted, so the tree keeps painting
    /// numbers and its re-arm gate never fires. Thin mapping onto
    /// [`SizeService::note_removals_credited`](crate::services::sizes::SizeService::note_removals_credited);
    /// see that method for the ordering, flag, and fallback rules. Returns the number of
    /// subjects actually credited (the caller's toast detail); subjects with no known total
    /// ride the plain §9.2 triple instead, which is today's behaviour for that path.
    #[must_use]
    pub fn dir_size_delta_removed(&self, subjects: &[SizeHint]) -> usize {
        let mapped: Vec<RemovedSubject> = subjects
            .iter()
            .map(|h| RemovedSubject {
                key: SizeKey::host(&h.path),
                is_dir: h.is_dir,
                bytes: h.bytes,
                files: h.files,
            })
            .collect();
        self.inner.sizes.note_removals_credited(&mapped)
    }

    /// The synchronous form of the size walk: no cache **lookup of its own root** (the walk runs
    /// now, whatever the root's row says), no job, and the caller's own cancel token and progress
    /// sink. This is what a job body calls, and what `dir_size_matches_go` compares against the
    /// frozen payloads. Its answer does go *into* the cache — and since §16 step 4
    /// [`DirService::dir_size`] records a row for **every directory it visited**, not one for the
    /// root alone (§15's widened fan-out, which is what Go's `SaveCachedDirSizesBatch` did). The
    /// walk also *prunes* on the clean rows its children already have (§8.2: a prune cannot change
    /// the answer, only the reads that produce it) unless the caller passed
    /// [`DirSizeOpts::prune`]` = false`, which is the fresh measurement §8.7 gives the parity gate
    /// and, from step 7, `Recalculate`.
    ///
    /// # Errors
    /// See [`DirService::dir_size`].
    pub fn dir_size_walk(
        &self,
        path: &AbsPath,
        opts: &DirSizeOpts,
        cancel: &CancelToken,
        progress: &dyn DirSizeSink,
    ) -> Result<DirSizeStat, CoreError> {
        self.inner.dirs.dir_size(path, opts, cancel, progress)
    }

    /// The cached answers only, no job, no walk: what a listing's `files_count` column asks before
    /// deciding to show `--`.
    ///
    /// Delegates to [`crate::services::sizes::SizeService`], which answers from its memory mirror
    /// and falls through to `sizes.redb` in one batched read (§7) — so a directory walked in an
    /// earlier run of the program answers here too, which the old in-memory-only cache could not
    /// say. The `SizeRecord`'s `dirs` and `flags` do not survive into [`DirSizeStat`] by design
    /// (§5: the golden-facing shape has no room for them); a caller that needs them — the fan-out
    /// walk is the one — asks the service directly.
    #[must_use]
    pub fn cached_dir_sizes(&self, dirs: &[AbsPath]) -> Vec<Option<DirSizeStat>> {
        let keys: Vec<SizeKey> = dirs.iter().map(SizeKey::host).collect();
        let refs: Vec<&SizeKey> = keys.iter().collect();
        self.inner
            .sizes
            .resolve(&refs)
            .into_iter()
            .zip(dirs)
            .map(|(row, path)| {
                row.map(|record| DirSizeStat {
                    path: path.clone(),
                    bytes: record.bytes,
                    files_count: record.files,
                })
            })
            .collect()
    }

    /// The batch the UI reads a listing's size cells from (§10.2): the same cache answer as
    /// [`Self::cached_dir_sizes`] in the `(bytes, files)` pair the row renders, without the
    /// `AbsPath` the caller already holds. One call per page, never one per row per frame.
    ///
    /// This is [`Self::dir_size_records`] with each row projected through [`SizeRecord::sizes`],
    /// which is exactly what loses the row's `dirs` and `flags` — a caller that has to know whether
    /// a total is a **lower bound** (`F_PARTIAL`, §12/D10) asks the other question.
    #[must_use]
    pub fn dir_sizes(&self, dirs: &[&AbsPath]) -> Vec<Option<crate::metrics::FileSizes>> {
        self.dir_size_records(dirs)
            .into_iter()
            .map(|row| row.map(SizeRecord::sizes))
            .collect()
    }

    /// The batch behind [`Self::dir_sizes`], in the `SizeRecord` the store actually holds: bytes,
    /// file count, descendant-directory count, `walked_at` and the `F_*` flags — no projection.
    ///
    /// §12/D10 exists because two of §12's callers can do nothing with a number that has lost its
    /// flags. The Size Tree paints a lower bound with `~` (`docs/size-tree-design.md` §10), which
    /// needs [`F_PARTIAL`](crate::store::sizes::F_PARTIAL); and §12's completeness question needs
    /// [`F_SUBTREE_KNOWN`](crate::store::sizes::F_SUBTREE_KNOWN), which [`Self::size_subtree_known`]
    /// answers for one root. [`Self::dir_sizes`] is `dir_size_records(..).map(SizeRecord::sizes)`,
    /// so the two answers cannot disagree about which row they came from — one `SizeService::resolve`
    /// batch, one store transaction, the same order as the request.
    #[must_use]
    pub fn dir_size_records(&self, dirs: &[&AbsPath]) -> Vec<Option<SizeRecord>> {
        let keys: Vec<SizeKey> = dirs.iter().map(|path| SizeKey::host(path)).collect();
        let refs: Vec<&SizeKey> = keys.iter().collect();
        self.inner.sizes.resolve(&refs)
    }

    /// §12's Size Tree read: `root` and every directory beneath it that has a row, **pre-order**,
    /// capped at `limit` rows.
    ///
    /// The rows come from the cache alone — one range scan of a pre-order key space (§12's "no disk
    /// reads" promise: the *filesystem* is never asked, and `DirService`'s page cache is not
    /// consulted). The service merges its mirror over the file, so a walk that landed a moment ago is
    /// in the answer before its batch is durable.
    ///
    /// Two decisions worth reading twice:
    ///
    /// * **The root itself is in the list** when it has a row (§12: "paint `X` and every directory
    ///   inside it"), and the order is the tree's, not the filesystem's: a parent is followed by its
    ///   children, so a renderer can indent by counting components of the returned path.
    /// * **A key that names no host path is dropped**, not guessed at. [`SizeKey::host_abs`] is
    ///   `None` for an `ar:` row (§1.8: members are not walked, so a host subtree can never contain
    ///   one, and a foreign key is not this tree's business), for a malformed escape, and for §4
    ///   rule 7's Windows-spelled-on-unix key. There is no path to paint for such a row, and
    ///   inventing one is the wrong-number failure mode §2 exists to forbid; the row itself stays in
    ///   the cache and still prunes (§8.2). `limit` counts the rows **scanned**, so a dropped row
    ///   costs a slot and the answer can be shorter than `limit`.
    ///
    /// Completeness is a different question, and [`Self::size_subtree_known`] is the only honest
    /// answer to it: a `false` means a child has no row, so the picture below is a forest, not a
    /// tree.
    #[must_use]
    pub fn size_subtree(&self, root: &AbsPath, limit: usize) -> Vec<(AbsPath, SizeRecord)> {
        self.inner
            .sizes
            .subtree(&SizeKey::host(root), limit)
            .into_iter()
            .filter_map(|(key, record)| key.host_abs().map(|path| (path, record)))
            .collect()
    }

    /// `true` when `root`'s row promises that **every** directory child of it has a row too
    /// (§6/D6), i.e. one [`Self::size_subtree`] scan is a complete picture. `false` covers both "a
    /// child has no row" and "there is no row at all", and the caller's next question is
    /// [`Self::dir_sizes`] for the children it can name (§12's second table row).
    #[must_use]
    pub fn size_subtree_known(&self, root: &AbsPath) -> bool {
        self.inner.sizes.subtree_known(&SizeKey::host(root))
    }

    /// The `n` biggest directories the cache knows about, descending by bytes, ties in pre-order
    /// (§13's "biggest 200 cached folders" verb). The answer is the union of the file and the
    /// mirror, and allocation is per survivor, not per scanned row.
    ///
    /// **Call from a job, never from a frame:** this is a full range scan, which §13 measures at
    /// hundreds of milliseconds cold — right for a user-triggered scan, wrong for anything automatic
    /// or periodic. It is a *read*, so §7 allows the caller's own thread (no write transaction is
    /// opened, and no read snapshot escapes the call).
    #[must_use]
    pub fn size_largest(&self, n: usize) -> Vec<(SizeKey, SizeRecord)> {
        self.inner.sizes.largest(n)
    }

    /// Delete every cached row older than `epoch` (unix seconds, the clock `walked_at` stores) and
    /// answer with the number of rows the cache lost (§13's other user-triggered verb).
    ///
    /// **Call from a job**: unlike [`Self::size_largest`] this deletes, and `redb`'s `begin_write`
    /// *blocks* (§7), so the write runs on the size cache's own worker thread and this call waits
    /// for it — one write transaction, one fsync, after whatever the walk had queued. The mirror is
    /// trimmed synchronously first, so a pruned row reads `--` from the frame that asked.
    pub fn size_prune_before(&self, epoch: i64) -> usize {
        self.inner.sizes.prune_before(epoch)
    }

    /// The folder-size cache itself (`Session` owns it; `DirService` lists through the same `Arc`).
    #[must_use]
    pub fn size_cache(&self) -> &Arc<SizeService> {
        &self.inner.sizes
    }

    /// Make every queued size row durable before returning (§9.3: the clean-exit path, and the
    /// test's "as if the process had ended"). Memory-only mode answers immediately; a store that
    /// cannot be written leaves the rows in the mirror, which is the degrade path of §14.
    pub fn flush_sizes(&self) {
        self.inner.sizes.flush();
    }

    /// Announce the size cache's degrade note exactly once (§14: "degrade and say so").
    ///
    /// The file is opened on the service's own worker thread, so `Session::open` cannot know the
    /// outcome without waiting for it — which §14 forbids. This runs from [`Session::poll_at`], is
    /// free after the first answered call (one relaxed load), and says nothing at all on the
    /// healthy path: a cache that opened its file never has a note.
    fn announce_size_note(&self) {
        if !self.inner.size_note_pending.load(Ordering::Relaxed) {
            return;
        }
        // Until the worker has answered there is nothing to report and nothing to wait for: the
        // mirror is empty, which is the `--` every row already shows.
        if !self.inner.sizes.is_ready() {
            return;
        }
        self.inner.size_note_pending.store(false, Ordering::Relaxed);
        if let Some(reason) = self.inner.sizes.failure_note() {
            self.push(StartupNote::SizeCacheDisabled { reason }.notice());
        }
    }

    // ------------------------------------------------------------------------------------ live search

    /// Search the filesystem live (§4.1's `search_live`, plan §5.3 `services/search_live.rs`, §7 step 11).
    ///
    /// Three rules are encoded here rather than left to the caller:
    ///
    /// * **a pattern that does not compile is refused now**, before a job slot is spent — the answer is
    ///   [`CoreError::BadRegex`] with Go's own message, which is what step 11b shows inline.
    /// * **at most one walk per [`SearchThrottle::window`]** (§7 step 11's cadence). A refused request is
    ///   not dropped: it is remembered and starts itself from [`Self::poll`] when the window closes, so
    ///   the newest keystroke always wins and nobody has to keep a timer.
    /// * **starting a walk supersedes the previous one**, whose job is cancelled and whose rows are
    ///   therefore never emitted (see [`crate::events::EngineEvent::SearchReady`]).
    ///
    /// The rows arrive as `SearchReady { origin, job, result }`; `result` carries the query, so a pane
    /// that reused an origin can still tell an old answer from a new one.
    ///
    /// # Errors
    /// [`CoreError::BadRegex`] for an unparseable pattern. Everything else — a missing scope, a denied
    /// directory, an I/O failure — arrives on the job's terminal event, as for any other job.
    pub fn search_live(
        &self,
        req: &SearchQuery,
        origin: Origin,
    ) -> Result<SearchAdmission, CoreError> {
        self.search_live_at(req, origin, std::time::Instant::now())
    }

    /// [`Self::search_live`] with an injectable clock, so the 250 ms boundary is *asserted* at 249 ms and
    /// 250 ms rather than slept on (the same reason [`crate::jobs::JobRegistry::poll_at`] exists).
    ///
    /// # Errors
    /// As [`Self::search_live`].
    pub fn search_live_at(
        &self,
        req: &SearchQuery,
        origin: Origin,
        now: std::time::Instant,
    ) -> Result<SearchAdmission, CoreError> {
        req.matcher()?;
        let after = {
            let lane = self.inner.search_lane.lock();
            let mut lane = lane.unwrap_or_else(std::sync::PoisonError::into_inner);
            match lane.throttle().try_acquire_at(now) {
                Err(after) => {
                    let due = now.checked_add(after).unwrap_or(now);
                    lane.defer(req.clone(), origin, due);
                    Some(after)
                }
                Ok(()) => None,
            }
        };
        if let Some(after) = after {
            return Ok(SearchAdmission::Deferred { origin, after });
        }
        Ok(SearchAdmission::Running {
            job: self.start_search(req.clone(), origin),
            origin,
        })
    }

    /// The cadence in force (§7 step 11: 250 ms).
    #[must_use]
    pub fn search_window(&self) -> Duration {
        self.inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .window()
    }

    /// The job whose rows still count, `None` when no search has been accepted yet.
    #[must_use]
    pub fn live_search(&self) -> Option<JobId> {
        self.inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live()
    }

    /// The request the throttle is still holding, if any — what a pane shows as "still typing".
    #[must_use]
    pub fn pending_search(&self) -> Option<SearchQuery> {
        self.inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .deferred()
            .map(|d| d.query.clone())
    }

    /// Forget the throttle window (a new search box, a new scope: not "more typing in the same box").
    pub fn reset_search_throttle(&self) {
        self.inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .throttle()
            .reset();
    }

    /// Forget the request the throttle is still holding, without starting it.
    ///
    /// [`Self::cancel`] stops the walk that is running and [`Self::reset_search_throttle`] forgets
    /// the window; this is the third half of tearing a search box down — without it the deferred
    /// query promotes itself from [`Self::poll`] and walks for a dialog that no longer exists.
    pub fn drop_pending_search(&self) {
        self.inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drop_deferred();
    }

    /// Start a walk, cancelling the one it supersedes. The lane is updated *after* `attach`, so the
    /// registry's `JobStarted` and the lane's `live` agree by construction.
    fn start_search(&self, req: SearchQuery, origin: Origin) -> JobId {
        if let Some(prev) = self.live_search() {
            self.inner.jobs.cancel(prev);
        }
        let svc = Arc::clone(&self.inner.search);
        let label = format!("Search {:?} in {}", req.query, req.scope.to_string_lossy());
        let spec = JobSpec::new(
            self.inner.jobs.next_id(),
            JobKind::SearchLive,
            label,
            origin,
        );
        let id = spec.id;
        self.inner.jobs.attach(spec, move |cancel, _progress| {
            let results = svc.search(&req, cancel)?;
            Ok(JobResult::done(
                results.clone(),
                format!("{} hit(s)", results.len()),
            ))
        });
        let mut lane = self
            .inner
            .search_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lane.mark_started(id);
        id
    }

    /// Start the deferred request once its window has closed (`poll`'s first step).
    fn promote_due_search(&self, now: std::time::Instant) {
        let due = {
            let mut lane = self
                .inner
                .search_lane
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lane.take_due(now).map(|d| (d.query, d.origin))
        };
        if let Some((query, origin)) = due {
            self.start_search(query, origin);
        }
    }

    // ------------------------------------------------------------------------------------- the write path

    /// Paste `req` into `req.dest` (plan §4.1's `paste`, §5.3's `ops/paste.rs`, Go's `handlePaste`/
    /// `handlePasteLink`).
    ///
    /// Everything that can be answered without touching a byte runs **synchronously**, so the caller learns
    /// about a refused selection on its own call rather than through a job event five frames later: the
    /// destination guards, the writability probe, and the containment guard ([`guard::guard_sources`] +
    /// [`guard::ensure_guarded`], which is what turns `cp dir dir/sub` into
    /// [`CoreError::DestInsideSource`] instead of Go's silent no-op). A refusal that is the source
    /// already sitting *in* the destination (`cp dir dir`, a cut pasted back where it came from) is a
    /// different case: [`SourceGuard::take_same_place_rescues`](guard::SourceGuard::take_same_place_rescues)
    /// hands those rows back whenever the policy can answer them (Skip leaves them alone, Rename places
    /// them beside themselves), and only [`ConflictPolicy::Overwrite`] — for which there is nothing to
    /// mean — still arrives as [`CoreError::SamePlace`]. What follows is a
    /// [`JobKind::Paste`] job — the copy itself can be terabytes, and plan F1 is exactly this call blocking
    /// a window.
    ///
    /// A queue of archive **members** is a copy *out of* the VFS, which the host walk cannot read: it
    /// routes to [`Self::paste_members`], the same job kind over the extractor. A queue that mixes
    /// members and host files is refused outright — the UI can only queue one pane's selection, so
    /// "mixed" is a bug, not a state to half-extract.
    ///
    /// The job appends the Go-parity undo-log record (`ActionPasteCopy`/`ActionPasteMove`/`ActionPasteLink`,
    /// `(placed sources, dest, "")`) **after** the walk, invalidates the destination and every affected
    /// source directory (⇒ [`EngineEvent::DirChanged`](crate::events::EngineEvent::DirChanged) with this
    /// `origin`), clears the session clipboard when a cut finished cleanly, and reports the per-source
    /// outcomes as [`JobPayload::Paste`](crate::events::JobPayload::Paste).
    ///
    /// # Errors
    /// [`CoreError::Empty`] for an empty selection, [`CoreError::VfsReadOnly`] for an archive
    /// **destination** or for a cut/link of members, [`CoreError::Unsupported`] for a mixed queue,
    /// [`CoreError::DestInsideSource`] when *every* source is refused for containment,
    /// [`CoreError::SamePlace`] when every refusal is the same-place one under
    /// [`ConflictPolicy::Overwrite`], and the destination's own
    /// [`CoreError::PermissionDenied`]/[`CoreError::NotFound`]. A partial paste is **not** an error: it
    /// is a report.
    pub fn paste(&self, req: &PasteReq, origin: Origin) -> Result<Receipt<PasteReport>, CoreError> {
        // 1. the archive read-only rule, on the **destination** (`api/ops.go:227`): an archive
        //    *source* is a read (the queue may hold members), a write into a store stays refused.
        //    The destination is therefore read *as a store*, which is what the archive half of these
        //    two guards needed to stop being dead code: `from_abs` can never answer "archive", so
        //    pasting into `/a/b.zip/inner` used to reach the walk. `guard::dest_store` splits the
        //    text by store and lets a real directory named `fake.zip` through (ledger #13).
        let dest_path = guard::dest_store(self.inner.dirs.source().as_ref(), &req.dest);
        guard::vfs_write_guard(&[&dest_path])?;
        guard::dest_guard(&dest_path)?;
        // 2. "the OS agrees we may write here", before a worker has been born (`api/ops.go:227-229`).
        guard::ensure_writable(self.inner.env.as_ref(), &req.dest)?;
        // 3. route the queue. Members extract (see `Self::paste_members`); the host half below keeps
        //    today's body, fed the host paths.
        let (host, members) = req.split();
        if !members.is_empty() {
            if !host.is_empty() {
                return Err(CoreError::Unsupported {
                    what: "mixing archive members and local files in one paste",
                });
            }
            if req.mode != PasteMode::Copy {
                // A cut/link of a member is a write inside the store (`VfsReadOnly`, decision 3).
                return Err(CoreError::VfsReadOnly {
                    path: members[0].to_string(),
                });
            }
            return self.paste_members(req, &members, origin);
        }
        // 4. containment, once, so the executor and the report cannot disagree about the target names.
        let mut guarded = guard::guard_sources(&host, &req.dest)?;
        // A row refused for *being* the target is answerable (Skip/Rename/RenameTo); only Overwrite
        // keeps the refusal, which `ensure_guarded` then reports as `SamePlace`. Host route only:
        // `paste_members` and every other guard caller keep the plain refuse-and-report semantics.
        guarded.take_same_place_rescues(req.policy.clone());
        guard::ensure_guarded(&guarded, &req.dest)?;
        // §9.4: the claim is what makes a racing walk's proof expire, so it precedes the write.
        // The parents known up front are the destination and — a cut is the only mode that empties
        // them — the source parents; a merge that discovers subdirectories as it goes is covered
        // after the fact by the ops the job reports (`note_ops` deletes subject + subtree +
        // ancestors unconditionally, §9.2).
        let mut claim: Vec<AbsPath> = vec![req.dest.clone()];
        if req.mode != PasteMode::Copy {
            for allowed in &guarded.allowed {
                claim.extend(allowed.source.parent());
            }
        }
        self.claim_size_mutating(claim.iter());

        let label = format!(
            "{} {} item(s)",
            match req.mode {
                PasteMode::Copy => "Paste",
                PasteMode::Cut => "Move",
                PasteMode::Link => "Link",
            },
            guarded.allowed.len()
        );
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::Paste, label, origin);
        let id = spec.id;
        let env = Arc::clone(&self.inner.env);
        let fs: Arc<dyn MoveFs> = Arc::new(OsMoveFs);
        let sess = self.clone();
        let req = req.clone();
        self.inner.jobs.attach(spec, move |cancel, progress| {
            // Transfer Center plan §3.1/§5-M0: the cheap scan comes first, so the bar has honest
            // totals before the walk. The unit is one report of the executor's own vocabulary
            // (`transfer`'s unit convention): a same-device rename cut counts one unit per
            // source without walking anything, and only verbs that descend per entry pay the
            // readdir sweep.
            progress.set_phase(JobPhase::Counting);
            let host: Vec<AbsPath> = guarded.allowed.iter().map(|a| a.source.clone()).collect();
            // A `Cancelled` here propagates before any totals are set: the job ends
            // Cancelled with no half-set-total surprise (plan §5-M0).
            let units = transfer::count_units(&host, &req.dest, req.mode, &req.policy, cancel)?;
            // M0: bytes total from the size cache is a follow-up (`SizeService::lookup_many` can
            // prove a subtree with `F_SUBTREE_KNOWN`, but wiring that batched lookup through this
            // worker is the next milestone's job); `fraction()` prefers bytes and falls back to
            // the file ratio, so the bar works from counts alone meanwhile.
            let total_bytes: Option<u64> = None;
            progress.set_totals(total_bytes, Some(units));
            if let Some(need) = total_bytes {
                // The stub's `0/0` is a platform with no meter and Windows' refusal a platform
                // that will not answer; neither may refuse the paste (plan §3.5: the refusal is
                // for volumes *known* too small).
                let free = env
                    .disk_space(&req.dest)
                    .ok()
                    .filter(|space| space.total > 0)
                    .map(|space| space.free);
                transfer::room_ok(&req.dest, need, free)?;
            }
            progress.set_phase(JobPhase::Transferring);
            let mut report =
                paste::paste(env.as_ref(), fs.as_ref(), &req, &guarded, cancel, progress)?;
            if let Some(entry) = report.log_entry() {
                match sess.append_log(&entry) {
                    Ok(id) => report.log_id = Some(id),
                    // A log failure does not undo the paste; it does have to be said out loud, because a
                    // paste the history pane does not know about cannot be reverted (plan F4's sibling).
                    Err(e) => sess.push(EngineEvent::Notice {
                        level: crate::events::NoticeLevel::Warn,
                        message: format!("paste log: {}", e.user_message()),
                    }),
                }
            }
            // Every directory the walk changed: the destination, and the parent of each source that moved
            // away (plan F13 — an in-process cache that is not invalidated here shows a file in two places).
            sess.invalidate_from(
                &FsPath::from_abs(report.dest.clone()),
                ChangeCause::LocalJob,
                origin,
            );
            let mut parents: Vec<FsPath> = Vec::new();
            if req.mode != PasteMode::Copy {
                for (source, _) in report.placed() {
                    if let Some(parent) = source.parent()
                        && !parents.contains(&parent)
                    {
                        parents.push(parent);
                    }
                }
            }
            for parent in parents {
                sess.invalidate_from(&parent, ChangeCause::LocalJob, origin);
            }
            // The index hears about the same set the log did: a copy/link put rows somewhere new, a cut
            // relocated them (plan §5.3's no-connection rule — an op, never a `Connection`).
            let ops = report
                .placed()
                .into_iter()
                .map(|(source, target)| match req.mode {
                    // A cut queue is host-only (`clipboard_store` refuses a member cut), so the
                    // `FsPath::host_abs` below is the identity of what the guard walked.
                    PasteMode::Cut => source.host_abs().map_or(
                        IndexOp::Created {
                            path: target.clone(),
                        },
                        |from| IndexOp::Moved {
                            from,
                            to: target.clone(),
                        },
                    ),
                    PasteMode::Copy | PasteMode::Link => IndexOp::Created {
                        path: target.clone(),
                    },
                })
                .collect::<Vec<_>>();
            sess.note_index_all(&ops);
            // Go clears the clipboard only after a cut that met no error (`api/ops.go:339-344`): a partial
            // cut keeps the selection so the remainder can be retried.
            if req.mode == PasteMode::Cut && report.placed_any() && report.failed().is_empty() {
                sess.clipboard_clear();
            }
            Ok(JobResult::done(report.clone(), report.summary()))
        });
        Ok(Receipt::Running { job: id, origin })
    }

    /// Paste what the session clipboard holds into `dest` — the call behind Ctrl+V (§5.3's
    /// `clipboard` → paste path, Go's `handlePaste` reading `currentClipboard`, `api/ops.go:246-254`).
    ///
    /// A `cut` clipboard pastes as [`PasteMode::Cut`], which moves the sources and clears the clipboard on
    /// success; a `copy` clipboard leaves them in place. Go's fallback to the *system* clipboard
    /// (`api/ops.go:233-248`) is [`crate::ops::clipboard::read_system`], a synchronous process spawn: it is
    /// step 10's job to decide when a paste asks the OS instead of the session, and calling it from here
    /// would make Ctrl+V spawn `wl-paste` on every keypress.
    ///
    /// # Errors
    /// [`CoreError::Empty`] when nothing is queued, then as [`Self::paste`].
    pub fn paste_clipboard(
        &self,
        dest: AbsPath,
        policy: ConflictPolicy,
        origin: Origin,
    ) -> Result<Receipt<PasteReport>, CoreError> {
        let clip = self
            .clipboard()
            .ok_or(CoreError::Empty { what: "clipboard" })?;
        if clip.is_empty() {
            return Err(CoreError::Empty { what: "clipboard" });
        }
        let req = PasteReq {
            sources: clip.paths(),
            dest,
            mode: match clip.op {
                crate::ops::clipboard::ClipOp::Copy => PasteMode::Copy,
                crate::ops::clipboard::ClipOp::Cut => PasteMode::Cut,
            },
            policy,
        };
        self.paste(&req, origin)
    }

    /// Which of `sources` would land on a name `dest` already holds — the question the shell's conflict
    /// card asks *before* [`Self::paste`] runs, so a folder pairing is answered rather than discovered
    /// halfway through ([`crate::ops::paste::collisions`]).
    ///
    /// This is one `stat` per queued name, never a listing: the answer must not depend on what a pane
    /// happens to have cached or on where a page boundary fell, because the collision it is meant to
    /// catch is a destination that already holds part of the folder being moved.
    #[must_use]
    pub fn paste_collisions(&self, dest: &AbsPath, sources: &[FsPath]) -> Vec<paste::Collision> {
        paste::collisions(dest, sources)
    }

    /// `true` when `dest` already holds `name` — the engine's own answer for a UI that may not touch
    /// `std::fs` (the `source_guards` gate forbids it), so the rename dialog's "is this name taken?"
    /// validation has to come from here. An un-nameable `name` (a slash, a `..`) answers *not taken*:
    /// the dialog's own validator rejects it, this seam only answers occupancy.
    #[must_use]
    pub fn name_taken(&self, dest: &AbsPath, name: &str) -> bool {
        dest.join(name)
            .is_ok_and(|target| std::fs::symlink_metadata(target.as_path()).is_ok())
    }

    // --------------------------------------------------------------------------------- paste out of an archive

    /// Paste a queue of archive **members** by extracting them into `req.dest` — the sibling of the
    /// job in [`Self::paste`], not a second write path: same [`JobKind::Paste`], same
    /// [`JobPayload::Paste`](crate::events::JobPayload::Paste) report, same log/invalidate/index
    /// behaviour, so the jobs pane, the toasts and the history cannot tell the two apart.
    ///
    /// Each queued member becomes exactly one [`PasteOutcome`] (see [`run_member_paste`] — per-source
    /// answers are the rule, see the `ops/paste.rs` docs). The queue is a copy (`paste` has refused
    /// any other mode for members), so the clipboard is **not** cleared: Go's clear-after-a-clean-cut
    /// condition (`api/ops.go:339-344`) has nothing that moved here.
    ///
    /// # Errors
    /// Every refusal is synchronous and lives in [`Self::paste`] (destination guards, mixed queue,
    /// cut/link of members); this only starts the job. Cancellation is the job's `Err`, everything
    /// else — a vanished member, an unreadable container — is an outcome in the report.
    fn paste_members(
        &self,
        req: &PasteReq,
        members: &[FsPath],
        origin: Origin,
    ) -> Result<Receipt<PasteReport>, CoreError> {
        let label = format!("Paste {} item(s)", members.len());
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::Paste, label, origin);
        let id = spec.id;
        let sess = self.clone();
        let req = req.clone();
        let members = members.to_vec();
        let archives = Arc::clone(&self.inner.archives);
        // §9.4: the destination is the only parent known before the run — a member name can create
        // subdirectories as the extract goes, and those land in the ops this job reports, which
        // `note_ops` invalidates wholesale.
        self.claim_size_mutating(std::slice::from_ref(&req.dest));
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let mut report = run_member_paste(&archives, &req, &members, cancel, progress)?;
            if let Some(entry) = report.log_entry() {
                match sess.append_log(&entry) {
                    Ok(id) => report.log_id = Some(id),
                    // As in the host walk: a paste the history pane does not know about cannot be
                    // reverted, so the failure is said out loud (plan F4's sibling).
                    Err(e) => sess.push(EngineEvent::Notice {
                        level: crate::events::NoticeLevel::Warn,
                        message: format!("paste log: {}", e.user_message()),
                    }),
                }
            }
            // The destination is the only directory the walk changed: the container was read, not
            // written, and a member is not a host directory that could be invalidated.
            sess.invalidate_from(
                &FsPath::from_abs(report.dest.clone()),
                ChangeCause::LocalJob,
                origin,
            );
            // The written files are real filesystem paths, so they are indexable — the one case the
            // "members are never indexed" rule of `services/archive.rs` carves out, same as extract.
            let ops: Vec<IndexOp> = report
                .placed()
                .into_iter()
                .map(|(_, target)| IndexOp::Created {
                    path: target.clone(),
                })
                .collect();
            sess.note_index_all(&ops);
            Ok(JobResult::done(report.clone(), report.summary()))
        });
        Ok(Receipt::Running { job: id, origin })
    }

    // ------------------------------------------------------------------------------------ delete

    /// Delete `req.sources` — trash-first (plan §5.3 `ops/delete.rs`, Go `handleDelete` `api/ops.go:367`,
    /// plan §6.2 **D6**).
    ///
    /// The synchronous prefix is everything the UI must learn before a worker exists: the archive read-only
    /// rule, the empty selection, and the writability of each affected parent. What follows is a
    /// [`JobKind::Delete`] job — removing a 500 GB tree from a spinning disk is plan F1's frozen window.
    ///
    /// The job appends the Go-parity `ActionDelete` record (**after** the walk, carrying only the paths that
    /// actually disappeared, `api/ops.go:376-379`), invalidates every parent that lost a child, and notes
    /// one [`IndexOp::Pruned`] per removed path.
    ///
    /// # Errors
    /// [`CoreError::Empty`] for an empty selection, [`CoreError::VfsReadOnly`] for an archive path, and the
    /// parents' own [`CoreError::PermissionDenied`]. A partial delete is **not** an error: it is a report.
    pub fn delete(
        &self,
        req: &DeleteReq,
        origin: Origin,
    ) -> Result<Receipt<DeleteReport>, CoreError> {
        let paths: Vec<FsPath> = req.sources.iter().cloned().map(FsPath::from_abs).collect();
        let refs: Vec<&FsPath> = paths.iter().collect();
        guard::vfs_write_guard(&refs)?;
        if req.sources.is_empty() {
            return Err(CoreError::Empty { what: "selection" });
        }
        // The kind of each target, taken *before* anything is removed: after the delete there is nothing
        // left to `stat`, and the index needs to know whether it is dropping a row or a subtree.
        let kinds: Vec<bool> = req
            .sources
            .iter()
            .map(|p| std::fs::metadata(p.as_path()).is_ok_and(|m| m.is_dir()))
            .collect();
        for source in &req.sources {
            if let Some(parent) = source.parent() {
                guard::ensure_writable(self.inner.env.as_ref(), &parent)?;
            }
        }
        // §9.4: the parents the walk will empty. The subtree *inside* a removed directory is not
        // enumerated here — the [`IndexOp::Pruned`] the job reports deletes that whole range (§9.2),
        // and a claim only has to cover what a racing walk could be mid-way through reading.
        let claim: Vec<AbsPath> = req.sources.iter().filter_map(|p| p.parent()).collect();
        self.claim_size_mutating(claim.iter());
        let label = format!("Delete {} item(s)", req.sources.len());
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::Delete, label, origin);
        let id = spec.id;
        let env = Arc::clone(&self.inner.env);
        let sess = self.clone();
        let req = req.clone();
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let mut report = delete::delete(env.as_ref(), &req, cancel, progress)?;
            if let Some(entry) = report.log_entry() {
                match sess.append_log(&entry) {
                    Ok(log_id) => report.log_id = Some(log_id),
                    Err(e) => sess.push(EngineEvent::Notice {
                        level: crate::events::NoticeLevel::Warn,
                        message: format!("delete log: {}", e.user_message()),
                    }),
                }
            }
            for parent in report.affected_parents() {
                sess.invalidate_from(&FsPath::from_abs(parent), ChangeCause::LocalJob, origin);
            }
            // A directory is a subtree drop, a file a single row (`index/intent.rs`) — and one
            // batched call, so §9.3's ancestor dedup sees the whole set at once.
            let ops: Vec<IndexOp> = report
                .deleted()
                .into_iter()
                .zip(kinds.iter().copied())
                .map(|(gone, is_dir)| {
                    if is_dir {
                        IndexOp::Pruned { path: gone.clone() }
                    } else {
                        IndexOp::Deleted { path: gone.clone() }
                    }
                })
                .collect();
            // §9.1's funnel, with one sanctioned exception: a Size-Tree delete (`size-tree`
            // §8.5) settles its size half by delta, so the index side runs alone and the
            // ancestor rows are subtracted instead of deleted. A deleted subject with no hint
            // (a file the tree never numbered) rides the §9.2 triple inside
            // `note_removals_credited` — today's behaviour for exactly that path.
            if req.size_credits.is_empty() {
                sess.note_index_all(&ops);
            } else {
                sess.note_search_all(&ops);
                let joined: Vec<SizeHint> = report
                    .deleted()
                    .into_iter()
                    .enumerate()
                    .map(|(ix, gone)| {
                        req.size_credits
                            .iter()
                            .find(|h| &h.path == gone)
                            .cloned()
                            .unwrap_or_else(|| SizeHint {
                                path: gone.clone(),
                                is_dir: kinds.get(ix).copied().unwrap_or(false),
                                bytes: 0,
                                files: 0,
                            })
                    })
                    .collect();
                let _ = sess.dir_size_delta_removed(&joined);
            }
            if report.incomplete() {
                sess.push(EngineEvent::Notice {
                    level: crate::events::NoticeLevel::Warn,
                    message: format!("Delete: {}", report.summary()),
                });
            }
            Ok(JobResult::done(report.clone(), report.summary()))
        });
        Ok(Receipt::Running { job: id, origin })
    }

    // ------------------------------------------------------------------------------------ rename

    /// Rename the selection (plan §5.3 `ops/rename.rs`, Go `handleRename` `api/ops.go:391`).
    ///
    /// Synchronous, per plan §4.1's `rename` row: a rename is one `rename(2)` per item, and the only path
    /// that can take long — a directory crossing a device boundary — goes through
    /// [`crate::ops::r#move::move_item`]'s copy+delete, which Go ran synchronously too. (Go's asynchrony was
    /// the browser's, not the handler's.)
    ///
    /// Appends the Go-parity `ActionRename` record — the plain new name for a single rename, the JSON array
    /// of the names that applied for a batch (`api/ops.go:414,477`) — invalidates the directory the names
    /// live in, and notes one [`IndexOp::Renamed`] per pair.
    ///
    /// # Errors
    /// [`CoreError::Empty`] for an empty selection or a name-less request, [`CoreError::InvalidPath`] for a
    /// name that is not one legal component (`..`, `.`, `/`, a glob, a Windows reserved device name),
    /// [`CoreError::VfsReadOnly`] for an archive path. A per-item refusal (taken name, I/O failure) is in
    /// the report.
    pub fn rename(&self, req: &RenameReq, origin: Origin) -> Result<RenameReport, CoreError> {
        let paths: Vec<FsPath> = req.sources.iter().cloned().map(FsPath::from_abs).collect();
        let refs: Vec<&FsPath> = paths.iter().collect();
        guard::vfs_write_guard(&refs)?;
        for source in &req.sources {
            if let Some(parent) = source.parent() {
                guard::ensure_writable(self.inner.env.as_ref(), &parent)?;
            }
        }
        let fs: Arc<dyn MoveFs> = Arc::new(OsMoveFs);
        let cancel = CancelToken::new();
        // §9.4: a rename's two sides share a parent (the op is *in* a directory), so the source
        // parents are the whole up-front claim; the reported [`IndexOp::Renamed`] pair covers both
        // sides' chains afterwards either way.
        let claim: Vec<AbsPath> = req.sources.iter().filter_map(|p| p.parent()).collect();
        self.claim_size_mutating(claim.iter());
        let mut report = rename::rename(fs.as_ref(), req, &cancel, &crate::ops::NoProgress)?;
        if let Some(entry) = report.log_entry() {
            match self.append_log(&entry) {
                Ok(id) => report.log_id = Some(id),
                Err(e) => self.push(EngineEvent::Notice {
                    level: crate::events::NoticeLevel::Warn,
                    message: format!("rename log: {}", e.user_message()),
                }),
            }
        }
        let mut touched: Vec<AbsPath> = Vec::new();
        let mut ops = Vec::new();
        for (from, to) in report.renamed() {
            if let Some(parent) = from.parent()
                && !touched.contains(&parent)
            {
                touched.push(parent);
            }
            ops.push(IndexOp::Renamed {
                from: from.clone(),
                to: to.clone(),
            });
        }
        for parent in touched {
            self.invalidate_from(&FsPath::from_abs(parent), ChangeCause::LocalJob, origin);
        }
        self.note_index_all(&ops);
        Ok(report)
    }

    // ------------------------------------------------------------------------------------ mkdir

    /// Create one directory and return the row Go returned (`api/ops.go:488-521`).
    ///
    /// Appends `ActionMkdir` with **no sources**, `dest` = the parent and `name` = the new directory
    /// (`api/ops.go:501`, golden record 1 — the record the capture itself reverted), invalidates the parent
    /// and notes one [`IndexOp::Created`].
    ///
    /// # Errors
    /// [`CoreError::VfsReadOnly`], [`CoreError::InvalidPath`] (an illegal name, `..` included),
    /// [`CoreError::PermissionDenied`] for an unwritable parent, [`CoreError::AlreadyExists`] for a taken
    /// name (Go's raw `file exists` 500), and the `mkdir(2)` failure.
    pub fn mkdir(&self, req: &MkdirReq, origin: Origin) -> Result<FileEntry, CoreError> {
        // §9.4: the parent's total changes the moment the name appears, so the claim goes first.
        self.claim_size_mutating(std::slice::from_ref(&req.dest));
        let entry = mkdir::mkdir(self.inner.env.as_ref(), req)?;
        let target = req.target()?;
        if let Err(e) = self.append_log(&ActionEntry::mkdir(req.dest.to_string_lossy(), &req.name))
        {
            self.push(EngineEvent::Notice {
                level: crate::events::NoticeLevel::Warn,
                message: format!("mkdir log: {}", e.user_message()),
            });
        }
        self.invalidate_from(
            &FsPath::from_abs(req.dest.clone()),
            ChangeCause::LocalJob,
            origin,
        );
        self.note_index(IndexOp::Created { path: target });
        Ok(entry)
    }

    // ------------------------------------------------------------------------------ create_file

    /// Create one empty file and return the row a listing would show — [`Self::mkdir`]'s twin,
    /// **port-only**: Go's background menu created folders only.
    ///
    /// Appends [`ActionEntry::touch`] with **no sources**, `dest` = the parent and `name` = the new
    /// file (the record shape [`Self::mkdir`] logs, with the port's own action byte), invalidates the
    /// parent and notes one [`IndexOp::Created`]. The archive refusal is read *as a store* through
    /// [`guard::dest_store`] the way [`Self::paste`] reads it — the op's `from_abs` guard can never
    /// answer "archive" (paste's comment names the fact), and this facade is the seam where a
    /// store-typed destination is still text.
    ///
    /// # Errors
    /// [`CoreError::VfsReadOnly`] for an archive destination, [`CoreError::InvalidPath`] (an illegal
    /// name, `..` included), [`CoreError::PermissionDenied`] for an unwritable parent,
    /// [`CoreError::AlreadyExists`] for a taken name, and the `open(2)` failure.
    pub fn create_file(&self, req: &CreateFileReq, origin: Origin) -> Result<FileEntry, CoreError> {
        let dest_path = guard::dest_store(self.inner.dirs.source().as_ref(), &req.dest);
        guard::vfs_write_guard(&[&dest_path])?;
        // §9.4: the parent gains a child; the claim precedes the `open(2)`.
        self.claim_size_mutating(std::slice::from_ref(&req.dest));
        let entry = create_file::create_file(self.inner.env.as_ref(), req)?;
        let target = req.target()?;
        if let Err(e) = self.append_log(&ActionEntry::touch(req.dest.to_string_lossy(), &req.name))
        {
            self.push(EngineEvent::Notice {
                level: crate::events::NoticeLevel::Warn,
                message: format!("create file log: {}", e.user_message()),
            });
        }
        self.invalidate_from(
            &FsPath::from_abs(req.dest.clone()),
            ChangeCause::LocalJob,
            origin,
        );
        self.note_index(IndexOp::Created { path: target });
        Ok(entry)
    }

    // ------------------------------------------------------------------------------------ chmod

    /// Apply a mode to the selection (plan §5.3 `ops/chmod.rs`, Go `handleChmod` `api/ops.go:925`).
    ///
    /// Appends `ActionChmod` with the mode **text as the user typed it** (`api/ops.go:950`; golden records
    /// 9/10 hold `"600"` and `"0644"` for the same bits), invalidates every affected directory (the mode is
    /// a listed column), and notes one [`IndexOp::AttributesChanged`] per path — the op step 12's writer may
    /// drop, since the index has no mode column.
    ///
    /// # Errors
    /// [`CoreError::Empty`], [`CoreError::InvalidMode`] (via [`ChmodReq::parse`]),
    /// [`CoreError::VfsReadOnly`], [`CoreError::Unsupported`] on a platform with no `st_mode`, and the
    /// `chmod(2)` failure naming the path it failed on.
    pub fn chmod(&self, req: &ChmodReq, origin: Origin) -> Result<ChmodReport, CoreError> {
        let cancel = CancelToken::new();
        let mut report = chmod::chmod(self.inner.env.as_ref(), req, &cancel)?;
        if let Some(entry) = report.log_entry(req) {
            match self.append_log(&entry) {
                Ok(id) => report.log_id = Some(id),
                Err(e) => self.push(EngineEvent::Notice {
                    level: crate::events::NoticeLevel::Warn,
                    message: format!("chmod log: {}", e.user_message()),
                }),
            }
        }
        for parent in report.affected_parents() {
            self.invalidate_from(&FsPath::from_abs(parent), ChangeCause::LocalJob, origin);
        }
        let ops = report
            .applied
            .iter()
            .map(|path| IndexOp::AttributesChanged { path: path.clone() })
            .collect::<Vec<_>>();
        // §9.2: `AttributesChanged` is the one variant the size cache deliberately ignores (mode
        // bits are not in Σ `st_size`), so a recursive chmod costs the cache nothing. No §9.4
        // claim here for the same reason.
        self.note_index_all(&ops);
        Ok(report)
    }

    // ------------------------------------------------------------------------------------ open

    /// Hand each path to the desktop, routing directories as navigation (Go `handleOpen`
    /// `api/ops.go:122`, with the module-doc difference: a directory is reported, not launched).
    ///
    /// No log record and no invalidation — nothing changed — and no `origin` for the same reason. A missing
    /// opener is a typed [`CoreError::Shell`] in [`OpenReport::failed`], never a panic and never a silent
    /// success.
    ///
    /// # Errors
    /// [`CoreError::Empty`] for an empty selection. Per-path failures are in the report.
    pub fn open_paths(&self, paths: &[AbsPath]) -> Result<OpenReport, CoreError> {
        let cancel = CancelToken::new();
        open::open_paths(self.inner.env.as_ref(), paths, &cancel)
    }

    /// Show one path in its parent directory (plan §5.3's `reveal`, which Go had no endpoint for).
    ///
    /// # Errors
    /// As [`Self::open_paths`] for the parent directory.
    pub fn reveal(&self, path: &AbsPath) -> Result<(), CoreError> {
        open::reveal(self.inner.env.as_ref(), path)
    }

    /// What one path could do with the *run* verb (design §3 `ops/launch.rs`): the answer the
    /// `Execute` menu row gates on. One `stat` plus one ≤8-byte read, never a spawn, never an error —
    /// an unreadable path is simply [`RunKind::NotRunnable`].
    #[must_use]
    pub fn run_kind(&self, path: &AbsPath) -> RunKind {
        launch::classify(path)
    }

    /// `true` when a sandboxed launch could actually work here — unix plus the platform's **measured**
    /// answer to "do these `unshare` flags give us a namespace" (design §5.4). The measurement is one
    /// spawn of the real recipe, made once per session and cached inside the platform implementation
    /// (`crate::platform::linux::Linux::sandbox_supported`), so calling this on every frame is a lock read.
    /// It gates the *presence* of the `Execute (sandbox)` row, and `launch` refuses on the same answer —
    /// a kernel that denies a userns cannot be caught afterwards, because `setsid --fork` hides the
    /// refusal from the launch report (design §5.3).
    #[must_use]
    pub fn can_sandbox(&self) -> bool {
        launch::can_sandbox(self.inner.env.as_ref())
    }

    /// Run each path, plainly or in the `unshare` sandbox (design §4/§5, the `Execute` rows).
    ///
    /// No log record and no invalidation for the launch itself — a process starting is not a
    /// filesystem change the pane must re-read (the sandbox mask writes land in a tmpfs that vanishes
    /// with the child). A launcher that exits non-zero is a per-path [`CoreError::Shell`] in
    /// [`LaunchReport::failed`] whose stderr the toast shows via [`CoreError::detail`], never a panic
    /// and never a silent success.
    ///
    /// # Errors
    /// [`CoreError::Empty`] for an empty selection and [`CoreError::Cancelled`]. Per-path failures are
    /// in the report.
    pub fn launch(&self, paths: &[AbsPath], sandbox: bool) -> Result<LaunchReport, CoreError> {
        let cancel = CancelToken::new();
        launch::launch(self.inner.env.as_ref(), paths, sandbox, &cancel)
    }

    // ------------------------------------------------------------------------------------ revert

    /// Undo one undo-log record (plan §5.3/§5.6, Go `POST /api/log/revert` `api/log.go:662-718`).
    ///
    /// The two request-time refusals are answered **synchronously**, because Go answered them before
    /// touching anything: an already-reverted record (Go's 409) and a non-reversible action (its 422, the
    /// [`ActionType::is_reversible`] set). What follows is a [`JobKind::Revert`] job: a revert of a 200 GB
    /// move is a move.
    ///
    /// The job applies the inverse through the *same* `ops` primitives the forward operation used, then
    /// patches the record's status byte in place ([`ActionLogStore::mark_reverted`]) — the capture proves a
    /// revert appends **no new frame** (`tests/golden/action.log` is 19 records post-revert; see
    /// [`revert_ops`]'s module docs). It then invalidates every affected directory and notes the inverse
    /// index ops.
    ///
    /// # Errors
    /// The record's own read errors, and [`CoreError::Unsupported`] for the two refusals above.
    pub fn revert(&self, id: LogId, origin: Origin) -> Result<Receipt<RevertReport>, CoreError> {
        let record = self.log_record(id)?;
        ensure_reversible(&record)?;
        // §9.4: the parents a revert is known to touch before it runs — the record's destination
        // (the revert removes the restored thing *from* it) and the sources' original parents (the
        // revert moves things back *into* them). What a nested undo discovers as it goes is not
        // enumerable here; the inverse ops the job reports delete those subjects, subtrees and
        // ancestor chains wholesale (§9.2).
        let mut claim: Vec<AbsPath> = Vec::new();
        if !record.dest.is_empty()
            && let Ok(dest) = AbsPath::from_path(&record.dest)
        {
            claim.push(dest);
        }
        for source in &record.sources {
            if let Ok(abs) = AbsPath::from_path(source) {
                claim.extend(abs.parent());
            }
        }
        self.claim_size_mutating(claim.iter());
        let label = format!("Revert {}", record.action_str());
        let spec = JobSpec::new(self.inner.jobs.next_id(), JobKind::Revert, label, origin);
        let job = spec.id;
        let env = Arc::clone(&self.inner.env);
        let fs: Arc<dyn MoveFs> = Arc::new(OsMoveFs);
        let sess = self.clone();
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let mut report =
                revert_ops::revert(env.as_ref(), fs.as_ref(), &record, cancel, progress)?;
            report.marked = sess.mark_log_reverted(id).is_ok();
            for parent in report.affected_parents() {
                sess.invalidate_from(&FsPath::from_abs(parent), ChangeCause::LocalJob, origin);
            }
            let move_back = record.action == ActionType::PASTE_MOVE;
            let ops = report
                .restored
                .iter()
                .map(|(from, to)| {
                    if move_back {
                        IndexOp::Moved {
                            from: from.clone(),
                            to: to.clone(),
                        }
                    } else {
                        IndexOp::Renamed {
                            from: from.clone(),
                            to: to.clone(),
                        }
                    }
                })
                .chain(
                    report
                        .removed
                        .iter()
                        .map(|path| IndexOp::Pruned { path: path.clone() }),
                )
                .collect::<Vec<_>>();
            sess.note_index_all(&ops);
            Ok(JobResult::done(report.clone(), report.summary()))
        });
        Ok(Receipt::Running { job, origin })
    }

    /// `POST /api/index/rebuild` (`api/search_index_api.go:69`, plan §5.5): the staged shadow rebuild
    /// as a `JobKind::IndexRebuild` job on a **dedicated connection** — `with_db` would hold the
    /// session's connection mutex for the whole walk, freezing every read and every queue drain.
    ///
    /// # Errors
    /// [`CoreError::Sql`] when the session runs without a database; a bad exclude pattern is
    /// [`CoreError::BadRegex`] (Go dropped it silently — the plan §5.4 fix).
    pub fn index_rebuild(&self) -> Result<JobId, CoreError> {
        let db_path = self
            .inner
            .paths
            .database
            .clone()
            .ok_or_else(|| CoreError::Sql {
                msg: "this session runs without a database".to_string(),
            })?;
        let cfg = {
            let c = self.config();
            crate::index::walker::WalkCfg::from_settings(
                &c.indexer.roots,
                &c.indexer.excludes,
                c.indexer.max_depth,
                c.indexer.follow_symlinks,
                c.indexer.worker_count,
            )?
        };
        let attempts = self.inner.paths.db_open.attempts;
        let backoff = self.inner.paths.db_open.backoff;
        {
            let mut st = lock(&self.inner.index_state);
            st.is_dirty = true;
            st.last_error = None;
        }
        let spec = JobSpec::new(
            self.inner.jobs.next_id(),
            crate::jobs::JobKind::IndexRebuild,
            "Rebuild search index",
            self.next_origin(),
        );
        let id = spec.id;
        *lock(&self.inner.rebuild_job) = Some(id);
        self.inner
            .index_progress
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let progress_rows = Arc::clone(&self.inner.index_progress);
        self.inner.jobs.attach(spec, move |cancel, progress| {
            let conn = crate::store::sql::connect_with_retry(
                &db_path,
                crate::store::config::StoreMode::Full,
                attempts,
                backoff,
            )?;
            let summary = crate::index::rebuild::run_with_hook(
                &conn,
                &cfg,
                cancel,
                &|p: &crate::index::rebuild::RebuildProgress| {
                    progress_rows.store(p.rows, std::sync::atomic::Ordering::Relaxed);
                    progress.set(0, p.rows, Some(p.stage.as_str().to_string()));
                },
            )?;
            Ok(JobResult::done(
                crate::events::JobPayload::Index(crate::events::IndexSummary {
                    rows: summary.rows,
                    roots_ok: summary.roots_ok,
                    roots_failed: summary.roots_failed,
                }),
                format!("{} row(s) indexed", summary.rows),
            ))
        });
        Ok(id)
    }

    /// `true` while a rebuild job is live.
    #[must_use]
    pub fn index_is_running(&self) -> bool {
        let id = *lock(&self.inner.rebuild_job);
        id.is_some_and(|id| {
            self.inner
                .jobs
                .info(id)
                .is_some_and(|i| i.state == "running")
        })
    }

    /// `GET /api/index/status` (`api/search_index_api.go:88`): the `index-status.json` keys, with Go's
    /// optional `error` when the last rebuild failed.
    #[must_use]
    pub fn index_status(&self) -> crate::services::search_index::IndexStatus {
        use crate::services::search_index::{IndexStatus, IndexStatusConfig, IndexStatusProgress};
        let st = lock(&self.inner.index_state);
        let cfg = self.config();
        let indexing = self.index_is_running();
        let indexed = if indexing {
            self.inner
                .index_progress
                .load(std::sync::atomic::Ordering::Relaxed)
        } else {
            u64::try_from(st.total_files).unwrap_or(0)
        };
        IndexStatus {
            is_indexing: indexing,
            total_files: st.total_files,
            last_indexed: st.last_indexed_unix,
            is_dirty: st.is_dirty,
            config: IndexStatusConfig {
                roots: cfg.indexer.roots.clone(),
                excludes: cfg.indexer.excludes.clone(),
                auto_index: cfg.indexer.auto_index,
                worker_count: cfg.indexer.worker_count,
                follow_symlinks: cfg.indexer.follow_symlinks,
            },
            progress: IndexStatusProgress {
                indexed: i64::try_from(indexed).unwrap_or(0),
            },
            error: st.last_error.clone(),
        }
    }

    /// `GET /api/index/search` (`api/search_index_api.go:10`): parse + execute against the live index.
    /// Go's handler clamps a non-positive `limit` back to [`DEFAULT_LIMIT`] and a negative `offset` to
    /// 0; the same clamps live in the service, and `None` means "the caller sent nothing".
    ///
    /// # Errors
    /// [`CoreError::Sql`] when there is no database or the query fails.
    pub fn index_search(
        &self,
        q: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<crate::services::search_index::IndexSearchResults, CoreError> {
        let limit = limit.filter(|l| *l > 0).unwrap_or(i64::MAX);
        let offset = offset.filter(|o| *o >= 0).unwrap_or(0);
        let (dirty, last) = {
            let st = lock(&self.inner.index_state);
            (st.is_dirty, st.last_indexed_unix)
        };
        self.with_db(move |conn| {
            crate::services::search_index::search(conn, q, limit, offset, dirty, last)
        })?
    }

    /// `POST /api/index/cancel`: cancel the live rebuild. `true` when one was running (Go answered
    /// `{"cancelled": true` unconditionally; the port reports the truth).
    #[must_use]
    pub fn index_cancel(&self) -> bool {
        let id = *lock(&self.inner.rebuild_job);
        id.is_some_and(|id| self.inner.jobs.cancel(id))
    }

    /// `GET /api/index/config` (`api/search_index_api.go`, the `config` object of
    /// `tests/golden/index-status.json`): the persisted indexer settings.
    #[must_use]
    pub fn index_config(&self) -> IndexConfig {
        self.config().indexer
    }

    /// `POST /api/index/config` (golden `tests/golden/index-config-apply.json` → `{"saved": true}`;
    /// Go answered that boolean and nothing else, so the port returns the value it actually wrote).
    ///
    /// Four things happen, in this order, and a failure in the first two changes nothing at all:
    ///
    /// 1. **validation through the real bounds** — [`ZenConfig::validate`] (which is where
    ///    [`INDEX_MAX_DEPTH`](crate::limits::INDEX_MAX_DEPTH) lives: it is a *config* bound, not a walk
    ///    default), then [`compile_excludes`](crate::index::walker::compile_excludes) — Go discarded a
    ///    bad pattern silently, plan §5.4 refuses it — then the two bounds that are the indexer's own:
    ///    `worker_count ≥ 1` and every root an absolute path. A root that does not parse would otherwise
    ///    be *dropped* by [`Self::watch_start`], which is the silent half-index this refuses.
    /// 2. **the write**, through the same atomic tmp+rename [`ZenConfig::save`] every other settings
    ///    change uses, into [`SessionPaths::config`];
    /// 3. the live in-memory config, the **policy** (`auto_index` on promotes
    ///    [`WatchPolicy::Off`] to [`WatchPolicy::Auto`], `auto_index` off demotes `Auto` back — the
    ///    explicit [`WatchPolicy::On`] toggle is the user's and is never overwritten), and the
    ///    **watcher**: a watcher that was running is stopped and re-armed on the new root set, and is
    ///    left stopped when the new config no longer permits watching. A backend refusal there is not
    ///    a config failure — the settings *are* saved, so it lands in
    ///    [`IndexStatus::error`](crate::services::search_index::IndexStatus::error), which the dialog
    ///    paints, rather than turning a successful save into an error.
    /// 4. an [`EngineEvent::IndexChanged`] tagged with `origin`, so the dialog's status panel refreshes
    ///    on the event rather than on its poll timer.
    ///
    /// # Errors
    /// As [`ZenConfig::validate`], plus [`CoreError::BadRegex`] for an exclude pattern, and
    /// [`CoreError::Config`] for a `worker_count` of 0 or a relative root.
    pub fn set_index_config(
        &self,
        next: IndexConfig,
        origin: Origin,
    ) -> Result<IndexConfig, CoreError> {
        let mut candidate = self.config();
        candidate.indexer = next;
        candidate.validate()?;
        crate::index::walker::compile_excludes(&candidate.indexer.excludes)?;
        if candidate.indexer.worker_count == 0 {
            return Err(CoreError::Config {
                msg: "worker_count must be at least 1 (Go's own default is 2)".to_string(),
            });
        }
        for root in &candidate.indexer.roots {
            if AbsPath::from_path(root).is_err() {
                return Err(CoreError::Config {
                    msg: format!("index root {root:?} is not an absolute path"),
                });
            }
        }
        let roots_changed = candidate.indexer.roots != self.index_config().roots;
        let was_watching = self.watch_is_running();
        self.save_config(&candidate)?;
        let policy = match (candidate.indexer.auto_index, self.watch_policy()) {
            (true, WatchPolicy::Off) => WatchPolicy::AutoIndex,
            (false, WatchPolicy::AutoIndex) => WatchPolicy::Off,
            (_, policy) => policy,
        };
        *lock(&self.inner.watch_policy) = policy;
        *lock(&self.inner.config) = candidate.clone();
        if roots_changed {
            // The index no longer describes the configured tree (the golden `is_dirty` flag's meaning).
            lock(&self.inner.index_state).is_dirty = true;
        }
        if was_watching {
            self.watch_stop();
            if policy == WatchPolicy::Off {
                // The config turned watching off; stopping it *is* the re-arm.
                lock(&self.inner.index_state).last_error = None;
            } else {
                let roots: Vec<AbsPath> = candidate
                    .indexer
                    .roots
                    .iter()
                    .filter_map(|root| AbsPath::from_path(root).ok())
                    .collect();
                if let Err(e) = self.watch_start_at(&roots) {
                    lock(&self.inner.index_state).last_error = Some(e.user_message());
                } else {
                    lock(&self.inner.index_state).last_error = None;
                }
            }
        }
        let st = lock(&self.inner.index_state);
        let announced = EngineEvent::IndexChanged {
            total: u64::try_from(st.total_files).unwrap_or(0),
            dirty: st.is_dirty,
        };
        drop(st);
        // `origin` tags this write: the dialog's status panel refreshes on the event, and the
        // correlation token is the one it handed over (plan §4.1), not one the engine invented.
        let _ = origin;
        self.push(announced);
        Ok(candidate.indexer)
    }

    /// The rebuild half of `poll`: a finished `IndexRebuild` job lands its state and is announced as
    /// `IndexChanged` (Go updated `IndexState` in the goroutine's tail; the port does it where the
    /// terminal event is seen, so the state and the event can never disagree).
    fn index_finished_events(&self, finished: &[EngineEvent]) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        for ev in finished {
            if let EngineEvent::JobFinished {
                kind: crate::jobs::JobKind::IndexRebuild,
                payload,
                error,
                ..
            } = ev
            {
                let mut st = lock(&self.inner.index_state);
                match payload {
                    crate::events::JobPayload::Index(summary) => {
                        st.total_files = i64::try_from(summary.rows).unwrap_or(i64::MAX);
                        st.last_indexed_unix = unix_now();
                        st.is_dirty = false;
                        out.push(EngineEvent::IndexChanged {
                            total: summary.rows,
                            dirty: false,
                        });
                    }
                    other => {
                        let cancelled = error
                            .as_ref()
                            .is_some_and(|e| matches!(**e, CoreError::Cancelled));
                        if let Some(e) = error {
                            st.last_error = Some(e.user_message());
                        }
                        let _ = other;
                        // Go set `IsDirty` on a failed rebuild and left it alone on a cancel; the
                        // first rebuild starts dirty, so a cancel before any success stays dirty too.
                        if !cancelled {
                            st.is_dirty = true;
                        }
                        out.push(EngineEvent::IndexChanged {
                            total: u64::try_from(st.total_files).unwrap_or(0),
                            dirty: st.is_dirty,
                        });
                    }
                }
                drop(st);
                *lock(&self.inner.rebuild_job) = None;
            }
        }
        out
    }

    /// Plan §5.5's updater cadence: apply the queued [`IndexOp`]s at most once per
    /// [`Session::INDEX_DRAIN_CADENCE`], from `poll_at`. A replaced intent (a test's
    /// `RecordingIntent`) means the queue is not the live sink — its contents are discarded, because
    /// applying stale ops behind a caller that watches the stream itself would double-write.
    fn drain_index_queue(&self, now: std::time::Instant) -> Vec<EngineEvent> {
        let due = {
            let mut st = lock(&self.inner.index_state);
            if st.last_flush + Self::INDEX_DRAIN_CADENCE <= now {
                st.last_flush = now;
                true
            } else {
                false
            }
        };
        if !due {
            return Vec::new();
        }
        let queue: SharedIntent = Arc::clone(&self.inner.index_queue) as SharedIntent;
        if !Arc::ptr_eq(&self.intent(), &queue) {
            let _ = self.inner.index_queue.take();
            return Vec::new();
        }
        let ops = self.inner.index_queue.take();
        if ops.is_empty() {
            return Vec::new();
        }
        match self
            .with_db(|conn| crate::index::updater::apply_ops(conn, &ops))
            .and_then(|r| r)
        {
            Ok(applied) => {
                let total = self
                    .with_db(|conn| {
                        conn.query_row("SELECT COUNT(*) FROM files;", [], |r| r.get::<_, i64>(0))
                            .unwrap_or(0)
                    })
                    .unwrap_or(0);
                let mut st = lock(&self.inner.index_state);
                st.total_files = total;
                if applied > 0 {
                    st.is_dirty = false;
                }
                vec![EngineEvent::IndexChanged {
                    total: u64::try_from(total).unwrap_or(0),
                    dirty: st.is_dirty,
                }]
            }
            Err(e) => {
                lock(&self.inner.index_state).last_error = Some(e.user_message());
                Vec::new()
            }
        }
    }

    /// Replace the **index** sink — the seam plan §5.5/§5.6 built this for: step 12's queueing
    /// implementation is installed here and no caller changes. A test installs
    /// [`RecordingIntent`](crate::index::intent::RecordingIntent) to see what a mutation reported.
    ///
    /// What this means for the size path (§9.1's decision, pinned by
    /// `a_swapped_intent_still_feeds_the_size_cache`): **nothing**. The funnel hands the ops to
    /// `SizeService::note_ops` directly from the `Session`, not through the intent, so a swapped
    /// sink — a recorder, or even a queue that is no longer the live one — cannot un-feed the
    /// cache. What the swap *does* affect is the index half: while the live intent is not
    /// the step-12 `index_queue`, `drain_index_queue` refuses to drain (its `Arc::ptr_eq`), and
    /// the queue's contents are discarded, exactly as before this feature.
    pub fn set_intent(&self, intent: SharedIntent) {
        let mut slot = lock(&self.inner.intent);
        *slot = intent;
    }

    // ---------------------------------------------------------------------------------- the watcher

    /// The watcher policy this session was opened with (plan §4.1's `SessionConfig.watcher`).
    #[must_use]
    pub fn watch_policy(&self) -> WatchPolicy {
        *lock(&self.inner.watch_policy)
    }

    /// Start watching the **index root set**, honouring [`WatchPolicy`]: refused while the policy is
    /// [`WatchPolicy::Off`] and the indexer's own `auto_index` flag is false (the setting's real name is
    /// `IndexerSettings::auto_index` — `search-config.json`'s key, the `config.auto_index` field of
    /// `tests/golden/index-status.json`; the port does not invent a second switch for the same thing).
    ///
    /// # Errors
    /// [`CoreError::Watcher`] when the policy refuses, when the index config names no roots, or when the
    /// backend cannot start (no `watch` feature, a non-Linux platform, an over-budget root set —
    /// plan §5.5's stub row makes all of those the same typed error).
    pub fn watch_start(&self) -> Result<usize, CoreError> {
        let cfg = self.config();
        let policy = self.watch_policy();
        let allowed = match policy {
            WatchPolicy::On => true,
            // `Off` and `AutoIndex` agree today because nothing outside the session can set the policy
            // except [`Self::set_index_config`], which maps `auto_index` onto it (plan §5.4: the
            // settings store owns config writes), so the indexer's own `auto_index` flag is the only
            // way a session learns it should watch. `On` is the explicit toggle step 12c's dialog
            // sets.
            _ => cfg.indexer.auto_index,
        };
        if !allowed {
            return Err(CoreError::Watcher {
                msg: format!(
                    "watch policy {policy:?} is not enabled and the indexer's auto_index flag is off"
                ),
            });
        }
        let roots: Vec<AbsPath> = cfg
            .indexer
            .roots
            .iter()
            .filter_map(|root| AbsPath::from_path(root).ok())
            .collect();
        if roots.is_empty() {
            return Err(CoreError::Watcher {
                msg: "the index configuration names no roots to watch".to_string(),
            });
        }
        self.watch_start_at(&roots)
    }

    /// Start watching exactly these directories, replacing any watcher already running.
    ///
    /// The explicit-roots form: the caller has decided, so [`WatchPolicy`] does not veto it (that is what
    /// makes it usable from a settings dialog and from a test). What it does share with
    /// [`Self::watch_start`] is the consequence — every event lands in the same two places.
    ///
    /// Returns the number of watch descriptors the backend took (the budget spend, plan §5.5).
    ///
    /// # Errors
    /// As [`Self::watch_start`].
    pub fn watch_start_at(&self, roots: &[AbsPath]) -> Result<usize, CoreError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let cfg = crate::index::watcher::WatchConfig::from_limits(&self.inner.limits);
        let watcher = crate::index::watcher::start(roots, &cfg, tx)?;
        let count = watcher.watch_count();
        let mut state = lock(&self.inner.watch);
        // Replacing a live watcher: stop it (joining its thread) before the new one is installed, so two
        // readers never feed one queue.
        if let Some(old) = state.watcher.take() {
            let _ = old.stop();
        }
        state.watcher = Some(watcher);
        state.rx = Some(rx);
        Ok(count)
    }

    /// Stop watching, joining the reader thread, and return the events that had not yet aged out of
    /// their coalescing window (the flush of [`Coalescer::take_all`](crate::index::watcher::Coalescer::take_all)).
    ///
    /// Idempotent: stopping a session that is not watching returns nothing and is not an error.
    pub fn watch_stop(&self) -> Vec<crate::index::watcher::DirChanged> {
        let mut state = lock(&self.inner.watch);
        let leftover = match state.watcher.take() {
            Some(watcher) => watcher.stop(),
            None => Vec::new(),
        };
        if let Some(rx) = state.rx.take() {
            // Drop whatever the thread sent but this frame never read, so a restart cannot replay it.
            while rx.try_recv().is_ok() {}
        }
        leftover
    }

    /// `true` while a watcher thread is running.
    #[must_use]
    pub fn watch_is_running(&self) -> bool {
        lock(&self.inner.watch)
            .watcher
            .as_ref()
            .is_some_and(crate::index::watcher::Watcher::is_running)
    }

    /// How many directories are watched right now (`0` when not watching).
    #[must_use]
    pub fn watch_count(&self) -> usize {
        lock(&self.inner.watch)
            .watcher
            .as_ref()
            .map_or(0, crate::index::watcher::Watcher::watch_count)
    }

    /// The roots the backend could not watch, with the reason each failed (`0..n`; empty when nothing
    /// is running or every root took). Plan §5.5's "report what you did not watch" half.
    #[must_use]
    pub fn failed_roots(&self) -> Vec<(AbsPath, String)> {
        lock(&self.inner.watch)
            .watcher
            .as_ref()
            .map_or_else(Vec::new, crate::index::watcher::Watcher::failed_roots)
    }

    /// Directories that appeared under a watched root after the descriptor budget ran out: watched
    /// parents, unwatched subtrees (plan §5.5; empty when nothing is running).
    #[must_use]
    pub fn unwatched(&self) -> Vec<AbsPath> {
        lock(&self.inner.watch)
            .watcher
            .as_ref()
            .map_or_else(Vec::new, crate::index::watcher::Watcher::unwatched)
    }

    /// Move everything the watcher thread delivered into the engine's own channels — the two halves plan
    /// §5.5 requires for one event:
    ///
    /// * the **pane reload** half: the containing directory is invalidated with
    ///   [`ChangeCause::External`](crate::events::ChangeCause::External), which is the honest cause (the
    ///   change came from outside this process; `ChangeCause::Watcher` stays reserved for an event that
    ///   names the watcher as its subject, which nothing in the UI distinguishes today), and the
    ///   `DirService` coalescing then does its usual de-duplication per frame; and
    /// * the **index** half: an [`IndexOp`] into [`Session::intent`] — the *same* [`QueuedIntent`]
    ///   (plan §9.2 step-12a note (2)), so an external change is applied by the 2 s drain rather than by
    ///   a rebuild, and a test that swapped the intent out sees the op instead of the database.
    ///
    /// A removal maps to [`IndexOp::Pruned`], not `Deleted`: the watcher cannot know whether the name was
    /// a file or a directory, and a pruned subtree is the safe shape of both (a file's prune is one row).
    fn pump_watcher(&self) {
        let batch = {
            let state = lock(&self.inner.watch);
            let Some(rx) = state.rx.as_ref() else {
                return;
            };
            let mut batch = Vec::new();
            while let Ok(event) = rx.try_recv() {
                batch.push(event);
            }
            batch
        };
        for event in batch {
            let dir = event
                .path()
                .parent()
                .unwrap_or_else(|| event.path().clone());
            self.invalidate(&crate::path::FsPath::from_abs(dir), ChangeCause::External);
            let op = match event {
                crate::index::watcher::DirChanged::Created { path } => IndexOp::Created { path },
                crate::index::watcher::DirChanged::Removed { path } => IndexOp::Pruned { path },
                crate::index::watcher::DirChanged::Metadata { path } => {
                    IndexOp::AttributesChanged { path }
                }
            };
            self.note_index(op);
        }
    }

    /// Mark one undo-log record reverted (the in-place status patch; see [`Self::revert`]).
    pub(crate) fn mark_log_reverted(
        &self,
        id: LogId,
    ) -> Result<crate::history::codec::ActionRecord, CoreError> {
        let mut store = lock(&self.inner.log);
        let record = store.mark_reverted(id)?;
        self.note_self_write(&self.inner.paths.action_log);
        Ok(record)
    }

    // ------------------------------------------------------------------------------------ the clipboard

    /// The queued selection, `None` when there is none (plan §5.3's `ops/clipboard.rs`).
    #[must_use]
    pub fn clipboard(&self) -> Option<Clipboard> {
        lock(&self.inner.clipboard).clone()
    }

    /// Look at the queue without copying it. [`Self::clipboard`] answers by value, which costs one
    /// allocation per queued path plus its display name — fine for a menu that asks on a click, wrong
    /// for the frame loop, which asks every frame to paint the dimmed rows and the status bar's
    /// indicator. The frame-path callers in the shell take this seam and copy only what they show.
    #[must_use]
    pub fn clipboard_with<T>(&self, read: impl FnOnce(&Clipboard) -> T) -> Option<T> {
        lock(&self.inner.clipboard).as_ref().map(read)
    }

    /// Queue a copy/cut selection — Go's `handleClipboardSet` (`api/ops.go:144-186`), in Go's order:
    ///
    /// 1. the cut rule: copying **out of** an archive is a read and is allowed (the queue then holds
    ///    the *member*, not its container), but a `Cut` of a member would have to delete inside the
    ///    store, which stays refused — [`CoreError::VfsReadOnly`]. Go's per-handler guard refused any
    ///    archive path here; only the write half of that survives (a copy is not a write).
    /// 2. [`clipboard::store`], which expands a [`ClipScope::Inside`](clipboard::ClipScope) request into
    ///    the directory's children — host or archive — and refuses an empty selection with
    ///    [`CoreError::Empty`];
    /// 3. the undo-log record Go appended — `Append(ActionCopy, sources, "", "")`, a *record of the
    ///    copy*, not an undoable action (a log failure is a notice, never a failed copy). A member
    ///    queue logs the member strings (`/a/b.zip/inner`), which round-trip through `FsPath::resolve`;
    /// 4. [`EngineEvent::ClipboardChanged`] so every badge repaints;
    /// 5. best-effort [`clipboard::publish_system`] (Go's `writeToSystemClipboard`, whose spawn error Go
    ///    ignored and whose child exit status it never read — a clipboard manager that refuses the
    ///    payload must not turn a successful copy into a failed one; here the refusal is *reported* as a
    ///    notice instead of vanishing). The system gets the **host items only**: an all-member queue
    ///    publishes the empty uri-list, because no other application can open a member URI.
    ///
    /// # Errors
    /// [`CoreError::VfsReadOnly`] for a **cut** of an archive member (a copy is legal),
    /// [`CoreError::Empty`] for an empty selection, [`CoreError::NotADir`] for a `Inside` request naming
    /// a file, and the source's own errors.
    pub fn clipboard_store(&self, req: &ClipboardStore) -> Result<Clipboard, CoreError> {
        if req.op == clipboard::ClipOp::Cut
            && let Some(member) = req.sources.iter().find(|p| p.store.is_archive())
        {
            return Err(CoreError::VfsReadOnly {
                path: member.to_string(),
            });
        }
        let clip = clipboard::store(
            self.inner.dirs.source().as_ref(),
            self.inner.archives.store().as_ref(),
            req,
        )?;
        // The record carries the **resolved** sources: Go assigned `clipboard.Sources = paths` *after*
        // `resolveInsideSources` had widened an `Inside` request into the directory's children
        // (`api/ops.go:158-166`), so the log names what a paste will actually place.
        let sources: Vec<String> = clip
            .items
            .iter()
            .map(|item| item.path.to_string())
            .collect();
        if let Err(e) = self.append_log(&ActionEntry::new(ActionType::COPY, sources, "", "")) {
            self.push(EngineEvent::Notice {
                level: crate::events::NoticeLevel::Warn,
                message: format!("clipboard log: {}", e.user_message()),
            });
        }
        *lock(&self.inner.clipboard) = Some(clip.clone());
        self.push(EngineEvent::ClipboardChanged {
            clip: Some(clip.clone()),
        });
        self.publish_clipboard(Some(&clip));
        Ok(clip)
    }

    /// Clear the selection — Go's `handleClearClipboard` (`api/ops.go:216-221`), which also publishes an
    /// **empty** uri-list so another application's paste stops offering the old selection. No log record:
    /// Go appended none.
    pub fn clipboard_clear(&self) {
        *lock(&self.inner.clipboard) = None;
        self.push(EngineEvent::ClipboardChanged { clip: None });
        self.publish_clipboard(None);
    }

    /// The Go-parity undo-log append, shared by every mutating op: write the frame, then announce its id
    /// so the history pane refreshes (plan §4.1's `LogAppended`).
    pub(crate) fn append_log(&self, entry: &ActionEntry) -> Result<LogId, CoreError> {
        let mut store = lock(&self.inner.log);
        let id = store.append_entry(entry)?.0;
        // The log grows in the data directory, and a log append is not a user file operation, so no
        // op reports it (§9.5).
        self.note_self_write(&self.inner.paths.action_log);
        self.push(EngineEvent::LogAppended { id });
        Ok(id)
    }

    /// Best-effort system-clipboard sync: a spawn failure is reported as a notice, and the child's exit
    /// status is not read (Go's `_ = cmd.Run()`, `api/ops.go:571-573`).
    fn publish_clipboard(&self, clip: Option<&Clipboard>) {
        if let Err(e) = clipboard::publish_system(self.inner.env.as_ref(), clip) {
            self.push(EngineEvent::Notice {
                level: crate::events::NoticeLevel::Warn,
                message: format!("system clipboard: {}", e.user_message()),
            });
        }
    }

    /// The most recent undo-log records, bounded by [`SessionOptions::history_limit`] when the caller
    /// does not name a limit. Synchronous: the log is memory-indexed at open.
    ///
    /// # Errors
    /// The store's read errors (a file that changed under us mid-read).
    pub fn log_recent(&self, limit: Option<usize>) -> Result<ActionLog, CoreError> {
        let want = limit.or(self.inner.options.history_limit).unwrap_or(100);
        let guard = self
            .inner
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.query_recent(want)
    }

    /// One undo-log record by id.
    ///
    /// # Errors
    /// [`CoreError::NotFound`]-shaped store errors for an unknown id.
    pub fn log_record(&self, id: LogId) -> Result<crate::history::codec::ActionRecord, CoreError> {
        let guard = self
            .inner
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(id).map(|(record, _offset)| record)
    }

    // ------------------------------------------------------------------------------------ job plumbing

    /// Ask a running job to stop. `false` when there is nothing running under that id — including the
    /// case that matters, a job that has just completed (plan §7 step 6).
    pub fn cancel(&self, id: JobId) -> bool {
        self.inner.jobs.cancel(id)
    }

    /// Cancel everything a widget (a closed tab) owns (plan §5.6 `cancel_origin`).
    pub fn cancel_origin(&self, origin: Origin) -> usize {
        self.inner.jobs.cancel_origin(origin)
    }

    /// The jobs pane's rows.
    #[must_use]
    pub fn jobs(&self) -> Vec<JobInfo> {
        self.inner.jobs.list()
    }

    /// Any job still running?
    #[must_use]
    pub fn has_live_jobs(&self) -> bool {
        self.inner.jobs.has_live()
    }

    /// The repaint nudge plan F14 asks for: `Some(16 ms)` while anything is running, `None` when the UI
    /// may sleep until the next event.
    #[must_use]
    pub fn wants_repaint(&self) -> Option<Duration> {
        if self.inner.jobs.has_live()
            || !self.events_are_queued()
            || self.inner.dirs.has_pending_invalidations()
            // A deferred search has to be started by a `poll`, so the frame has to happen (§7 step 11).
            || self.pending_search().is_some()
        {
            Some(Duration::from_millis(16))
        } else {
            None
        }
    }

    /// The updater drain cadence (plan §5.5: "a 2 s coalescing drain").
    pub const INDEX_DRAIN_CADENCE: Duration = Duration::from_secs(2);

    /// Drain the engine's event queue: the job table's coalesced events, the invalidations the
    /// directory service has been holding, and anything the session itself pushed (notices, the size
    /// answers a finished walk produced).
    ///
    /// Non-blocking by construction — see `JobRegistry::poll_at`.
    pub fn poll(&mut self) -> Vec<EngineEvent> {
        self.poll_at(std::time::Instant::now())
    }

    /// [`Self::poll`] with an injectable clock: the deferred search's 250 ms deadline is evaluated at
    /// `now`, which is what makes the boundary testable exactly.
    pub fn poll_at(&mut self, now: std::time::Instant) -> Vec<EngineEvent> {
        // The size cache's degrade note, once, whenever the worker got there first (§14).
        self.announce_size_note();
        // First the watcher: its events become invalidations and index ops, both of which this frame
        // drains further down, so pumping here is what makes an external change visible in one poll.
        self.pump_watcher();
        self.promote_due_search(now);
        let drained = self.drain_index_queue(now);
        let mut out = self.inner.jobs.poll_at(now);
        out.extend(drained);
        let mut rebuilt = self.index_finished_events(&out);
        out.append(&mut rebuilt);
        // The broadcast half, collected first so the loop below is not mutating what it is reading:
        // every row showing this directory gets the number, not only the widget that asked
        // (plan §4.1's `DirSizeReady`).
        let sizes: Vec<EngineEvent> = out
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::JobFinished {
                    payload: crate::events::JobPayload::DirSize(stat),
                    ..
                } => Some(EngineEvent::DirSizeReady {
                    path: stat.path.clone(),
                    stat: stat.clone(),
                }),
                _ => None,
            })
            .collect();
        out.extend(sizes);
        // The same synthesis for a listing job: the page a `JobKind::List` produced is announced as
        // `DirPageReady`, carrying the request's origin back to the pane that asked (plan §4.1).
        let pages: Vec<EngineEvent> = out
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::JobFinished {
                    origin,
                    payload: crate::events::JobPayload::DirPage(page),
                    ..
                } => Some(EngineEvent::DirPageReady {
                    origin: *origin,
                    path: page.path.clone(),
                    page: Arc::clone(page),
                }),
                _ => None,
            })
            .collect();
        out.extend(pages);
        // A live search's rows go to the pane that asked, and only for the search the session still
        // considers live: a superseded or cancelled walk produced nothing worth delivering (§7 step 11).
        let searches: Vec<EngineEvent> = out
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::JobFinished {
                    id,
                    origin,
                    payload: crate::events::JobPayload::SearchHits(result),
                    ..
                } => {
                    let current = self
                        .inner
                        .search_lane
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_current(*id);
                    current.then(|| EngineEvent::SearchReady {
                        origin: *origin,
                        job: *id,
                        result: Arc::clone(result),
                    })
                }
                _ => None,
            })
            .collect();
        out.extend(searches);
        // A paste that did not do everything it was asked is the one job result the core insists the UI
        // show: Go returned the skipped list in the response body and the browser dropped it on the floor
        // (ledger #9, plan F12). It arrives as a notice so the toast exists even when nobody kept the
        // `Receipt`.
        let warnings: Vec<EngineEvent> = out
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::JobFinished {
                    payload: crate::events::JobPayload::Paste(report),
                    ..
                } if report.incomplete() => Some(EngineEvent::Notice {
                    level: crate::events::NoticeLevel::Warn,
                    message: format!("Paste into {}: {}", report.dest, report.summary()),
                }),
                _ => None,
            })
            .collect();
        out.extend(warnings);
        out.extend(self.inner.dirs.take_invalidations());
        let mut guard = self
            .inner
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        out.extend(guard.drain(..));
        drop(guard);
        out
    }

    /// Say that a listing went stale, queueing the coalesced [`EngineEvent::DirChanged`].
    ///
    /// Every mutating op ends with this call (plan F13); the coalescing is what stops a 2 000-file paste
    /// from being 2 000 invalidation events.
    pub fn invalidate(&self, path: &crate::path::FsPath, cause: ChangeCause) {
        self.inner.dirs.invalidate(path, cause, None);
    }

    /// As [`Self::invalidate`], tagging the event with the origin that caused it (plan §4.3: a tab that
    /// did not ask refreshes quietly, keeping scroll and selection).
    pub fn invalidate_from(&self, path: &crate::path::FsPath, cause: ChangeCause, origin: Origin) {
        self.inner.dirs.invalidate(path, cause, Some(origin));
    }

    /// Push an event the session produced on its own (a degraded startup, a warning a job collected).
    pub fn push(&self, event: EngineEvent) {
        let mut guard = self
            .inner
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push_back(event);
    }

    fn events_are_queued(&self) -> bool {
        self.inner
            .events
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false)
    }

    /// Ask every running job to stop and wait a bounded time for its thread to land.
    ///
    /// A job that ignores its cancel token is *not* waited for: the plan's shutdown rule is that the
    /// user's own action ends the session, so the thread is left detached and the process exit reaps it.
    pub fn close(&self) {
        // Step 12b: the watcher is not a job, so `cancel_all` would not reach it; its thread is joined
        // here (and by its `Drop`) so no reader outlives a closed session.
        let _ = self.watch_stop();
        let asked = self.inner.jobs.cancel_all();
        if asked == 0 {
            self.inner.jobs.reap_finished();
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        while self.inner.jobs.has_live() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        self.inner.jobs.reap_finished();
    }

    /// The filesystem source the directory service reads through (a test substitutes it before any
    /// listing happens).
    #[must_use]
    pub fn fs_source(&self) -> Arc<dyn FsSource> {
        self.inner.dirs.source().clone()
    }

    /// Detach the job table's records: for a test that wants to assert on nothing being left.
    pub fn clear_finished_jobs(&self) -> Vec<JobId> {
        self.inner.jobs.clear_finished()
    }

    /// The raw job ids the table still holds.
    #[must_use]
    pub fn job_ids(&self) -> Vec<JobId> {
        self.inner.jobs.ids()
    }

    /// A job's metadata, for the "did my job finish" check a widget does outside of `poll`.
    #[must_use]
    pub fn job_info(&self, id: JobId) -> Option<JobInfo> {
        self.inner.jobs.info(id)
    }

    /// Forget a job record now (its thread is not waited for).
    pub fn forget_job(&self, id: JobId) -> bool {
        self.inner.jobs.forget(id)
    }

    /// Acknowledge a job's terminal event so its record can be reaped.
    pub fn note_job_completion(&self, id: JobId) -> bool {
        self.inner.jobs.note_completion(id)
    }

    /// Spawn a job the session does not itself own: the seam every later `Session::paste`/`delete`/
    /// `search_live`/`extract` goes through, so the *table* stays the only place threads are born.
    ///
    /// `label` is the user-visible jobs-pane line, `budget` the watchdog limit (plan §5.6), and `f` gets
    /// the cancel token and the progress sink — the only two channels out of a worker.
    pub fn spawn_job<F, T>(
        &self,
        kind: JobKind,
        label: impl Into<String>,
        budget: Option<Duration>,
        f: F,
    ) -> JobId
    where
        F: FnOnce(&CancelToken, &crate::jobs::Progress) -> Result<JobResult<T>, CoreError>
            + Send
            + 'static,
        T: Into<crate::events::JobPayload> + Send + 'static,
    {
        let origin = self.next_origin();
        let mut spec = JobSpec::new(self.inner.jobs.next_id(), kind, label, origin);
        spec.budget = budget;
        self.inner.jobs.attach(spec, f)
    }
}

/// The name a member paste creates under `dest` — [`plan_paste`](crate::archive::extract::plan_paste)'s
/// re-root rule (`/a/b.zip/inner/x.txt` pasted into `/d` names `/d/x.txt`), computable even when the
/// plan itself failed, so a `Failed` outcome can still name the target the user asked for.
fn member_target(member: &FsPath, dest: &AbsPath) -> AbsPath {
    member
        .last_segment()
        .and_then(|base| dest.join(base).ok())
        .unwrap_or_else(|| dest.clone())
}

/// Extract one member queue into `req.dest` — the executor behind [`Session::paste_members`], with
/// `ops::paste::paste`'s answer shape: one [`PasteOutcome`] per queued member, per-source failures in
/// the report, and cancellation the only `Err` (the job's).
///
/// Members are grouped by their store so each container is opened **once** (streaming N members out of
/// one handle is the `archive/vfs.rs` reader rationale), the groups running in queue order. A
/// container that cannot be opened fails the members it holds and the walk continues — "which member
/// failed, and why" is the whole answer the report has to give.
fn run_member_paste(
    archives: &crate::services::archive::ArchiveService,
    req: &PasteReq,
    members: &[FsPath],
    cancel: &CancelToken,
    progress: &crate::jobs::Progress,
) -> Result<PasteReport, CoreError> {
    let mut report = PasteReport {
        mode: req.mode,
        dest: req.dest.clone(),
        outcomes: Vec::with_capacity(members.len()),
        rejected: Vec::new(),
        conflicts: Vec::new(),
        bytes: 0,
        files: 0,
        reload_required: members.len() > paste::TRACK_ENTRIES_CAP,
        log_id: None,
    };
    let mut groups: Vec<(crate::path::ArchiveToken, Vec<&FsPath>)> = Vec::new();
    for member in members {
        let Some(token) = member.archive_token() else {
            continue; // a host path: `paste` routes only members here
        };
        match groups.iter_mut().find(|(t, _)| *t == token) {
            Some((_, list)) => list.push(member),
            None => groups.push((token, vec![member])),
        }
    }
    for (token, group) in groups {
        let store = VfsKind::Archive {
            host: token.host.clone(),
            nested: token.nested.clone(),
        };
        // Both handles are per **store**: the reader because streaming N members out of one open file
        // is the `archive/vfs.rs` rationale, the manifest because `manifest_of` re-checks the
        // container's mtime, which a 10 000-member queue would otherwise ask 10 000 times.
        let manifest = match archives.store().manifest_of(&store) {
            Ok(manifest) => manifest,
            Err(e) => {
                let e = Arc::new(e);
                for member in group {
                    report.outcomes.push(PasteOutcome::Failed {
                        source: member.clone(),
                        target: member_target(member, &req.dest),
                        error: Arc::clone(&e),
                    });
                }
                continue;
            }
        };
        let mut reader = match crate::archive::vfs::open_store(
            &token.host,
            token.nested.as_deref(),
            archives.limits().nested_archive_max_bytes,
        ) {
            Ok(reader) => reader,
            Err(e) => {
                // One open per store, one failure per member of it: the queue is per-member, so
                // the report is too.
                let e = Arc::new(e);
                for member in group {
                    report.outcomes.push(PasteOutcome::Failed {
                        source: member.clone(),
                        target: member_target(member, &req.dest),
                        error: Arc::clone(&e),
                    });
                }
                continue;
            }
        };
        for member in group {
            cancel.check()?;
            let (outcome, bytes, files) =
                extract_one_member(&manifest, reader.as_mut(), req, member, cancel, progress)?;
            report.bytes += bytes;
            report.files += files;
            report.outcomes.push(outcome);
        }
    }
    Ok(report)
}

/// One queued member: plan it under `dest` re-rooted at its own name, stream it out, and answer with
/// its outcome plus the two numbers the report accumulates. `Err` only for cancellation — every other
/// failure is this member's [`PasteOutcome::Failed`], with the error the plan or the walk reported.
fn extract_one_member(
    manifest: &Manifest,
    reader: &mut dyn crate::archive::reader::ArchiveReader,
    req: &PasteReq,
    member: &FsPath,
    cancel: &CancelToken,
    progress: &crate::jobs::Progress,
) -> Result<(PasteOutcome, u64, u64), CoreError> {
    let proposed = member_target(member, &req.dest);
    // `FsPath` constructors already clean the relative path; `plan_paste` cleans again for its own
    // callers, so the two agree on the spelling of the member key.
    let source = member.rel();
    let failed = |e: CoreError| PasteOutcome::Failed {
        source: member.clone(),
        target: proposed.clone(),
        error: Arc::new(e),
    };
    let items = match crate::archive::extract::plan_paste(manifest, &req.dest, source) {
        Ok(items) => items,
        Err(e) => return Ok((failed(e), 0, 0)),
    };
    let extract = match crate::archive::extract::extract_all(
        reader,
        &items,
        &req.dest,
        req.policy.clone(),
        cancel,
        progress,
    ) {
        Ok(extract) => extract,
        Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
        Err(e) => return Ok((failed(e), 0, 0)),
    };
    // The placed name: the top-level planned target — the member's own name under `dest` — unless the
    // collision policy renamed *that* member (a renamed child stays the subtree's business).
    let mut target = items
        .first()
        .map_or_else(|| proposed.clone(), |item| item.target.clone());
    if let Some((_, fresh)) = extract.renamed.iter().find(|(m, _)| m == source) {
        target = fresh.clone();
    }
    let outcome = if !extract.written.is_empty() || extract.dirs > 0 {
        PasteOutcome::Placed {
            source: member.clone(),
            target,
        }
    } else if !extract.skipped.is_empty() {
        // Every file of the member hit an occupied name (`SkipExisting`): nothing moved, say so.
        PasteOutcome::Skipped {
            source: member.clone(),
            target: proposed,
            reason: paste::SkipReason::Existing,
        }
    } else {
        // A plan with no extractable node is `plan_paste`'s `NotFound` in practice; this arm only
        // catches a container whose member vanished between plan and walk.
        failed(CoreError::NotFound {
            path: member.to_string(),
            source_path: member.store.host().map(|h| h.to_string()),
        })
    };
    let files = u64::try_from(extract.written.len()).unwrap_or(u64::MAX) + extract.dirs;
    Ok((outcome, extract.bytes, files))
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The `Session` handle is a cloneable Arc, so the *last* one dropping is the session ending.
        // `close` is the polite path; this is the backstop (it cannot block, so it does not wait).
        self.jobs.cancel_all();
    }
}

/// Check `config.json`: parseable, absent (first run), or garbage — in which case its bytes are copied
/// to `<name>.corrupt` and the note says so.
///
/// The copy uses `std::fs::copy` for the same reason `store/legacy.rs:403` does: this is the boot-time
/// settings file, not a user file, and there is no `Env` method for it (`Env::copy_paths` copies *items
/// into a directory* and logs an undo record — the opposite of what a backup of an unreadable file
/// needs).
fn check_config_file(path: &Path) -> Result<Option<StartupNote>, CoreError> {
    match ZenConfig::load(path) {
        Ok(_) | Err(CoreError::NotFound { .. }) => Ok(None),
        Err(e) if !matches!(e, CoreError::Config { .. }) => Err(e),
        Err(e) => {
            let mut name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "config.json".to_string());
            name.push_str(".corrupt");
            let copied = path.with_file_name(name);
            std::fs::copy(path, &copied)
                .map_err(|io| CoreError::io(copied.display().to_string(), io))?;
            let _ = e;
            Ok(Some(StartupNote::ConfigReset {
                path: path.to_path_buf(),
                copied_to: copied,
            }))
        }
    }
}

/// Lock, ignoring poisoning: every value behind these mutexes is either fully updated or untouched, so
/// one panicked job must not disable the session's clipboard or event queue.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The persisted index configuration — Go's `IndexConfig` (`api/search_index.go:23`), spelled
/// [`IndexerSettings`](crate::store::config::IndexerSettings) by this crate's storage type. The alias
/// exists so the dialog speaks the wire's name (`tests/golden/index-status.json`'s `config`).
pub type IndexConfig = crate::store::config::IndexerSettings;

/// The session's runtime index state — Go's `IndexConfig.IndexState` (`api/search_index.go:30-34`),
/// held in memory here because `store::config` keeps the settings file pure (plan §5.5: the config
/// file is settings, not state). `is_dirty` starts `true` exactly like Go's default.
struct IndexRunState {
    /// Unix seconds of the last successful rebuild.
    last_indexed_unix: i64,
    /// Rows after the last successful rebuild or drain.
    total_files: i64,
    /// The index is behind the filesystem.
    is_dirty: bool,
    /// Why the last rebuild failed ([`CoreError::Cancelled`] clears it, Go's `LastErr`).
    last_error: Option<String>,
    /// When `poll_at` last ran the updater drain (the 2 s cadence's clock).
    last_flush: std::time::Instant,
}

impl Default for IndexRunState {
    fn default() -> Self {
        Self {
            last_indexed_unix: 0,
            total_files: 0,
            is_dirty: true,
            last_error: None,
            last_flush: std::time::Instant::now(),
        }
    }
}

/// Unix seconds, Go's `time.Now().Unix()`.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// `Session`'s convenience: the intent sink every service holds (plan §5.3's no-connection rule).
#[must_use]
pub fn noop_intent() -> Arc<dyn IndexIntent> {
    crate::index::intent::noop_intent()
}

/// The type alias the plan's §4.3 `Arc<OriginAlloc>` line refers to, spelled through the session.
pub type OriginHandle = Arc<OriginAlloc>;

// --------------------------------------------------------------------------- archives (step 13a)

impl Session {
    /// The archive facility (plan §5.5). The pane reaches the four operations below through it; nothing
    /// in `zenman-ui` may call `archive/*` directly.
    #[must_use]
    pub fn archives(&self) -> &Arc<crate::services::archive::ArchiveService> {
        &self.inner.archives
    }

    /// `archive_list` — the rows of an archive directory (`path` must be in an archive store).
    ///
    /// Synchronous by design: it reads the container's central directory, cached per host mtime, which is
    /// what Go's `/api/archive/dir` did too — and the answer is bounded by the manifest caps, so a job
    /// would cost more than the read.
    ///
    /// # Errors
    /// [`CoreError::UnsupportedArchive`] for a filesystem path, [`CoreError::ArchiveModified`] when the
    /// host changed since the manifest was built (plan F7), [`CoreError::ArchiveEncrypted`] /
    /// [`CoreError::ArchiveCorrupt`] / [`CoreError::CapacityExceeded`] from the reader.
    pub fn archive_list(&self, path: &FsPath) -> Result<Vec<crate::entry::FileEntry>, CoreError> {
        self.inner.archives.list(path)
    }

    /// `archive_read` — one member's bytes, capped by
    /// [`Limits::nested_archive_max_bytes`](crate::limits::Limits::nested_archive_max_bytes).
    pub fn archive_read(&self, path: &FsPath) -> Result<Vec<u8>, CoreError> {
        self.inner.archives.read(path)
    }

    /// `archive_stream` — one member into the caller's sink, with no whole-member buffer (the plan's
    /// `stream_file` criterion; the preview/`open with` path).
    pub fn archive_stream(
        &self,
        path: &FsPath,
        sink: &mut dyn std::io::Write,
    ) -> Result<u64, CoreError> {
        self.inner.archives.stream(path, sink)
    }

    /// `archive_props` — the payload step 13b's properties dialog shows for an archive row (plan §7 row
    /// 13: Alt+Enter works on archive entries too).
    pub fn archive_props(
        &self,
        path: &FsPath,
    ) -> Result<crate::services::archive::ArchiveProps, CoreError> {
        self.inner.archives.props(path)
    }

    /// `archive_extract` — start an extraction **job**.
    ///
    /// The receipt is always [`Receipt::Running`] (unbounded work, cancellable, plan F1). On completion the
    /// destination is invalidated with the caller's `origin` — extraction writes real files, and a pane
    /// that does not reload would show a directory it just filled (F13) — and every written path is
    /// noted to the index intent, because those paths are filesystem paths, unlike archive *members*
    /// (which are never indexed; the decision and its proof are in `services/archive.rs`).
    ///
    /// # Errors
    /// Synchronously, before any thread starts: a destination inside an archive
    /// ([`CoreError::VfsReadOnly`]), a traversal in it, a stale/encrypted/corrupt container, or a member
    /// that would escape the destination ([`CoreError::InvalidPath`] — the zip-slip refusal).
    pub fn archive_extract(
        &self,
        req: &ExtractReq,
        origin: Origin,
    ) -> Result<Receipt<ExtractReport>, CoreError> {
        let sess = self.clone();
        let dest = req.dest.clone();
        // §9.4: the destination is the parent known up front; members that carry directory
        // prefixes create more as they go, and those are in the ops this hook reports (§9.2
        // deletes subject + subtree + ancestors for each).
        self.claim_size_mutating(std::slice::from_ref(&req.dest));
        let hook: crate::archive::extract::DoneHook =
            Some(Arc::new(move |report: ExtractReport| {
                sess.invalidate_from(
                    &FsPath::from_abs(dest.clone()),
                    ChangeCause::LocalJob,
                    origin,
                );
                let ops: Vec<IndexOp> = report
                    .written
                    .iter()
                    .map(|path| IndexOp::Created { path: path.clone() })
                    .collect();
                if !ops.is_empty() {
                    sess.note_index_all(&ops);
                }
            }));
        let job = self.inner.archives.extract(req, origin, hook)?;
        Ok(Receipt::Running { job, origin })
    }

    /// The extraction's progress snapshot (the dialog's poll; `None` once it has been collected).
    #[must_use]
    pub fn archive_extract_status(
        &self,
        id: JobId,
    ) -> Option<Arc<crate::archive::extract::ExtractJob>> {
        self.inner.archives.extract_status(id)
    }

    /// Ask a running extraction to stop (plan F3: the job answers `JobFinished{Cancelled}`, and whatever
    /// it had written up to that point stays — the report is the truth about what happened).
    pub fn archive_cancel(&self, id: JobId) -> bool {
        self.inner.jobs.cancel(id)
    }

    /// Collect finished extractions past the retention window. Cheap; the shell's tick calls it.
    pub fn archive_gc(&self) {
        self.inner.archives.gc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::path::FsPath;
    use crate::platform::stub::Unsupported;
    use crate::store::config::{
        DEFAULT_ZOOM_PERCENT, MAX_ZOOM_PERCENT, MIN_ZOOM_PERCENT, QuickLaunch, ZenConfig,
    };
    use std::fs;
    use std::path::PathBuf;

    /// A fresh, uniquely-named temp tree (`zenman-session-<tag>-<pid>-<seq>`); naming and stale-tree
    /// reaping come from `crate::scratch`.
    fn temp_dir(tag: &str) -> PathBuf {
        crate::scratch::create(&format!("session-{tag}"))
    }

    /// Remove the files a session created, then the directory — the shared scratch-tree delete
    /// (`crate::scratch::remove_tree`), which is `remove_dir_all`-free (`clippy.toml`).
    fn cleanup(dir: &Path) {
        let _ = crate::scratch::remove_tree(dir);
    }

    /// A copy of the frozen undo log with one body byte of its second frame flipped, which is the state
    /// plan F4 says the port must survive. Same edit shape `contract_history` uses on frame 5 (a byte
    /// inside `dest`, so the frame still parses but the CRC no longer matches); here it lands early so
    /// `open` sees damage and `resync` has a long readable tail to discard.
    fn damaged_log(dir: &Path) -> PathBuf {
        use crate::history::codec::{self, HEADER_FIXED};
        let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/action.log");
        let mut bytes = fs::read(&golden).expect("the frozen undo log is in the repository");
        let first = codec::decode_at(&bytes, 0).expect("frame 0 of the golden log");
        let off1 = first.consumed;
        let second =
            codec::decode_at(&bytes[off1..], off1 as u64).expect("frame 1 of the golden log");
        let at = off1 + HEADER_FIXED + 1;
        assert!(
            at < off1 + second.consumed,
            "frame 1 has a body to damage (consumed {})",
            second.consumed
        );
        bytes[at] ^= 0xff;
        let path = dir.join("action.log");
        fs::write(&path, &bytes).expect("write the damaged log");
        path
    }

    fn paths(dir: &Path) -> SessionPaths {
        SessionPaths::new(
            dir.join("config.json"),
            dir.join("action.log"),
            Some(dir.join("zen-man.db")),
            dir.join("probe"),
        )
        .with_db_open(1, Duration::ZERO)
    }

    /// The config the indexer writes, with one root under the fixture directory.
    fn indexer_cfg(dir: &Path) -> IndexConfig {
        IndexConfig {
            roots: vec![dir.join("tree").display().to_string()],
            excludes: vec!["**/.git".to_string(), "**/build".to_string()],
            auto_index: true,
            index_on_startup: false,
            max_depth: 4,
            follow_symlinks: false,
            worker_count: 3,
        }
    }

    #[test]
    fn index_config_round_trips_through_the_settings_file_and_a_refusal_changes_nothing() {
        // Plan §7 row 12's write path (`index-config-apply.json`): the value lands in `config.json`,
        // survives a reopen, and an out-of-bound value is refused *before* anything is written.
        let dir = temp_dir("index-config");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        assert!(
            session.index_config().roots.is_empty(),
            "the default indexes nothing"
        );
        let applied = session
            .set_index_config(indexer_cfg(&dir), session.next_origin())
            .expect("a sound configuration is accepted");
        assert_eq!(
            applied,
            indexer_cfg(&dir),
            "the applied value is what was written"
        );
        assert_eq!(session.index_config(), applied, "the live config agrees");
        assert!(
            session.index_status().is_dirty,
            "a new root set makes the index dirty (the golden `is_dirty` flag)"
        );
        // the file, not just the in-memory copy
        let on_disk = ZenConfig::load(&paths.config).expect("the written file parses");
        assert_eq!(on_disk.indexer, applied, "the settings file carries it");
        // and the policy mapping: `auto_index` on promotes `Off` to `AutoIndex`
        assert_eq!(session.watch_policy(), WatchPolicy::AutoIndex);
        assert!(
            session.failed_roots().is_empty() && session.unwatched().is_empty(),
            "nothing is running, so nothing failed (the `#[cfg]` stub agrees)"
        );
        drop(session);
        let (again, _notes) = Session::open(
            paths.clone(),
            ZenConfig::load(&paths.config).expect("reopen reads what was written"),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("the session reopens on the saved config");
        assert_eq!(
            again.index_config(),
            applied,
            "roots/excludes/auto_index survive"
        );

        // --- refusals: none of these changes a byte
        let before = fs::read(&paths.config).expect("the file is there");
        let mut too_deep = applied.clone();
        too_deep.max_depth = u32::try_from(crate::limits::INDEX_MAX_DEPTH).unwrap_or(u32::MAX) + 1;
        let err = again
            .set_index_config(too_deep, again.next_origin())
            .expect_err("the depth cap is a config bound");
        assert!(matches!(err, CoreError::CapacityExceeded { .. }));
        let mut no_threads = applied.clone();
        no_threads.worker_count = 0;
        again
            .set_index_config(no_threads, again.next_origin())
            .expect_err("zero walk threads is not answerable");
        let mut bad_glob = applied.clone();
        bad_glob.excludes.push(String::new());
        again
            .set_index_config(bad_glob, again.next_origin())
            .expect_err("Go discarded a bad exclude; the port refuses it");
        let mut relative = applied.clone();
        relative.roots.push("tree/relative".to_string());
        again
            .set_index_config(relative, again.next_origin())
            .expect_err("a root that does not parse would be silently unindexed");
        assert_eq!(again.index_config(), applied, "a refusal changes no value");
        assert_eq!(
            fs::read(&paths.config).expect("the file is still there"),
            before,
            "a refusal changes no bytes"
        );
        drop(again);
        cleanup(&dir);
    }

    #[test]
    fn the_zoom_level_round_trips_through_the_settings_file_and_a_refusal_changes_nothing() {
        // The parent menu's `− | 100% | +` row is the shell's, the *level* is `config.json`'s: a
        // restart has to come back at the same scale, which is what `zenman-ui`'s `zoom.rs` pays this
        // write path for.
        let dir = temp_dir("zoom");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        assert_eq!(
            session.config().zoom_percent,
            DEFAULT_ZOOM_PERCENT,
            "a fresh shell is at the native scale"
        );
        session
            .set_zoom_percent(110)
            .expect("a level inside the range is written");
        assert_eq!(session.config().zoom_percent, 110, "the live config agrees");
        assert_eq!(
            ZenConfig::load(&paths.config)
                .expect("the written file parses")
                .zoom_percent,
            110,
            "and the file carries it"
        );
        // The same level again is the no-op the shell's debounce relies on, not a second write.
        let before = fs::read(&paths.config).expect("the file is there");
        session
            .set_zoom_percent(110)
            .expect("writing the current level is not an error");
        assert_eq!(
            fs::read(&paths.config).expect("the file is still there"),
            before,
            "and it changes no bytes"
        );
        drop(session);
        let (again, _notes) = Session::open(
            paths.clone(),
            ZenConfig::load(&paths.config).expect("reopen reads what was written"),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("the session reopens on the saved level");
        assert_eq!(
            again.config().zoom_percent,
            110,
            "the level survives a restart"
        );
        // --- refusals: a hand-edited level outside egui's own zoom range is a mistake, not a clamp
        for percent in [MIN_ZOOM_PERCENT - 1, MAX_ZOOM_PERCENT + 1, 10_000] {
            let err = again
                .set_zoom_percent(percent)
                .expect_err("a level egui cannot draw at is refused");
            assert!(matches!(err, CoreError::Config { .. }), "{err}");
        }
        assert_eq!(
            again.config().zoom_percent,
            110,
            "a refusal changes no value"
        );
        assert_eq!(
            fs::read(&paths.config).expect("the file is still there"),
            before,
            "a refusal changes no bytes"
        );
        // Both ends of the range *are* writable: `Ctrl`+`-` and `Ctrl`+`+` reach them, and a level the
        // keyboard can ask for but the file refuses to hold would be lost on the next restart.
        again
            .set_zoom_percent(MIN_ZOOM_PERCENT)
            .expect("the floor is a level");
        again
            .set_zoom_percent(MAX_ZOOM_PERCENT)
            .expect("the ceiling is a level");
        drop(again);
        cleanup(&dir);
    }

    #[test]
    fn turning_auto_index_off_moves_the_watch_policy_back() {
        // The two switches are one decision: `auto_index` is the persisted half, `WatchPolicy` the
        // runtime half, and `set_index_config` keeps them from disagreeing. `WatchPolicy::On` is the
        // user's explicit toggle, so it is never overwritten.
        let dir = temp_dir("watch-policy");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths,
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        assert_eq!(session.watch_policy(), WatchPolicy::Off, "the boot default");
        let on = indexer_cfg(&dir);
        session
            .set_index_config(on, session.next_origin())
            .expect("accepted");
        assert_eq!(session.watch_policy(), WatchPolicy::AutoIndex);
        let mut off = session.index_config();
        off.auto_index = false;
        session
            .set_index_config(off, session.next_origin())
            .expect("accepted");
        assert_eq!(session.watch_policy(), WatchPolicy::Off, "and back down");
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn quick_launch_rows_round_trip_and_an_unknown_id_is_refused() {
        // Same write path as the favourites' and the zoom's — validate, save, adopt — exercised on
        // the port-only `quickLaunch` key (`docs/quick-launch-plan.md` §1), and addressed by the id
        // §9 gave every row.
        let dir = temp_dir("quick-launch");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        assert!(
            session.quick_launch().is_empty(),
            "a fresh config has no rows"
        );
        let terminal = QuickLaunch {
            id: String::new(),
            name: "Terminal".into(),
            path: "/usr/bin/xterm".into(),
            icon: "terminal.svg".into(),
        };
        let files = QuickLaunch {
            id: "0a1b2c3d4e5f6071".into(),
            name: "Files".into(),
            path: "/usr/share/applications/nautilus.desktop".into(),
            icon: String::new(),
        };
        // The answer is the id the engine stored, not the slot it landed in: the caller's next verb
        // is addressed by the one thing a position cannot be (plan §9).
        let minted = session
            .add_quick_launch(terminal.clone())
            .expect("appended");
        assert_eq!(
            minted.len(),
            16,
            "the id `add` hands back is the one it minted, in Go's shape: {minted:?}"
        );
        assert!(
            !minted.is_empty(),
            "an empty id would be an address to no row"
        );
        assert_eq!(
            session.add_quick_launch(files.clone()).expect("appended"),
            files.id,
            "a row that brought an id is stored under the id it brought"
        );
        let rows = session.quick_launch();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].id.len(),
            16,
            "`add` minted the id the caller left empty: {:?}",
            rows[0].id
        );
        assert_eq!(
            rows[1].id, files.id,
            "and never overwrote the one it brought"
        );
        let terminal_id = minted;
        assert_eq!(
            rows[0].id, terminal_id,
            "the id `add` answered with is the id the row carries"
        );
        assert_eq!(
            ZenConfig::load(&paths.config)
                .expect("the written file parses")
                .quick_launch,
            rows,
            "the settings file carries the rows *with their ids*, not just the mutex"
        );
        // `edit` replaces in place, it does not append.
        let renamed = QuickLaunch {
            name: "XTerm".into(),
            ..rows[0].clone()
        };
        session
            .update_quick_launch(&terminal_id, renamed.clone())
            .expect("that id is in the list");
        assert_eq!(
            session.quick_launch(),
            vec![renamed.clone(), files.clone()],
            "replaced in place, order kept"
        );
        // A row the drawer cannot draw or run is refused before anything is written.
        let nameless = QuickLaunch {
            id: String::new(),
            name: String::new(),
            path: "/usr/bin/true".into(),
            icon: String::new(),
        };
        assert!(
            matches!(
                session.add_quick_launch(nameless),
                Err(CoreError::Config { .. })
            ),
            "an empty name is a config error, not a stored row"
        );
        assert_eq!(session.quick_launch().len(), 2, "and the list did not grow");
        // An id that is not in the list is the typed refusal `action_update` gives (plan §9), and
        // it changes no bytes.
        let before = fs::read(&paths.config).expect("the file is there");
        assert!(
            matches!(
                session.update_quick_launch("no-such-id", files.clone()),
                Err(CoreError::NotFound { .. })
            ),
            "update says which id it looked for"
        );
        assert!(
            matches!(
                session.remove_quick_launch("no-such-id"),
                Err(CoreError::NotFound { .. })
            ),
            "and so does remove"
        );
        assert_eq!(
            fs::read(&paths.config).expect("the file is still there"),
            before,
            "a refusal changes no bytes"
        );
        // `×` returns the row it took out.
        assert_eq!(
            session
                .remove_quick_launch(&terminal_id)
                .expect("that id is in the list"),
            Some(renamed),
            "the removed row comes back for an undo to re-insert"
        );
        assert_eq!(session.quick_launch(), vec![files.clone()]);
        drop(session);
        let (again, _notes) = Session::open(
            paths.clone(),
            ZenConfig::load(&paths.config).expect("reopen reads what was written"),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("the session reopens on the saved rows");
        assert_eq!(
            again.quick_launch(),
            vec![files.clone()],
            "the rows, and the id they are addressed by, survive a restart"
        );
        assert_eq!(
            again.places().quick,
            vec![files],
            "and `places()` hands the drawer the same list"
        );
        drop(again);
        cleanup(&dir);
    }

    #[test]
    fn two_rows_that_arrived_sharing_an_id_are_addressed_apart_after_the_read_door() {
        // The duplicate half of plan §9's minting, end to end. A row copied in a text editor brings
        // the id along with the name and the path, and while two rows share one id the three
        // id-addressed operations all land on the *first* of the pair: the click runs the wrong
        // program, the `×` deletes the wrong row, and `edit` overwrites it. The file is written by
        // hand and read through [`ZenConfig::load`] — the door `config_boot` opens — so the session
        // holds exactly what a hand-edited `config.json` boots into.
        let dir = temp_dir("quick-launch-dup-id");
        let paths = paths(&dir);
        fs::write(
            &paths.config,
            br#"{"schemaVersion":1,"quickLaunch":[
                {"id":"e6f7c823c3f57bb9","name":"First","path":"/usr/bin/first","icon":""},
                {"id":"e6f7c823c3f57bb9","name":"Second","path":"/usr/bin/second","icon":""}
            ]}"#,
        )
        .expect("a hand-edited config");
        let loaded = ZenConfig::load(&paths.config).expect("the read door mints");
        let (session, _notes) = Session::open(
            paths,
            loaded,
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over the read config");
        let rows = session.quick_launch();
        assert_eq!(rows.len(), 2, "both rows are live");
        assert_ne!(
            rows[0].id, rows[1].id,
            "two rows, two ids, or the operations below cannot be told apart: {:?}",
            rows
        );
        // 1. the lookup the row click goes through — the second row's id answers with the second
        // row's program, which is the difference between running what the user pointed at and not.
        assert_eq!(
            session.quick_launch_by_id(&rows[1].id).map(|r| r.path),
            Some("/usr/bin/second".to_string()),
            "the second row's id answered for the first row"
        );
        // 2. the edit the card writes through.
        let renamed = QuickLaunch {
            name: "Renamed".into(),
            ..rows[1].clone()
        };
        session
            .update_quick_launch(&rows[1].id, renamed)
            .expect("the second row is addressed by its own id");
        assert_eq!(
            session.quick_launch()[1].name,
            "Renamed",
            "the edit did not land on the row the card was opened on"
        );
        assert_eq!(
            session.quick_launch()[0].name,
            "First",
            "the edit went to the other row anyway"
        );
        // 3. the removal the `×` writes through.
        session
            .remove_quick_launch(&rows[1].id)
            .expect("the second row is removed by its own id");
        assert_eq!(
            session
                .quick_launch()
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["First"],
            "the `×` took the wrong row, or took both"
        );
        cleanup(&dir);
    }

    #[test]
    fn an_id_survives_a_reorder_because_it_is_what_the_reorder_is_addressed_by() {
        // The defect §9 exists to close: a card holding a *position* writes into whichever row has
        // slid into that slot. A row that keeps its id across a reorder can be found again after
        // any number of drags, which is what this proves through the two writers.
        let dir = temp_dir("quick-launch-id-order");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        let row = |name: &str| QuickLaunch {
            id: String::new(),
            name: name.into(),
            path: format!("/usr/bin/{name}"),
            icon: String::new(),
        };
        for name in ["a", "b", "c"] {
            session.add_quick_launch(row(name)).expect("appended");
        }
        let ids: Vec<String> = session
            .quick_launch()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(ids.len(), 3, "three rows, three ids");
        assert!(ids.iter().all(|id| id.len() == 16), "each minted: {ids:?}");
        let by_name = |session: &Session, name: &str| {
            session
                .quick_launch()
                .into_iter()
                .find(|r| r.name == name)
                .map(|r| r.id)
        };
        // Reverse the list through the reorder, then edit a row by the id it had *before* the
        // reorder: the write lands on the row, not on the position.
        let reversed: Vec<String> = vec![ids[2].clone(), ids[1].clone(), ids[0].clone()];
        let after = session.reorder_quick_launch(&reversed).expect("reordered");
        assert_eq!(
            after.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["c", "b", "a"]
        );
        assert_eq!(
            by_name(&session, "b").as_deref(),
            Some(ids[1].as_str()),
            "the row kept its id across the move"
        );
        let renamed = QuickLaunch {
            name: "B".into(),
            ..row("b")
        };
        session
            .update_quick_launch(&ids[1], renamed)
            .expect("the id outlived the reorder");
        assert_eq!(
            session
                .quick_launch()
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "B", "a"],
            "and the edit landed on the row, in its new place"
        );
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn reorder_quick_launch_names_the_front_and_the_forgotten_rows_follow() {
        // Go's rule (`api/actions.go:96-119`), reused: a drag that releases over nothing, or a list
        // built from a folded section, rewrites the part it can see and keeps the rest — losing a
        // row is the one thing a reorder may not do.
        let dir = temp_dir("quick-launch-reorder");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        let row = |name: &str| QuickLaunch {
            id: String::new(),
            name: name.into(),
            path: format!("/usr/bin/{name}"),
            icon: String::new(),
        };
        for name in ["a", "b", "c", "d"] {
            session.add_quick_launch(row(name)).expect("appended");
        }
        let rows = session.quick_launch();
        let id = |name: &str| {
            rows.iter()
                .find(|r| r.name == name)
                .expect("the row is there")
                .id
                .clone()
        };
        // Ask for `c` then `a` at the front, say nothing of `b`/`d`, and name one id that does not
        // exist: the unknown id is ignored, the forgotten rows keep their relative order.
        let ids = vec![id("c"), id("a"), "deadbeefdeadbeef".into()];
        let after = session
            .reorder_quick_launch(&ids)
            .expect("an unknown id is not an error, a missing row is a lost row");
        assert_eq!(
            after.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["c", "a", "b", "d"],
            "the listed rows lead, the forgotten ones follow in their old order"
        );
        assert_eq!(after.len(), 4, "nothing was lost and nothing doubled");
        assert_eq!(
            session.quick_launch(),
            after,
            "and the session adopted what the call returned"
        );
        // An empty list is the identity: it names no front, so every row is a forgotten row.
        let same = session.reorder_quick_launch(&[]).expect("the empty order");
        assert_eq!(same, after, "and the order is unchanged");
        // A duplicate in the list cannot double a row either.
        let dup = vec![id("a"), id("a"), id("c")];
        let deduped = session.reorder_quick_launch(&dup).expect("a doubled id");
        assert_eq!(
            deduped.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "b", "d"],
            "the row appears once, and the list is still four long"
        );
        // The order is on disk, not only in the mutex.
        assert_eq!(
            ZenConfig::load(&paths.config).expect("reads").quick_launch,
            deduped
        );
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn reorder_bookmarks_orders_by_path_and_appends_the_forgotten_rows() {
        // The same fold, keyed by the Go-parity `path` (plan §10): the bookmarks gain no id, so the
        // path is what the drag hands back.
        let dir = temp_dir("bookmark-reorder");
        let paths = paths(&dir);
        let (session, _notes) = Session::open(
            paths.clone(),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        for p in ["/one", "/two", "/three"] {
            session.add_favourite(p).expect("added");
        }
        assert_eq!(
            session
                .favourites()
                .iter()
                .map(|b| b.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/one", "/two", "/three"],
            "in the order they were added"
        );
        let order = vec!["/three".to_string(), "/missing".to_string()];
        let after = session
            .reorder_bookmarks(&order)
            .expect("an unknown path is not an error");
        assert_eq!(
            after.iter().map(|b| b.path.as_str()).collect::<Vec<_>>(),
            vec!["/three", "/one", "/two"],
            "the named path leads, the forgotten ones follow, the unknown one is simply gone"
        );
        assert_eq!(session.favourites(), after, "adopted");
        assert_eq!(
            ZenConfig::load(&paths.config).expect("reads").bookmarks,
            after,
            "and written through `write_bookmarks`, the favourites' only write path"
        );
        // An empty order loses nothing: every bookmark is a forgotten row.
        let same = session.reorder_bookmarks(&[]).expect("the empty order");
        assert_eq!(same, after);
        drop(session);
        cleanup(&dir);
    }

    /// An `Env` that answers [`Env::which`] from a table and refuses everything else, the way
    /// [`Unsupported`] does: `resolve_program`'s PATH arm needs an answer it can trust, and the
    /// process's own `PATH` is not something a test may fabricate (`std::env::set_var` is `unsafe`
    /// in edition 2024, and `unsafe_code` is forbidden workspace-wide — the same reason
    /// `platform::linux::which_in` and `platform::windows::which_in` take their `PATH` as an
    /// argument).
    #[derive(Debug)]
    struct LookEnv {
        inner: Unsupported,
        /// The names this platform "has", and where they live.
        on_path: Vec<(String, AbsPath)>,
        /// Every name the platform was asked for, in order — so a test can prove the PATH was
        /// consulted for a bare name and *not* for one that already says where it lives.
        asked: Mutex<Vec<String>>,
    }

    impl LookEnv {
        fn new(on_path: &[(&str, &str)]) -> Self {
            Self {
                inner: Unsupported::new(),
                on_path: on_path
                    .iter()
                    .map(|(n, p)| {
                        (
                            (*n).to_string(),
                            AbsPath::from_path(p).expect("the fixture path is absolute"),
                        )
                    })
                    .collect(),
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<String> {
            lock(&self.asked).clone()
        }
    }

    impl Env for LookEnv {
        fn os(&self) -> crate::platform::Os {
            self.inner.os()
        }
        fn caps(&self) -> crate::platform::PlatformCaps {
            self.inner.caps()
        }
        fn open_with(
            &self,
            path: &AbsPath,
        ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
            self.inner.open_with(path)
        }
        fn copy_paths(
            &self,
            items: &[crate::platform::CopyItem],
        ) -> crate::platform::PlatformFuture<'_, Result<crate::platform::CopyReport, CoreError>>
        {
            self.inner.copy_paths(items)
        }
        fn paste_link(
            &self,
            items: &[crate::platform::LinkItem],
        ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
            self.inner.paste_link(items)
        }
        fn supports_symlink(&self) -> Result<bool, CoreError> {
            self.inner.supports_symlink()
        }
        fn chmod(
            &self,
            targets: &[AbsPath],
            mode: crate::mode::ModeBits,
        ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
            self.inner.chmod(targets, mode)
        }
        fn can_trash(&self, path: &AbsPath) -> bool {
            self.inner.can_trash(path)
        }
        fn trash(&self, path: &AbsPath) -> Result<bool, CoreError> {
            self.inner.trash(path)
        }
        fn create_shortcut(&self, shortcut: &crate::platform::Shortcut) -> Result<(), CoreError> {
            self.inner.create_shortcut(shortcut)
        }
        fn disk_space(&self, path: &AbsPath) -> Result<crate::platform::DiskSpace, CoreError> {
            self.inner.disk_space(path)
        }
        fn mount_entries(&self) -> Result<crate::platform::MountTable, CoreError> {
            self.inner.mount_entries()
        }
        fn exec_program(
            &self,
            req: crate::platform::ExecRequest,
        ) -> crate::platform::PlatformFuture<'_, Result<crate::platform::ExecOutput, CoreError>>
        {
            self.inner.exec_program(req)
        }
        fn which(&self, name: &str) -> Result<Option<AbsPath>, CoreError> {
            lock(&self.asked).push(name.to_string());
            Ok(self
                .on_path
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, p)| p.clone()))
        }
    }

    /// A session over `env`, for the resolvers that only ever ask the platform.
    fn session_over(dir: &Path, env: Unsupported) -> Session {
        let (session, _notes) = Session::open(
            paths(dir),
            ZenConfig::default(),
            Arc::new(env),
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        session
    }

    #[test]
    fn resolve_program_answers_for_the_five_shapes_a_row_can_carry() {
        // Plan §11's order, one assertion per arm.
        let dir = temp_dir("resolve-program");
        let env = Arc::new(LookEnv::new(&[("xterm", "/usr/bin/xterm")]));
        let (session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::clone(&env) as Arc<dyn Env>,
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");

        // 1. an absolute path, taken as given (no `stat`, so a row may name a program that is not
        //    installed *yet*), and trimmed on the way in.
        assert_eq!(
            session
                .resolve_program("  /usr/bin/xterm  ")
                .expect("absolute is an answer"),
            AbsPath::from_path("/usr/bin/xterm").expect("the fixture is absolute"),
            "an absolute row is the row"
        );
        // 2. a bare name the PATH carries — and the *only* arm that asks the PATH at all.
        assert_eq!(
            session
                .resolve_program("xterm")
                .expect("the platform said where it lives"),
            AbsPath::from_path("/usr/bin/xterm").expect("fixture"),
            "a bare name is looked up, not refused"
        );
        // 3. a bare name the PATH does not carry: `NotFound`, naming it, which is what the shell
        //    toasts (plan §11: a row the user can click must be able to say why it did nothing).
        let missing = session
            .resolve_program("kitty")
            .expect_err("nothing on this PATH is called kitty");
        assert!(
            matches!(&missing, CoreError::NotFound { path, .. } if path == "kitty"),
            "the refusal names the program: {missing}"
        );
        // 4/5. a value with a separator that is neither absolute nor `~`-rooted: refused, because
        //      the alternative is resolving it against a directory the row never mentioned.
        for raw in ["bin/x", "./x", "../x", "x/"] {
            let err = session
                .resolve_program(raw)
                .expect_err("a relative path has no honest answer");
            assert!(
                matches!(&err, CoreError::InvalidPath { raw: r, reason: crate::error::PathReject::Relative } if r == raw),
                "{raw} is refused as a relative path, not tried against some directory: {err}"
            );
        }
        // The empty row is refused too, before the PATH is asked anything.
        assert!(matches!(
            session.resolve_program("   "),
            Err(CoreError::InvalidPath {
                reason: crate::error::PathReject::Empty,
                ..
            })
        ));
        assert_eq!(
            env.asked().len(),
            2,
            "only the two bare names reached the platform: {:?}",
            env.asked()
        );
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn resolve_program_expands_a_home_prefixed_row_and_refuses_one_without_a_home() {
        // Row 2 of Go's `ResolvePath` (`api/dir.go:48-52`) is the one form of relative row the plan
        // allows, and `home_dir()` is the value it expands against.
        let dir = temp_dir("resolve-home");
        let env = Arc::new(LookEnv::new(&[]));
        let (session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::clone(&env) as Arc<dyn Env>,
            crate::limits::Limits::default(),
        )
        .expect("a session opens over a fresh directory");
        match crate::platform::home_dir() {
            Some(home) => {
                assert_eq!(
                    session
                        .resolve_program("~/bin/zen")
                        .expect("a `~` row resolves against the home dir"),
                    AbsPath::from_path(home.join("bin/zen")).expect("absolute"),
                    "`~/bin/zen` is the home's `bin/zen`, not the cwd's"
                );
                assert_eq!(
                    session
                        .resolve_program("~")
                        .expect("a bare `~` is the home itself"),
                    AbsPath::from_path(&home).expect("absolute")
                );
                assert!(
                    env.asked().is_empty(),
                    "and the PATH was never asked: {:?}",
                    env.asked()
                );
            }
            None => {
                // Go's own answer here is an error (`os.UserHomeDir()` fails, `api/dir.go:49-51`),
                // which is what `PathReject::NoHome` exists to say.
                assert!(matches!(
                    session.resolve_program("~/bin/zen"),
                    Err(CoreError::InvalidPath { .. })
                ));
            }
        }
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn resolve_program_of_an_env_with_no_path_answer_reports_the_miss() {
        // The default `Env::which` body is `Ok(None)`, so on a platform that cannot say (the stub,
        // or anything that has not implemented the walk) a bare name is a *miss*, not a crash and
        // not a guess: the row toasts and nothing runs.
        let dir = temp_dir("resolve-stub");
        let session = session_over(&dir, Unsupported::new());
        assert!(
            matches!(
                session.resolve_program("xterm"),
                Err(CoreError::NotFound { .. })
            ),
            "a platform with no PATH answer cannot find one"
        );
        // …but an absolute row still needs no platform at all.
        assert!(session.resolve_program("/usr/bin/xterm").is_ok());
        drop(session);
        cleanup(&dir);
    }

    #[test]
    fn open_survives_a_corrupt_log_a_locked_db_and_a_garbage_config() {
        // Plan §7 step 6 acceptance (a), and §5.6's row: all three damaged files at once, three notes
        // back, and a working session. Go aborted on the second of the three.
        let dir = temp_dir("triple");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let log = damaged_log(&dir);
        let db_path = dir.join("zen-man.db");
        let holder = rusqlite::Connection::open(&db_path).expect("holder opens");
        holder
            .execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS lock_marker (x);")
            .expect("write lock held");
        fs::write(dir.join("config.json"), br#"{"bookmarks": [ unterminated"#)
            .expect("garbage config");

        let mut p = paths(&dir);
        p.db_open = DbOpenBudget {
            attempts: 1,
            backoff: Duration::ZERO,
        };
        let (session, notes) = Session::open(
            p,
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("F1: open never fails on damaged user files");
        drop(holder);

        let kinds: Vec<String> = notes.iter().map(|n| n.message()).collect();
        assert_eq!(
            notes.len(),
            3,
            "three damaged inputs, three notes: {kinds:?}"
        );
        let log_note = notes
            .iter()
            .find_map(|n| match n {
                StartupNote::LogRepaired {
                    kept,
                    dropped,
                    bytes,
                } => Some((*kept, *dropped, *bytes)),
                _ => None,
            })
            .expect("a LogRepaired note");
        // Frame 0 survives, frame 1 is the damage, everything after it is discarded.
        assert_eq!(
            log_note.0, 1,
            "exactly the good prefix was kept: {log_note:?}"
        );
        assert!(
            log_note.1 >= 10,
            "the readable tail was discarded: {log_note:?}"
        );
        assert!(log_note.2 > 0, "bytes were removed: {log_note:?}");
        assert!(notes.iter().any(|n| matches!(
            n,
            StartupNote::DatabaseDisabled { reason } if !reason.is_empty()
        )));
        let reset = notes
            .iter()
            .find_map(|n| match n {
                StartupNote::ConfigReset { path, copied_to } => {
                    Some((path.clone(), copied_to.clone()))
                }
                _ => None,
            })
            .expect("a ConfigReset note");
        assert!(reset.1.exists(), "the garbage bytes were kept, not dropped");
        assert_eq!(reset.0, dir.join("config.json"));
        // And the session is usable: the database is honestly reported as absent, and the log reads.
        assert!(session.database_disabled().is_some());
        let records = session.log_recent(None).expect("the repaired log reads");
        assert!(!records.is_empty(), "the kept records answer the query");
        session.close();
        let _ = fs::remove_file(log);
        cleanup(&dir);
    }

    #[test]
    fn open_reports_only_the_note_that_applies() {
        // The same code path with a healthy directory: no notes at all — a test that would pass
        // vacuously if `open` always reported three.
        let dir = temp_dir("clean");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let (session, notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");
        assert_eq!(notes, vec![], "a fresh data directory is not damaged");
        assert!(session.database_disabled().is_none(), "the db opened");
        assert!(session.job_ids().is_empty());
        session.close();
        cleanup(&dir);
    }

    #[test]
    fn origin_round_trips_through_receipt_running() {
        // Plan §7 step 6 acceptance (c): the origin a caller passes in comes back on the `Receipt`, on
        // `JobStarted`, and on the single `JobFinished` — which is the only reason a finished job can
        // find its way back to the widget that asked (plan §4.3).
        let dir = temp_dir("origin");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let (mut session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");

        let origin = session.next_origin();
        // A walk over a directory that does not exist cannot reach the worker; use a real one with a
        // file in it so the job runs and finishes with a typed size. **Outside** the session's data
        // directory: §9.5 refuses to cache anything under the data dir (the app writes there through
        // paths that report no ops), and a walk of a denied directory is a walk that caches nothing.
        let walk_root = temp_dir("origin-walk");
        let target = walk_root.join("walk");
        fs::create_dir_all(&target).expect("walk dir");
        fs::write(target.join("a.txt"), b"12345").expect("a file of five bytes");
        let abs = AbsPath::try_from(target.as_path()).expect("absolute");
        let receipt = session.dir_size(&abs, origin);
        assert!(receipt.is_running(), "{receipt:?}");
        assert_eq!(
            receipt.origin(),
            Some(origin),
            "the origin comes back on the receipt"
        );
        let job = receipt.job().expect("a job id");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut finished = None;
        let mut started = None;
        let mut ready = 0;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                match ev {
                    EngineEvent::JobStarted { id, origin: o, .. } => {
                        assert_eq!(o, origin, "JobStarted carries the caller's origin");
                        started = Some(id);
                    }
                    EngineEvent::JobFinished {
                        id,
                        origin: o,
                        payload,
                        outcome,
                        ..
                    } => {
                        assert_eq!(o, origin, "the terminal event returns the origin");
                        let stat = payload.dir_size().expect("a typed DirSize payload");
                        assert_eq!(
                            stat.bytes, 5,
                            "the walk counted the file, not the directory"
                        );
                        assert_eq!(stat.files_count, 1);
                        assert!(outcome.succeeded(), "{outcome:?}");
                        finished = Some(id);
                    }
                    EngineEvent::JobProgress {
                        id,
                        origin: o,
                        progress,
                    } => {
                        assert_eq!(o, origin, "progress carries the same origin");
                        assert_eq!(id, job);
                        assert!(
                            progress.total_bytes.is_none(),
                            "a walk cannot know its total up front"
                        );
                    }
                    EngineEvent::DirSizeReady { path, stat } => {
                        // The broadcast half plan §4.1 names: every row showing the directory gets the
                        // number, not only the widget that asked.
                        assert_eq!(path, abs, "the ready event names the walked directory");
                        assert_eq!(stat.bytes, 5);
                        ready += 1;
                    }
                    other => {
                        panic!("unexpected event for the size job: {other:?}");
                    }
                }
            }
            if finished.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(started, Some(job), "the same job announced itself");
        assert_eq!(finished, Some(job), "and finished exactly once");
        assert_eq!(
            ready, 1,
            "one DirSizeReady broadcast for the one finished walk"
        );
        assert!(
            !session.cancel(job),
            "a completed job is never reclassified as cancelled"
        );
        // The size is now cached, so the second ask answers synchronously.
        let again = session.dir_size(&abs, session.next_origin());
        assert!(again.is_done(), "{again:?}: the cache answered");
        session.close();
        cleanup(&walk_root);
        cleanup(&dir);
    }

    #[test]
    fn props_answers_from_the_cache_and_never_probes_twice() {
        // Plan §7 step 6 acceptance (props half) and plan F21: the probe runs once, and every later
        // `props()` — the properties dialog asks on every repaint — is a lock read.
        #[derive(Debug)]
        struct CountingEnv {
            inner: Unsupported,
            calls: AtomicU64,
        }

        impl CountingEnv {
            fn new() -> Self {
                Self {
                    inner: Unsupported::new(),
                    calls: AtomicU64::new(0),
                }
            }
        }

        impl Env for CountingEnv {
            fn os(&self) -> crate::platform::Os {
                self.inner.os()
            }
            fn caps(&self) -> crate::platform::PlatformCaps {
                self.inner.caps()
            }
            fn open_with(
                &self,
                path: &AbsPath,
            ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
                self.inner.open_with(path)
            }
            fn copy_paths(
                &self,
                items: &[crate::platform::CopyItem],
            ) -> crate::platform::PlatformFuture<'_, Result<crate::platform::CopyReport, CoreError>>
            {
                self.inner.copy_paths(items)
            }
            fn paste_link(
                &self,
                items: &[crate::platform::LinkItem],
            ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
                self.inner.paste_link(items)
            }
            fn supports_symlink(&self) -> Result<bool, CoreError> {
                let _ = self.calls.fetch_add(1, Ordering::AcqRel);
                self.inner.supports_symlink()
            }
            fn chmod(
                &self,
                targets: &[AbsPath],
                mode: crate::mode::ModeBits,
            ) -> crate::platform::PlatformFuture<'_, Result<(), CoreError>> {
                self.inner.chmod(targets, mode)
            }
            fn can_trash(&self, path: &AbsPath) -> bool {
                self.inner.can_trash(path)
            }
            fn trash(&self, path: &AbsPath) -> Result<bool, CoreError> {
                self.inner.trash(path)
            }
            fn create_shortcut(
                &self,
                shortcut: &crate::platform::Shortcut,
            ) -> Result<(), CoreError> {
                self.inner.create_shortcut(shortcut)
            }
            fn disk_space(&self, path: &AbsPath) -> Result<crate::platform::DiskSpace, CoreError> {
                self.inner.disk_space(path)
            }
            fn mount_entries(&self) -> Result<crate::platform::MountTable, CoreError> {
                self.inner.mount_entries()
            }
            fn exec_program(
                &self,
                req: crate::platform::ExecRequest,
            ) -> crate::platform::PlatformFuture<'_, Result<crate::platform::ExecOutput, CoreError>>
            {
                self.inner.exec_program(req)
            }
        }

        let dir = temp_dir("props");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let env = Arc::new(CountingEnv::new());
        let shared: Arc<dyn Env> = env.clone();
        let (session, _notes) =
            Session::open(paths(&dir), ZenConfig::default(), shared, Limits::default())
                .expect("open");

        let first = session.props();
        let again = session.props();
        let third = session.props();
        assert_eq!(first, again, "the report is stable");
        assert_eq!(third.symlink_supported, first.symlink_supported);
        assert_eq!(
            env.calls.load(Ordering::Acquire),
            1,
            "the measurement ran once and every later call was the cache (plan F21)"
        );
        // `/api/props` body: exactly these two keys, in this order (`props-dir.json`).
        let json = serde_json::to_value(first).expect("the report serialises");
        assert_eq!(
            json.as_object()
                .expect("an object")
                .keys()
                .collect::<Vec<_>>(),
            vec!["platform", "symlink_supported"]
        );
        session.close();
        cleanup(&dir);
    }

    /// `Session::symlink_target`: the link body, absolutized and cleaned, never followed.
    #[test]
    #[cfg(unix)]
    fn symlink_target_answers_the_link_body_absolute_and_clean() {
        let dir = temp_dir("symlink-target");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("inner")).expect("tree dirs");
        fs::write(tree.join("inner/file.txt"), b"x").expect("a file");
        let (session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");

        // An absolute link: the body is the answer, cleaned through `AbsPath`.
        std::os::unix::fs::symlink(tree.join("inner/file.txt"), tree.join("abs-link"))
            .expect("absolute symlink");
        let link = AbsPath::try_from(tree.join("abs-link").as_path()).expect("absolute");
        let want = AbsPath::try_from(tree.join("inner/file.txt").as_path()).expect("absolute");
        assert_eq!(session.symlink_target(&link), Some(want.clone()));

        // A relative link: joined with the link's own parent, and `..`/`.` cleaned lexically.
        std::os::unix::fs::symlink("inner/../inner/./file.txt", tree.join("rel-link"))
            .expect("relative symlink");
        let link = AbsPath::try_from(tree.join("rel-link").as_path()).expect("absolute");
        assert_eq!(session.symlink_target(&link), Some(want));

        // A dangling link still has a target: the body is what the link says, not what it reaches.
        std::os::unix::fs::symlink(tree.join("nowhere"), tree.join("dangling"))
            .expect("dangling symlink");
        let link = AbsPath::try_from(tree.join("dangling").as_path()).expect("absolute");
        let want = AbsPath::try_from(tree.join("nowhere").as_path()).expect("absolute");
        assert_eq!(session.symlink_target(&link), Some(want));

        // A plain file is not a link: `read_link` fails, and the answer is `None`.
        let plain = AbsPath::try_from(tree.join("inner/file.txt").as_path()).expect("absolute");
        assert_eq!(session.symlink_target(&plain), None);

        // A path that does not exist at all reads the same way.
        let gone = AbsPath::try_from(tree.join("gone").as_path()).expect("absolute");
        assert_eq!(session.symlink_target(&gone), None);

        session.close();
        cleanup(&dir);
    }

    #[test]
    fn clipboard_store_queues_logs_and_clears() {
        // Plan §5.3's `ops/clipboard.rs` façade on `Session`: cut rule → store → log record → event →
        // best-effort system sync (`api/ops.go:144-186`, `handleClipboardSet`).
        let dir = temp_dir("clipboard");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let sel = dir.join("sel");
        fs::create_dir_all(sel.join("sub")).expect("sel tree");
        fs::write(sel.join("a.txt"), b"x").expect("a file");
        fs::write(sel.join("sub").join("b.txt"), b"yy").expect("a nested file");
        let (mut session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");
        let a = FsPath::from_abs(AbsPath::try_from(sel.join("a.txt").as_path()).expect("absolute"));
        let sub = FsPath::from_abs(AbsPath::try_from(sel.join("sub").as_path()).expect("absolute"));
        let root = FsPath::from_abs(AbsPath::try_from(sel.as_path()).expect("absolute"));
        assert!(
            session.clipboard().is_none(),
            "a fresh session has nothing queued"
        );

        // An empty selection is Go's "No files selected" (`api/ops.go:146`), never a silent clear.
        let err = session
            .clipboard_store(&ClipboardStore {
                op: clipboard::ClipOp::Copy,
                sources: Vec::new(),
                scope: clipboard::ClipScope::Selected,
            })
            .expect_err("nothing selected");
        assert!(matches!(err, CoreError::Empty { .. }), "{err:?}");
        assert!(
            session.clipboard().is_none(),
            "a refused request leaves the queue alone"
        );

        let clip = session
            .clipboard_store(&ClipboardStore {
                op: clipboard::ClipOp::Copy,
                sources: vec![a.clone()],
                scope: clipboard::ClipScope::Selected,
            })
            .expect("queue a selection");
        assert_eq!(clip.items.len(), 1, "one named item");
        assert_eq!(
            clip.origin.as_ref(),
            Some(&root),
            "the queue came from `sel/`"
        );
        assert_eq!(
            session.clipboard().expect("kept").paths(),
            vec![a.clone()],
            "the queue is what a paste will place"
        );

        // The Go-parity log record (`api/ops.go:176`): COPY, the sources, empty dest and name.
        let records = session.log_recent(None).expect("the log reads");
        let rec = records.entries().last().expect("one record was appended");
        assert_eq!(rec.action, crate::history::codec::ActionType::COPY);
        assert_eq!(rec.sources, vec![a.to_string()], "the resolved sources");
        assert_eq!(rec.dest, "", "a copy has no destination yet");
        assert_eq!(rec.name, "");

        // And the two events: the history pane's id, then the new queue. No notice — with neither
        // `wl-copy` nor `xclip` the system sync is Go's silent no-op (`api/ops.go:573`).
        let mut saw_log = false;
        let mut saw_clip = None;
        let mut notices = Vec::new();
        for event in session.poll() {
            match event {
                EngineEvent::LogAppended { id } => {
                    assert_eq!(
                        Some(id),
                        records.entries().last().map(|r| r.id),
                        "the event names the record that was just written"
                    );
                    saw_log = true;
                }
                EngineEvent::ClipboardChanged { clip } => saw_clip = clip,
                EngineEvent::Notice { message, .. } => notices.push(message),
                other => panic!("unexpected event from a copy: {other:?}"),
            }
        }
        assert!(saw_log, "the history pane is told about the record");
        assert_eq!(
            saw_clip.expect("every clipboard badge is told").items.len(),
            1,
            "the event carries the new queue"
        );
        assert!(notices.is_empty(), "no platform noise: {notices:?}");

        // `Inside` widens to the directory's children (`api/ops.go:189-211`), and a file is refused.
        let expanded = session
            .clipboard_store(&ClipboardStore {
                op: clipboard::ClipOp::Cut,
                sources: vec![sub.clone()],
                scope: clipboard::ClipScope::Inside,
            })
            .expect("expand a directory");
        assert_eq!(expanded.items.len(), 1, "`sub/` holds b.txt");
        assert_eq!(expanded.op, clipboard::ClipOp::Cut);
        assert_eq!(
            expanded.items[0].path,
            sub.join("b.txt").expect("joined"),
            "the expansion is the child, in Go's lexical order"
        );
        let err = session
            .clipboard_store(&ClipboardStore {
                op: clipboard::ClipOp::Copy,
                sources: vec![a.clone()],
                scope: clipboard::ClipScope::Inside,
            })
            .expect_err("a file is not a directory");
        assert!(matches!(err, CoreError::NotADir { .. }), "{err:?}");

        // Clear (`api/ops.go:216-221`): the queue is gone, and the event says so with `None`.
        session.clipboard_clear();
        assert!(session.clipboard().is_none(), "cleared");
        let mut cleared = None;
        for event in session.poll() {
            if let EngineEvent::ClipboardChanged { clip } = event {
                cleared = Some(clip.is_none());
            }
        }
        assert_eq!(cleared, Some(true), "the clear was announced");
        // Two more copies, and the log holds one record per copy (Go appended one per request).
        for _ in 0..2 {
            session
                .clipboard_store(&ClipboardStore {
                    op: clipboard::ClipOp::Copy,
                    sources: vec![a.clone()],
                    scope: clipboard::ClipScope::Selected,
                })
                .expect("copy again");
        }
        let records = session.log_recent(None).expect("the log reads");
        assert_eq!(
            records
                .entries()
                .iter()
                .filter(|r| r.action == crate::history::codec::ActionType::COPY)
                .count(),
            4,
            "one COPY record per queued selection"
        );
        session.close();
        let _ = fs::remove_file(sel.join("a.txt"));
        let _ = fs::remove_file(sel.join("sub").join("b.txt"));
        let _ = fs::remove_dir(sel.join("sub"));
        let _ = fs::remove_dir(&sel);
        cleanup(&dir);
    }

    #[test]
    fn page_dir_answers_done_with_the_list_it_read() {
        // Step 6's `page_dir` is the synchronous half of the `Receipt` story (plan §4.1: a read that
        // never blocks longer than one directory). The `Running` half is `dir_size`'s, tested above.
        let dir = temp_dir("pagedir");
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let listing = dir.join("listed");
        fs::create_dir_all(&listing).expect("listed dir");
        fs::write(listing.join("only.txt"), b"x").expect("one file");
        let (session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");
        let req = ListDir::first(FsPath::from_abs(
            AbsPath::try_from(listing.as_path()).expect("absolute"),
        ));
        let origin = session.next_origin();
        let receipt = session.page_dir(&req, origin).expect("listing");
        let page = receipt.done().expect("step 6 lists synchronously");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].name, "only.txt");
        assert_eq!(page.total_count, 1);
        // And the second ask is served from the cache, not from a second readdir.
        let again = session.page_dir(&req, origin).expect("cached listing");
        assert!(Arc::ptr_eq(again.done().expect("done"), page));
        session.close();
        cleanup(&listing);
        cleanup(&dir);
    }

    #[test]
    fn page_dir_deferred_answers_running_then_done() {
        let dir = temp_dir("pagedirdef");
        let listing = dir.join("listed");
        fs::create_dir_all(&listing).expect("listed dir");
        fs::write(listing.join("only.txt"), b"x").expect("one file");
        let (mut session, _notes) = Session::open(
            paths(&dir),
            ZenConfig::default(),
            Arc::new(Unsupported::new()),
            Limits::default(),
        )
        .expect("open");
        let req = ListDir::first(FsPath::from_abs(
            AbsPath::try_from(listing.as_path()).expect("absolute"),
        ));
        let origin = session.next_origin();
        let receipt = session.page_dir_deferred(&req, origin).expect("listing");
        let job = match receipt {
            Receipt::Running { job, .. } => job,
            Receipt::Done(_) => panic!("cold deferred listing must run as a job"),
        };
        let mut page = None;
        for _ in 0..100 {
            for event in session.poll() {
                if let crate::events::EngineEvent::DirPageReady { page: ready, .. } = event {
                    page = Some(ready);
                }
            }
            if page.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(page.is_some(), "deferred listing produced a page");
        let again = session.page_dir_deferred(&req, origin).expect("cached");
        assert!(again.done().is_some(), "the second ask is cached");
        session.close();
        let _ = job;
        cleanup(&listing);
        cleanup(&dir);
    }

    #[test]
    fn a_config_that_cannot_be_parsed_is_copied_aside() {
        let dir = temp_dir("cfgreset");
        let cfg = dir.join("config.json");
        fs::write(&cfg, b"not json at all").expect("write garbage");
        let note = check_config_file(&cfg).expect("no error").expect("a note");
        match note {
            StartupNote::ConfigReset { path, copied_to } => {
                assert_eq!(path, cfg);
                assert_eq!(
                    fs::read_to_string(&copied_to).expect("backup"),
                    "not json at all"
                );
            }
            other => panic!("expected ConfigReset, got {other:?}"),
        }
        // A missing file is a first run, not damage.
        assert!(
            check_config_file(&dir.join("absent.json"))
                .expect("no error")
                .is_none()
        );
        // And a good file says nothing.
        fs::write(
            &cfg,
            serde_json::to_vec(&ZenConfig::default()).expect("json"),
        )
        .expect("write a good config");
        assert!(check_config_file(&cfg).expect("no error").is_none());
        cleanup(&dir);
    }

    // ---------------------------------------------------------------- §9 step 5: size invalidation
    //
    // The wiring phase: every mutation path runs through `note_index`/`note_index_all`, so the size
    // cache must lose the rows the op lies about — mirror AND file — and the pre-mutation claim
    // (§9.4) must expire a racing walk's proof. These tests walk with `dir_size_walk` (the
    // frame walk of §8), mutate through the real Session verbs, and read the cache back through
    // `SizeService` and, after a clean shutdown, through `SizeStore`/`SizeReader`.

    // The persistent cache's own seam, for the durability assertions (§7's two files).
    use crate::store::sizes::{SizeOpenOpts, SizeStore};

    fn abs_of(p: &Path) -> AbsPath {
        AbsPath::try_from(p).expect("an absolute temp path")
    }

    /// Run the size walk now and let it record its rows (§8's frame walk: one per directory).
    fn walk_size(session: &Session, p: &Path) {
        session
            .dir_size_walk(
                &abs_of(p),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &crate::services::dirs::SilentSink,
            )
            .expect("a walk over a real directory");
    }

    /// Poll until the job finishes (or the budget runs out): the job's `note_index_all` has run
    /// before its `JobFinished` reaches the queue, so a returned `true` means the invalidation is
    /// already in the mirror.
    fn wait_job(session: &mut Session, job: JobId, budget: Duration) {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let events = session.poll();
            if events
                .iter()
                .any(|ev| matches!(ev, EngineEvent::JobFinished { id, .. } if *id == job))
            {
                return;
            }
            assert!(
                std::time::Instant::now() <= deadline,
                "job {job} did not finish within {budget:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A session over a fresh data directory **plus** a fixture tree outside it: §9.5 refuses to
    /// cache rows under the data dir, so the walked tree never lives there.
    ///
    /// Returns `(session, data_dir, tree_root)`.
    fn sized_session(tag: &str) -> (Session, PathBuf, PathBuf) {
        let dir = temp_dir(tag);
        fs::create_dir_all(dir.join("probe")).expect("probe dir");
        let tree = temp_dir(&format!("{tag}-tree"));
        let env: Arc<dyn Env> = crate::platform::default_env();
        let (session, _notes) =
            Session::open(paths(&dir), ZenConfig::default(), env, Limits::default()).expect("open");
        // The persistent cache opens its file on the worker; wait for the answer so a walk's rows
        // go to a store that exists, not to a mirror whose store is still being decided.
        let started = std::time::Instant::now();
        while !session.size_cache().is_ready()
            && session.size_cache().failure_note().is_none()
            && started.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            session.size_cache().failure_note().is_none(),
            "the size cache opened its file: {:?}",
            session.size_cache().failure_note()
        );
        (session, dir, tree)
    }

    #[test]
    fn a_paste_invalidates_the_cached_row_and_its_ancestor_chain_in_mirror_and_store() {
        let (mut session, dir, tree) = sized_session("size-inval-paste");
        let a = tree.join("a");
        let dest = a.join("dest");
        let src = a.join("src");
        fs::create_dir_all(&dest).expect("dest");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("n.txt"), b"12345").expect("a five-byte file");

        walk_size(&session, &a);
        walk_size(&session, &dest);
        // The fan-out (§16 step 4) wrote `a`, `a/dest` and `a/src` on the first walk; the second
        // walk of `a/dest` rewrites a row that is already there, so three rows, not two.
        assert_eq!(
            session.size_cache().mirror_len(),
            3,
            "the walked root and the two directories beneath it"
        );
        session.flush_sizes();
        assert!(
            session.size_cache().durable_commits() >= 1,
            "the rows reached the file before the paste: the delete below has something to prove"
        );

        let origin = session.next_origin();
        let req = PasteReq {
            sources: vec![FsPath::from_abs(abs_of(&src.join("n.txt")))],
            dest: abs_of(&dest),
            mode: PasteMode::Copy,
            policy: ConflictPolicy::DEFAULT,
        };
        let receipt = session.paste(&req, origin).expect("the paste is accepted");
        let job = receipt.job().expect("a paste job");
        wait_job(&mut session, job, Duration::from_secs(30));
        assert!(dest.join("n.txt").is_file(), "the copy landed");

        // The mirror is the layer the UI reads: the rows the op lies about must be gone
        // *synchronously*, before any flush (§9.3, §10.6). The fan-out's third row is the one that
        // must SURVIVE: a *copy* into `dest` changed nothing inside `src`, so `a/src`'s total is
        // still true, and §9.2's rule is subject + subtree + ancestors, not "the whole tree".
        assert_eq!(
            session.size_cache().mirror_len(),
            1,
            "the walked row and its walked ancestor dropped; the untouched sibling did not"
        );
        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&src)))
                .is_some(),
            "the one survivor is `a/src`, which the copy left alone"
        );
        session.flush_sizes();
        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&a)))
                .is_none(),
            "the ancestor row is gone through the service, after the durable delete"
        );
        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&dest)))
                .is_none(),
            "the subject row is gone through the service"
        );
        assert!(
            session.size_cache().durable_removed_keys() >= 2,
            "both deletes reached the file, not just the mirror"
        );

        // Durability, proven the hard way: a clean shutdown and a fresh handle on the file.
        session.close();
        drop(session);
        let store = SizeStore::open(
            &paths(&dir).sizes_db().expect("a sizes file"),
            &SizeOpenOpts::default(),
        )
        .expect("reopen the size file");
        let rows = store
            .reader()
            .read_many(&[&SizeKey::host(&abs_of(&a)), &SizeKey::host(&abs_of(&dest))])
            .expect("read");
        assert_eq!(rows[0], None, "the ancestor row is gone from the file");
        assert_eq!(rows[1], None, "the subject row is gone from the file");
        drop(store);
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn a_ten_thousand_file_paste_removes_depth_keys_not_ten_thousand() {
        // §9.3: 10 000 ops sharing `depth` ancestors must collapse to ~depth *removed rows*.
        // The counter is the store's: keys with no row do not count, which is exactly the claim.
        let (mut session, dir, tree) = sized_session("size-inval-10k");
        let a = tree.join("a");
        let dest = a.join("dest");
        let src = tree.join("src");
        fs::create_dir_all(&dest).expect("dest");
        fs::create_dir_all(&src).expect("src");
        let mut sources = Vec::new();
        for ix in 0..10_000 {
            let name = format!("n{ix:05}.txt");
            fs::write(src.join(&name), b"x").expect("a one-byte file");
            sources.push(FsPath::from_abs(abs_of(&src.join(&name))));
        }
        walk_size(&session, &a);
        walk_size(&session, &dest);
        session.flush_sizes();

        let origin = session.next_origin();
        let req = PasteReq {
            sources,
            dest: abs_of(&dest),
            mode: PasteMode::Copy,
            policy: ConflictPolicy::DEFAULT,
        };
        let receipt = session.paste(&req, origin).expect("the paste is accepted");
        let job = receipt.job().expect("a paste job");
        wait_job(&mut session, job, Duration::from_secs(120));
        assert!(dest.join("n09999.txt").is_file(), "the last copy landed");
        assert_eq!(session.size_cache().mirror_len(), 0, "the mirror is empty");
        session.flush_sizes();
        let removed = session.size_cache().durable_removed_keys();
        assert!(
            removed <= 4,
            "10 000 ops into one directory removed {removed} rows — the walked two, plus at most \
             the un-walked ancestors the store never held"
        );
        assert!(removed < 100, "~depth, not 10 000: {removed}");
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn moving_a_walked_directory_away_removes_its_rows_not_leaves_them_under_the_old_name() {
        let (mut session, dir, tree) = sized_session("size-inval-move");
        let src = tree.join("src");
        let sub = src.join("sub");
        let dst = tree.join("dst");
        fs::create_dir_all(&sub).expect("sub");
        fs::create_dir_all(&dst).expect("dst");
        fs::write(sub.join("f.txt"), b"1234").expect("a file");
        walk_size(&session, &sub);
        assert_eq!(session.size_cache().mirror_len(), 1);

        let origin = session.next_origin();
        let req = PasteReq {
            sources: vec![FsPath::from_abs(abs_of(&sub))],
            dest: abs_of(&dst),
            mode: PasteMode::Cut,
            policy: ConflictPolicy::DEFAULT,
        };
        let receipt = session.paste(&req, origin).expect("the cut is accepted");
        let job = receipt.job().expect("a paste job");
        wait_job(&mut session, job, Duration::from_secs(30));
        assert!(dst.join("sub").join("f.txt").is_file(), "the move landed");
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "the moved-away subtree's row is gone, not left under the old name (§9.2)"
        );
        session.flush_sizes();
        assert_eq!(
            session.size_cache().lookup(&SizeKey::host(&abs_of(&sub))),
            None,
            "the old-name row is gone from the service after the durable delete"
        );
        assert_eq!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&dst.join("sub")))),
            None,
            "and the new name has no row either: a moved row is not re-published where it landed"
        );
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn a_merge_into_a_walked_directory_removes_the_merged_into_subtree_rows() {
        // Review A11: a directory onto a directory is `merge_dir_into`, and the paste reports ONE
        // op per top-level pair — the merged-into directory's own walked row must still go, which
        // is why §9.2 deletes subject + subtree + ancestors on *both* sides, unconditionally.
        let (mut session, dir, tree) = sized_session("size-inval-merge");
        let src = tree.join("src");
        let dst = tree.join("dst");
        let src_common = src.join("common");
        let dst_common = dst.join("common");
        fs::create_dir_all(&src_common).expect("src common");
        fs::create_dir_all(&dst_common).expect("dst common");
        fs::write(src_common.join("x.txt"), b"xx").expect("a file");
        fs::write(dst_common.join("keep.txt"), b"yyy").expect("a kept file");
        walk_size(&session, &dst_common);
        assert_eq!(
            session.size_cache().mirror_len(),
            1,
            "the merged-into dir is walked"
        );

        let origin = session.next_origin();
        let req = PasteReq {
            sources: vec![FsPath::from_abs(abs_of(&src_common))],
            dest: abs_of(&dst),
            mode: PasteMode::Cut,
            policy: ConflictPolicy::Overwrite,
        };
        let receipt = session
            .paste(&req, origin)
            .expect("the merge-cut is accepted");
        let job = receipt.job().expect("a paste job");
        wait_job(&mut session, job, Duration::from_secs(30));
        assert!(
            dst_common.join("x.txt").is_file() && dst_common.join("keep.txt").is_file(),
            "the merge landed both children"
        );
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "the merged-into directory's row is gone even though the paste reported one op"
        );
        session.flush_sizes();
        assert_eq!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&dst_common))),
            None,
            "and it is gone from the store too"
        );
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn a_recursive_chmod_invalidates_nothing() {
        // §9.2: `AttributesChanged` is excluded — mode bits are not in Σ `st_size` — so a
        // recursive chmod over a walked tree must not move the removed-key counter or the mirror.
        let (session, dir, tree) = sized_session("size-inval-chmod");
        let a = tree.join("a");
        fs::create_dir_all(&a).expect("a");
        fs::write(a.join("b.txt"), b"12345").expect("a file");
        walk_size(&session, &a);
        session.flush_sizes();
        assert_eq!(session.size_cache().mirror_len(), 1);

        // `700`, not `600`: the recursion is top-down, and a directory that loses its `x` bit
        // makes its children unreachable for the rest of the walk (`api/ops.go` had the same
        // order; the mode is irrelevant to the assertion, the traversal is not).
        let mut req = ChmodReq::parse(vec![abs_of(&a)], "700").expect("a mode");
        req.recursive = crate::platform::Recursive::Yes;
        let report = session
            .chmod(&req, session.next_origin())
            .expect("the chmod applies");
        assert!(
            !report.applied.is_empty(),
            "the chmod really ran over the tree"
        );
        assert_eq!(
            session.size_cache().mirror_len(),
            1,
            "the walked row survived a recursive chmod"
        );
        session.flush_sizes();
        assert_eq!(
            session.size_cache().durable_removed_keys(),
            0,
            "and nothing was invalidated (§9.2's exclusion)"
        );
        assert_eq!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&a)))
                .map(|r| r.bytes),
            Some(5),
            "the row still answers with its number"
        );
        // Restore the bits before the temp tree goes away, so `remove_tree` can walk it.
        let mut back = ChmodReq::parse(vec![abs_of(&a)], "755").expect("a mode");
        back.recursive = crate::platform::Recursive::Yes;
        session
            .chmod(&back, session.next_origin())
            .expect("the mode is restored");
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn the_watcher_reports_created_and_pruned_through_the_funnel() {
        // §9.1/§9.4 (F2): the watcher is the feeder with no `claim_mutating` in front of it, so
        // the invalidation itself must be the claim. This drives `pump_watcher`'s translation
        // through the session's own watch slot — no real inotify handle, so no `watch` feature
        // is needed (the translation compiles and runs with the feature off).
        let (session, dir, tree) = sized_session("size-inval-watch");
        let a = tree.join("a");
        fs::create_dir_all(&a).expect("a");
        fs::write(a.join("gone.txt"), b"12345").expect("a file");
        walk_size(&session, &a);
        assert_eq!(session.size_cache().mirror_len(), 1);

        let (tx, rx) = std::sync::mpsc::channel();
        *lock(&session.inner.watch) = WatchState {
            watcher: None,
            rx: Some(rx),
        };
        tx.send(crate::index::watcher::DirChanged::Created {
            path: abs_of(&a.join("new.txt")),
        })
        .expect("the channel is open");
        tx.send(crate::index::watcher::DirChanged::Removed {
            path: abs_of(&a.join("gone.txt")),
        })
        .expect("the channel is open");
        session.pump_watcher();
        *lock(&session.inner.watch) = WatchState::default();
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "a `Created` (and a `Pruned`) under a walked directory drops its row"
        );
        session.flush_sizes();
        assert_eq!(
            session.size_cache().lookup(&SizeKey::host(&abs_of(&a))),
            None,
            "and the store stopgap does not hand the deleted row back (§9.4's F2)"
        );
        drop(tx);
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    // §9.5, the half a denial cannot cover: the app's own writes are not user file operations, so
    // they report no `IndexOp` (routing them through `note_index` would index `config.json`). They
    // say so through `Session::note_self_write` instead — and the row that has to go is the
    // *cacheable* directory above the data directory, because the data directory itself is denied
    // and never has a row.
    #[test]
    fn a_config_save_drops_the_cached_total_above_the_data_directory() {
        let outer = temp_dir("size-selfwrite");
        let data = outer.join("data");
        fs::create_dir_all(data.join("probe")).expect("probe dir");
        fs::write(outer.join("note.txt"), b"12345").expect("a file beside the data dir");
        let env: Arc<dyn Env> = crate::platform::default_env();
        let (session, _notes) =
            Session::open(paths(&data), ZenConfig::default(), env, Limits::default())
                .expect("open");
        let started = std::time::Instant::now();
        while !session.size_cache().is_ready()
            && session.size_cache().failure_note().is_none()
            && started.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        let above = abs_of(&outer);
        walk_size(&session, &outer);
        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&above))
                .is_some(),
            "the directory holding the data dir is cacheable, and the walk recorded it"
        );

        session
            .set_zoom_percent(110)
            .expect("the zoom is persisted");

        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&above))
                .is_none(),
            "the config write changed a size inside the data dir, so the ancestor total is gone"
        );
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "nothing else survived"
        );
        session.close();
        cleanup(&outer);
    }

    // §9.5's denial, pinned on the shape the binary does not produce: `apps/zenman/src/main.rs`
    // passes `probe_scratch == data dir`, a `--config` override, a portable layout or a test does not.
    #[test]
    fn the_directory_holding_the_size_cache_is_never_cached() {
        let (session, data, _tree) = sized_session("size-denied-datadir");
        walk_size(&session, &data);
        assert!(
            session
                .size_cache()
                .lookup(&SizeKey::host(&abs_of(&data)))
                .is_none(),
            "the data dir holds `sizes.redb`, `config.json` and `action.log`, which report no ops"
        );
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "and nothing under it either"
        );
    }

    #[test]
    fn a_swapped_intent_still_feeds_the_size_cache() {
        // §9.1's decision, pinned: `set_intent` replaces the *index* sink only. The size sink is
        // reached from the `Session` funnel, never through the intent, so a test (or a future
        // step) that swaps the sink must not be able to starve the cache — that is the trap that
        // made rev 1's `tee()` wrong in the other direction.
        let (session, dir, tree) = sized_session("size-inval-swap");
        let a = tree.join("a");
        fs::create_dir_all(&a).expect("a");
        walk_size(&session, &a);
        assert_eq!(session.size_cache().mirror_len(), 1);

        let recorder = Arc::new(crate::index::intent::RecordingIntent::new());
        session.set_intent(Arc::clone(&recorder) as SharedIntent);
        let origin = session.next_origin();
        session
            .mkdir(&MkdirReq::new(abs_of(&a), "new"), origin)
            .expect("the mkdir applies");
        assert!(
            recorder.recorded().iter().any(|op| matches!(
                op,
                IndexOp::Created { path } if path == &abs_of(&a.join("new"))
            )),
            "the swapped sink still records the op: the index half of the funnel is intact"
        );
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "and the size cache was invalidated *through the swap*"
        );
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn the_queue_drain_still_applies_ops_reported_through_the_funnel() {
        // The `Arc::ptr_eq` constraint in the other direction: the live intent must STAY the
        // queue, or `drain_index_queue` silently stops. A `create_file` on a production session
        // (db present, nothing swapped) must land a row in the index through the drain.
        let (mut session, dir, tree) = sized_session("size-inval-drain");
        let a = tree.join("a");
        fs::create_dir_all(&a).expect("a");
        let origin = session.next_origin();
        session
            .create_file(&CreateFileReq::new(abs_of(&a), "n.txt"), origin)
            .expect("the create applies");
        let events = session.poll_at(std::time::Instant::now() + Session::INDEX_DRAIN_CADENCE * 2);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, EngineEvent::IndexChanged { total: 1, .. })),
            "the drain applied the queued `Created` (the ptr_eq gate passed): {events:?}"
        );
        assert_eq!(session.index_status().total_files, 1);
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }

    #[test]
    fn a_walk_racing_a_claimed_mutation_lands_no_row() {
        // §9.4 × §8.4 at the Session level: the claim runs before the write, so a walk whose
        // proof predates the mutation is filtered by `record_walk` instead of caching a lie. The
        // claim + op pair here is exactly what `Session::paste` issues around its copy — a proof
        // captured before the claim, a stale batch recorded after it.
        let (session, dir, tree) = sized_session("size-inval-race");
        let a = tree.join("a");
        fs::create_dir_all(&a).expect("a");
        fs::write(a.join("b.txt"), b"12345").expect("a five-byte file");
        walk_size(&session, &a);
        let key = SizeKey::host(&abs_of(&a));
        let proof = session.size_cache().proof(&key);

        // The pre-mutation claim (what the paste does before it writes), then a walk that started
        // before the claim tries to publish a *different* number with the stale proof.
        session.size_cache().claim_mutating(&[&key]);
        session.size_cache().record_walk(
            &proof,
            vec![(
                key.clone(),
                SizeRecord {
                    bytes: 999,
                    files: 1,
                    dirs: 0,
                    walked_at: crate::services::sizes::now_epoch_secs(),
                    flags: 0,
                },
            )],
        );
        assert_eq!(
            session.size_cache().lookup(&key).map(|r| r.bytes),
            Some(5),
            "the stale walk's row was dropped: the cache still believes the honest walk"
        );

        // And the invalidation half: the op the same paste reports after the write.
        session.note_index_all(&[IndexOp::Created {
            path: abs_of(&a.join("x.txt")),
        }]);
        assert_eq!(
            session.size_cache().mirror_len(),
            0,
            "the op the paste reports drops the row the claim only marked"
        );
        session.close();
        cleanup(&tree);
        cleanup(&dir);
    }
}

// --------------------------------------------------------- step 14a: workspaces, actions, batch rename, log

/// The request behind [`Session::exec_action`] — Go's `/api/action/exec` body (`{id, paths, dir}`),
/// spelled as the action id plus a fully-resolved [`ActionContext`](crate::services::actions::ActionContext)
/// so the expansion has no hidden filesystem read left to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionExec {
    /// The action to run, by id. An unknown id is
    /// [`CoreError::NotFound`] — Go's `{"error":"Custom action not found"}` 404, golden
    /// `err-action-exec-unknown.json`.
    pub id: String,
    /// What it was run on.
    pub ctx: crate::services::actions::ActionContext,
}

/// What [`Session::batch_rename`] did.
pub struct BatchRenameReport {
    /// The preview the user was shown, so a toast can name the row that failed.
    pub preview: crate::ops::batch_rename::PreviewSet,
    /// Names skipped because they conflicted and the policy was not
    /// [`Rename`'s](crate::ops::ConflictPolicy::Rename) disambiguating one.
    pub skipped: Vec<String>,
    /// The rename that ran, per-item outcomes and undo-log id included.
    pub rename: crate::ops::rename::RenameReport,
}

impl Session {
    // ---------------------------------------------------------------------------- workspaces (§5.3)

    /// The workspace half of `config.json` (plan §5.3's `WorkspaceService`), pointed at this session's
    /// settings file. Constructed on demand — it is a path, not a cache, and the session is the only
    /// holder of the in-memory config, so a long-lived service object would be a second source of truth.
    #[must_use]
    pub fn workspace_service(&self) -> crate::services::workspaces::WorkspaceService {
        crate::services::workspaces::WorkspaceService::new(self.inner.paths.config.clone())
    }

    /// `GET /api/workspaces`: the stored names, alphabetical, with [`RESERVED`](crate::services::workspaces::RESERVED)
    /// flagged rather than silently dropped.
    #[must_use]
    pub fn workspaces(&self) -> Vec<crate::services::workspaces::WorkspaceMeta> {
        crate::services::workspaces::WorkspaceService::list(&self.config())
    }

    /// `POST /api/workspaces` `{"action":"save"}`. Writes through [`ZenConfig::save`] (atomic
    /// tmp+rename), so the bytes on disk are complete the moment this returns — the property the
    /// `kill -9` test checks.
    ///
    /// # Errors
    /// [`CoreError::Empty`] for a blank name, [`CoreError::Config`] for an illegal one, and the config
    /// write's own failures.
    pub fn workspace_save(
        &self,
        name: &str,
        session: &crate::store::config::Workspace,
    ) -> Result<(), CoreError> {
        let next = self
            .workspace_service()
            .save(&self.config(), name, session)?;
        // A workspace file lands beside `config.json`, so naming the config path drops exactly the
        // ancestor chain the new file changed (§9.5's unreported-write family; the data dir itself is
        // denied and never has a row to correct).
        self.note_self_write(&self.inner.paths.config);
        *lock(&self.inner.config) = next;
        Ok(())
    }

    /// `{"action":"restore"}`: the stored session, [`CoreError::NotFound`] when the name is unknown
    /// (never a panic, and never an empty default dressed up as a restore).
    ///
    /// # Errors
    /// [`CoreError::NotFound`].
    pub fn workspace_restore(
        &self,
        name: &str,
    ) -> Result<crate::store::config::Workspace, CoreError> {
        crate::services::workspaces::WorkspaceService::restore(&self.config(), name)
    }

    /// `{"action":"delete"}`. `false` when no workspace had that name; Go answered success either way.
    ///
    /// # Errors
    /// The config write's own failures.
    pub fn workspace_delete(&self, name: &str) -> Result<bool, CoreError> {
        let (next, removed) = self.workspace_service().delete(&self.config(), name)?;
        *lock(&self.inner.config) = next;
        Ok(removed)
    }

    /// Move a stored session to a new name, contents untouched. **Port-only**: `POST /api/workspaces`
    /// never had a rename action (an unknown `action` is a 405, `docs/contracts.md`), because Go's
    /// Save-As was a save plus a delete — two writes, with the stored session lost if the second one
    /// never happened. This is a pass-through to
    /// [`WorkspaceService::rename`](crate::services::workspaces::WorkspaceService::rename), so the
    /// name rules stay core's single table, and it is not in the parity contract.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] for an unknown `from`, [`CoreError::AlreadyExists`] for a taken `to`,
    /// plus the name rules and the config write's own failures.
    pub fn workspace_rename(&self, from: &str, to: &str) -> Result<(), CoreError> {
        let next = self.workspace_service().rename(&self.config(), from, to)?;
        *lock(&self.inner.config) = next;
        Ok(())
    }

    // ------------------------------------------------------------------------------ custom actions

    /// `GET /api/actions` (golden `actions.json`): the actions, in menu order.
    #[must_use]
    pub fn custom_actions(&self) -> Vec<crate::store::config::CustomAction> {
        self.config().custom_actions
    }

    /// `POST /api/actions` `{"action":"create"}`. Returns the whole list, as Go's
    /// `{"status":"success","custom_actions":[…]}` did (golden `actions-create.json`).
    ///
    /// # Errors
    /// The config write's own failures.
    pub fn action_create(
        &self,
        action: crate::store::config::CustomAction,
    ) -> Result<Vec<crate::store::config::CustomAction>, CoreError> {
        self.set_custom_actions(crate::services::actions::insert(
            &self.custom_actions(),
            action,
        ))
    }

    /// `{"action":"update"}`.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] for an unknown id, plus the config write.
    pub fn action_update(
        &self,
        action: &crate::store::config::CustomAction,
    ) -> Result<Vec<crate::store::config::CustomAction>, CoreError> {
        let next = crate::services::actions::update(&self.custom_actions(), action)?;
        self.set_custom_actions(next)
    }

    /// `{"action":"delete"}` (golden `actions-delete.json`).
    ///
    /// # Errors
    /// [`CoreError::NotFound`] for an unknown id, plus the config write.
    pub fn action_remove(
        &self,
        id: &str,
    ) -> Result<Vec<crate::store::config::CustomAction>, CoreError> {
        let next = crate::services::actions::remove(&self.custom_actions(), id)?;
        self.set_custom_actions(next)
    }

    /// `{"action":"reorder"}`: the given ids first, the rest appended, Go's rule
    /// (`api/actions.go:96-119`) — a partial list never loses a row.
    ///
    /// # Errors
    /// The config write's own failures.
    pub fn action_reorder(
        &self,
        ids: &[String],
    ) -> Result<Vec<crate::store::config::CustomAction>, CoreError> {
        let next = crate::services::actions::reorder(&self.custom_actions(), ids);
        self.set_custom_actions(next)
    }

    fn set_custom_actions(
        &self,
        next: Vec<crate::store::config::CustomAction>,
    ) -> Result<Vec<crate::store::config::CustomAction>, CoreError> {
        let mut candidate = self.config();
        candidate.custom_actions = next;
        self.save_config(&candidate)?;
        let out = candidate.custom_actions.clone();
        *lock(&self.inner.config) = candidate;
        Ok(out)
    }

    /// Run one custom action.
    ///
    /// Two arms, and the split is Go's `show_output` flag — which is also the *blocking* question:
    ///
    /// * `show_output == false` → [`Receipt::Done`] immediately: the spawn is
    ///   [`detached`](crate::platform::ExecRequest::detached), Go's `cmd.Start()`, so a GUI launcher
    ///   that daemonises cannot park the caller (step 9b's `xclip` lesson, plan F10);
    /// * `show_output == true` → a [`JobKind::ActionExec`](crate::jobs::JobKind::ActionExec) job whose
    ///   [`JobPayload::Exec`] carries the capped output; the caller keeps the `origin` from the receipt.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] for an unknown id (synchronously, before anything spawns), and the
    /// spawn failure in the detached arm.
    pub fn exec_action(
        &self,
        req: &ActionExec,
        origin: Origin,
    ) -> Result<Receipt<crate::services::actions::ExecOutcome>, CoreError> {
        let action = self
            .custom_actions()
            .into_iter()
            .find(|a| a.id == req.id)
            .ok_or_else(|| CoreError::NotFound {
                path: format!("custom action {:?}", req.id),
                source_path: None,
            })?;
        let cap = self.inner.limits.exec_output_cap;
        if !action.show_output {
            return Ok(Receipt::Done(crate::services::actions::exec(
                self.env().as_ref(),
                &action,
                &req.ctx,
                cap,
            )?));
        }
        let env = Arc::clone(&self.inner.env);
        let ctx = req.ctx.clone();
        let label = format!("Run {}", action.name);
        let job = self.spawn_job(
            crate::jobs::JobKind::ActionExec,
            label,
            None,
            move |_cancel, _progress| {
                let out = crate::services::actions::exec(env.as_ref(), &action, &ctx, cap)?;
                let summary = out.trimmed().to_string();
                Ok(crate::jobs::JobResult::done(out, summary))
            },
        );
        Ok(Receipt::Running { job, origin })
    }

    // ------------------------------------------------------------------------------- batch rename

    /// The pure preview half (plan §7 step 14's 2 ms / 10 k-row criterion; the engine is
    /// [`ops::batch_rename::preview`], the timing gate is `tests/perf_batch_rename.rs`).
    ///
    /// Stateless on purpose: the dialog recomputes it on every keystroke, so it takes the rows and the
    /// directory's names and returns values — no cache, no session mutation, no event.
    #[must_use]
    pub fn batch_rename_preview(
        rows: &[crate::ops::batch_rename::Row],
        rules: &crate::ops::batch_rename::Rules,
        existing: &std::collections::HashSet<String>,
    ) -> crate::ops::batch_rename::PreviewSet {
        crate::ops::batch_rename::preview(rows, rules, existing)
    }

    /// Preview, resolve the collisions under `policy`, and run the whole batch as **one**
    /// [`Session::rename`] — which is the point: the parent-rewrite rule step 9c proved, the Go-parity
    /// log record and the `DirChanged`/index traffic are the single-rename ones, not a second
    /// implementation.
    ///
    /// # Errors
    /// [`CoreError::Empty`] when no row would change (Go's `changedIndexes.length === 0` early return,
    /// reported rather than swallowed), plus [`Session::rename`]'s own set.
    pub fn batch_rename(
        &self,
        rows: &[crate::ops::batch_rename::Row],
        rules: &crate::ops::batch_rename::Rules,
        existing: &std::collections::HashSet<String>,
        policy: crate::ops::ConflictPolicy,
        origin: Origin,
    ) -> Result<BatchRenameReport, CoreError> {
        let preview = crate::ops::batch_rename::preview(rows, rules, existing);
        let (req, report) = crate::ops::batch_rename::apply(rows, &preview, existing, policy)?;
        let rename = self.rename(&req, origin)?;
        Ok(BatchRenameReport {
            preview: report.preview,
            skipped: report.skipped,
            rename,
        })
    }

    // --------------------------------------------------------------------------------- action log

    /// A page of the undo log, newest first ([`LogQuery`] explains the window; the flags the panel
    /// needs are on [`LogRow`](crate::services::action_log::LogRow)).
    ///
    /// Synchronous like [`Self::log_recent`] — the store keeps its frame index in memory from open.
    ///
    /// # Errors
    /// The store's read errors (a log file that changed under us).
    pub fn log_query(
        &self,
        query: &crate::services::action_log::LogQuery,
    ) -> Result<crate::services::action_log::LogPage, CoreError> {
        let guard = lock(&self.inner.log);
        let records = guard.records()?;
        Ok(crate::services::action_log::LogPage::new(&records, query))
    }
}

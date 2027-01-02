//! Directory listing + size services, and the cache that keeps a GUI from re-reading a directory per
//! keystroke (plan §5.3 `services/dirs.rs`, §4.3's cache rules, §6.1 F13).
//!
//! # What is and is not a seam
//!
//! [`crate::platform::Env`] answers *OS actions* (open, chmod, trash, statvfs, spawn) and has no
//! directory-read method, so this module owns the one place under `services/` that touches the
//! filesystem, behind [`FsSource`]. Every listing and size path in the engine therefore runs through a
//! swappable source — and that is how the cache assertion is made: [`CountingSource`] counts reads.
//!
//! # Cache model (plan §4.3)
//!
//! Go cached nothing and re-read the whole directory for every page of every request. In-process that
//! is one `readdir`+`stat` storm per repaint, so:
//!
//! * pages are keyed by [`DirCacheKey`] (store root + cursor + limit + sort) and expire by
//!   [`DirCacheTier`] (`Small` = plan §4.3's 2 s, then `Mid`, `Big`);
//! * [`DirService::invalidate`] takes an [`FsPath`], never an [`AbsPath`], so an archive member can be
//!   named (plan §5.9's row; §9.1's correction to §4.1), and drops every cached page that *is* `path`,
//!   is below it, or is above it (an entry's mtime and size appear in its parent's rows);
//! * the invalidation *event* is coalesced: repeated invalidations of one path inside one tick collapse
//!   into a single [`EngineEvent::DirChanged`] ([`DirService::take_invalidations`], plan §6.1 F2's
//!   storm row).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cursor::{self, Cursor};
use crate::entry::{DirEntryLike, DirPage, EntryKind, EntryLike, EntryStat, FileEntry, InfoEntry};
use crate::error::CoreError;
use crate::events::{ChangeCause, EngineEvent};
use crate::jobs::CancelToken;
use crate::limits::{DEFAULT_PAGE_SIZE, DirCacheTier, Limits, PROGRESS_THROTTLE};
use crate::metrics::GO_ZERO_TIME_UNIX;
use crate::path::{AbsPath, FsPath};
use crate::services::sizes::{SizeService, WalkProof, now_epoch_secs};
use crate::session::Origin;
use crate::store::config::{SortColumn, SortSpec};
use crate::store::sizes::{F_FROM_CACHE, F_PARTIAL, F_SUBTREE_KNOWN, SizeKey, SizeRecord};

// ------------------------------------------------------------------------------------------- the seam

/// The filesystem questions a directory service asks, and nothing else.
///
/// An `Err` from [`FsSource::lstat`] means "this row degrades" — Go's `entry.Info()` failure
/// (`api/dir.go:235-247`, `dir-perm-noexec.json`) — which the caller turns into a name-only row
/// rather than failing the whole listing.
pub trait FsSource: Send + Sync {
    /// Read one directory: name + kind from the readdir type, with symlink targets resolved for the listing.
    /// The listing sorts afterwards, exactly like Go.
    fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError>;

    /// `lstat` one path, preserving the link's own metadata rather than the target's.
    /// The listing combines this with the target-aware dirent kind when building its wire row.
    fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError>;
}

/// The `std::fs` implementation of [`FsSource`] — the only such call site under `services/`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsDirRead;

impl FsSource for OsDirRead {
    fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
        let dir = std::fs::read_dir(path.as_path()).map_err(|e| classify_read_error(path, e))?;
        let mut out = Vec::new();
        for entry in dir {
            let entry = match entry {
                Ok(e) => e,
                // One unreadable name is a skipped row, not a failed listing.
                Err(_) => continue,
            };
            // `DirEntry::file_type()` is `d_type` from the readdir and fails only on a platform with no
            // such information; an unknown type degrades to a file, the same answer Go's `Type()` gives
            // for an entry it could not classify.
            let kind = match entry.file_type() {
                Ok(file_type) => {
                    // Follow only symlinks here; a broken target remains a symlink row instead of failing the listing.
                    let target_is_dir = file_type.is_symlink()
                        && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir());
                    EntryKind::from_file_type(&file_type, target_is_dir)
                }
                Err(_) => EntryKind::File,
            };
            out.push(DirEntryLike::new(entry.file_name().to_string_lossy(), kind));
        }
        Ok(out)
    }

    fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| CoreError::io(path.display().to_string(), e))?;
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        Ok(InfoEntry::from_metadata(name, &meta.file_type(), &meta))
    }
}

/// A `read_dir` failure worth distinguishing: ENOENT is a *gone* directory, EACCES is Go's 500 with
/// the permission text (`err-perm-denied-dir.json`), and anything else is the plain I/O error.
fn classify_read_error(path: &AbsPath, e: std::io::Error) -> CoreError {
    match e.kind() {
        std::io::ErrorKind::NotFound => CoreError::NotFound {
            path: path.to_string_lossy(),
            source_path: None,
        },
        std::io::ErrorKind::PermissionDenied => CoreError::PermissionDenied {
            path: path.to_string_lossy(),
        },
        _ => CoreError::io(path.to_string_lossy(), e),
    }
}

/// A [`FsSource`] that counts calls, so a test can assert the cache *hit* rather than the same answer
/// a re-read would have produced anyway.
pub struct CountingSource {
    /// The underlying source.
    pub inner: Arc<dyn FsSource>,
    reads: std::sync::atomic::AtomicU64,
    stats: std::sync::atomic::AtomicU64,
}

impl CountingSource {
    /// Wrap `inner`.
    #[must_use]
    pub fn new(inner: Arc<dyn FsSource>) -> Self {
        Self {
            inner,
            reads: std::sync::atomic::AtomicU64::new(0),
            stats: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// `read_dir` calls so far.
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.reads.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `lstat` calls so far.
    #[must_use]
    pub fn stats(&self) -> u64 {
        self.stats.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl FsSource for CountingSource {
    fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
        let _ = self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.inner.read_dir(path)
    }

    fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
        let _ = self.stats.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.inner.lstat(path)
    }
}

// ---------------------------------------------------------------------------------------- page types

/// Recursive ("flat") listing mode — the `GET /api/dir` `flat`/`no_folders` pair (`api/dir.go:126-127`).
///
/// [`Self::Grouped`] walks **exactly like [`Self::Mixed`]**: grouping is a shell-side render over
/// `rel_path`, not a second walk (`frontend/js/navigation.js:92-97`, where `mixed` → `flat=true`,
/// `mixed-no-folders` → `flat=true&no_folders=true` and `grouped` → `flat=true`). The backend therefore
/// never learns which of the two a pane is drawing, and one walk serves both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FlatMode {
    /// A plain single-directory listing (Go's request without `flat`).
    #[default]
    Off,
    /// Every descendant, directories among the rows (`flat=true`).
    Mixed,
    /// Every descendant, directory *rows* suppressed (`flat=true&no_folders=true`) — the walk still
    /// recurses through directories, which is the whole point (`api/dir.go:141-143`).
    MixedNoFolders,
    /// `Mixed`, rendered grouped by the shell (`rel_path` is the grouping key).
    Grouped,
}

impl FlatMode {
    /// Does this mode ask for the recursive walk at all?
    #[must_use]
    pub const fn is_flat(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Does this mode keep the directory rows? `false` only for [`Self::MixedNoFolders`]: the
    /// suppression is of rows, never of recursion.
    #[must_use]
    pub const fn includes_dirs(self) -> bool {
        !matches!(self, Self::MixedNoFolders)
    }
}

/// What a caller asks for: the `GET /api/dir` parameters (plan §4.1's `ListDir`), `flat` included now
/// that step 9 landed the walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListDir {
    /// The store + relative path to list.
    pub path: FsPath,
    /// `None` = the first page (Go's absent or unparsable `cursor`, `api/dir.go:111-115`).
    pub cursor: Option<Cursor>,
    /// Page size, clamped by [`Limits::page_size`] inside [`DirService::page`].
    pub limit: usize,
    /// Column and direction. Dirs-first is an invariant, not a field (plan §5.3's `sort_entries` row).
    pub sort: SortSpec,
    /// The recursive-listing mode ([`FlatMode`]).
    pub flat: FlatMode,
}

impl ListDir {
    /// The first page, default sort, non-flat — what a pane asks for on `cd`.
    #[must_use]
    pub fn first(path: FsPath) -> Self {
        Self {
            path,
            cursor: None,
            limit: DEFAULT_PAGE_SIZE,
            sort: SortSpec::DEFAULT_SORT,
            flat: FlatMode::default(),
        }
    }
}

/// One cached page plus the two times plan §4.3's `DirCacheEntry` carries.
#[derive(Clone, Debug)]
pub struct DirPageValue {
    /// The directory this entry answers, kept alongside the page so invalidation can ask the
    /// ancestor/descendant question without re-parsing a cache key.
    pub store_root: FsPath,
    /// The page. Shared, because a pane's `Tab::entries` is the same `Arc` (plan §4.3: "no clone per
    /// frame").
    pub page: Arc<DirPage>,
    /// When the directory was read.
    pub fetched_at: Instant,
    /// When the entry stops being answerable without a re-read.
    pub invalidate_at: Instant,
    /// How many times this entry has been served.
    pub hits: u64,
    /// Which TTL tier this page got, from its entry count.
    pub tier: DirCacheTier,
}

/// The cache key: the store root plus everything that changes the answer (plan §5.6 step-6 row).
///
/// It hashes to its own [`DirCacheKey::token`] text rather than deriving `Ord`/`Hash`: [`FsPath`] and
/// [`SortSpec`] are `Eq` but not ordered, and the cache wants one cheap comparable key, not four
/// partially-ordered ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirCacheKey {
    /// The listed directory in store coordinates (`FsPath`, so an archive listing is keyable).
    pub store_root: FsPath,
    /// Requested cursor, `None` = first page.
    pub cursor: Option<Cursor>,
    /// Requested (clamped) page size.
    pub limit: usize,
    /// Sort column + direction.
    pub sort: SortSpec,
    /// The flat-listing mode. Part of the key because **a flat page must never be served to a
    /// non-flat request** — the row sets are different, not just ordered differently.
    pub flat: FlatMode,
}

impl DirCacheKey {
    /// The one-to-one text form of the key: `DirToken | cursor | limit | sort`.
    ///
    /// `DirToken`'s grammar escapes `|` inside the path, so the join cannot be forged by a filename, and
    /// two different keys can never produce the same text.
    #[must_use]
    pub fn token(&self) -> String {
        let cursor = self.cursor.map_or(String::new(), |c| c.encode());
        format!(
            "{}|{}|{}|{:?}/{}|{:?}",
            self.store_root.dir_token(),
            cursor,
            self.limit,
            self.sort.column,
            if self.sort.descending { "desc" } else { "asc" },
            self.flat
        )
    }
}

/// A bounded LRU cache: insertion-order map plus a recency tick per entry (plan §5.6's `BoundedCache`).
/// Both caches here are small, so the eviction scan is a `BTreeMap` walk, not an extra linked list.
#[derive(Debug)]
pub struct BoundedCache<K, V> {
    cap: usize,
    entries: BTreeMap<K, CacheEntry<V>>,
    clock: u64,
    hits: u64,
    misses: u64,
}

#[derive(Debug)]
struct CacheEntry<V> {
    tick: u64,
    value: V,
}

impl<K, V> BoundedCache<K, V>
where
    K: Ord + Clone,
{
    /// A cache holding at most `cap` entries (at least one).
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: BTreeMap::new(),
            clock: 0,
            hits: 0,
            misses: 0,
        }
    }

    /// Look up and refresh recency, counting a hit/miss.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let found = self.entries.contains_key(key);
        if found {
            self.hits += 1;
            self.clock += 1;
            let tick = self.clock;
            // `BTreeMap::get_mut` cannot touch a sibling field, and the key is already known present.
            if let Some(entry) = self.entries.get_mut(key) {
                entry.tick = tick;
                return Some(&mut entry.value);
            }
            None
        } else {
            self.misses += 1;
            None
        }
    }

    /// Read-only lookup (no recency, no counters).
    #[must_use]
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|e| &e.value)
    }

    /// Insert, evicting least-recently-used entries past the cap.
    pub fn insert(&mut self, key: K, value: V) {
        self.clock += 1;
        let tick = self.clock;
        self.entries.insert(key, CacheEntry { tick, value });
        while self.entries.len() > self.cap {
            let lru = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone());
            match lru {
                Some(k) => {
                    self.entries.remove(&k);
                }
                None => break,
            }
        }
    }

    /// Remove every key for which `pred` answers `true`. Returns how many went.
    pub fn retain_keys(&mut self, mut pred: impl FnMut(&K) -> bool) -> usize {
        let doomed: Vec<K> = self.entries.keys().filter(|k| pred(k)).cloned().collect();
        let n = doomed.len();
        for k in doomed {
            self.entries.remove(&k);
        }
        n
    }

    /// Remove every entry for which `pred` answers `true`, value included.
    ///
    /// The two-argument form is what `invalidate` needs: it decides on the *listed path*, which the
    /// cache key holds only as a token string.
    pub fn retain_where(&mut self, mut pred: impl FnMut(&K, &V) -> bool) -> usize {
        let doomed: Vec<K> = self
            .entries
            .iter()
            .filter(|(k, e)| pred(k, &e.value))
            .map(|(k, _)| k.clone())
            .collect();
        let n = doomed.len();
        for k in doomed {
            self.entries.remove(&k);
        }
        n
    }

    /// Read-only iteration.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, e)| (k, &e.value))
    }

    /// `true` when nothing is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entry count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Drop everything, returning the number removed.
    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        n
    }

    /// Hit/miss counters.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }
}

/// A cached size answer: the `/api/dir/size` payload minus its `status` (which the port expresses as
/// a `Result`), and the `folder_sizes` row of plan §5.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirSizeStat {
    /// The directory that was walked (Go's `resolvedPath`).
    pub path: AbsPath,
    /// Sum of the sizes of the files beneath it, links included by their *link* size (Go's
    /// `api/dir.go:388-397` walks `d.Info()`, which is `lstat`).
    pub bytes: u64,
    /// How many non-directory entries the walk counted.
    pub files_count: u64,
}

impl DirSizeStat {
    /// The `(size, files_count)` pair Go's handler answered with.
    #[must_use]
    pub const fn to_wire_pair(&self) -> (u64, u64) {
        (self.bytes, self.files_count)
    }

    /// The typed pair the UI renders, where `files` is never an honest `0`
    /// ([`crate::metrics::FileSizes`], plan §2.4's `(undefined files)` row).
    #[must_use]
    pub const fn sizes(&self) -> crate::metrics::FileSizes {
        crate::metrics::FileSizes {
            bytes: self.bytes,
            files: Some(self.files_count),
        }
    }
}

// --------------------------------------------------------------------------------------- the walk

/// How far a size walk may go.
///
/// **The default is uncapped, and that is deliberate.** [`crate::limits::MAX_WALK_FILES`] is Go's
/// *flat-listing* cap (`api/dir.go:132`, proven by `dir-flat-cap.json`), and the measured
/// `dir-size-root.json` walk counted 11 235 files — above it. Reusing the listing cap here would
/// change the number the golden pins, so the size walk's own bound is a caller choice; pass
/// `Some(limits.flat_walk_cap)` to have one and get
/// [`CoreError::CapacityExceeded`] rather than a quietly wrong total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirSizeOpts {
    /// Maximum entries the walk may visit before it refuses (see the type docs).
    pub walk_cap: Option<usize>,
    /// Report progress every this many items (the walk's throttle, on top of [`Progress`]'s).
    pub progress_every: u64,
    /// Credit a child directory that already has a clean row instead of reading it (§8.2).
    ///
    /// Both values are wanted, which is why this is a flag and not a policy. `true` (the default,
    /// and what every caller in the app uses) is the *cached* measurement: the fast path the feature
    /// exists for, and safe — a clean row is a subtree this process measured and has not mutated
    /// since (§2), so the total is the same number the walk would compute from disk: a prune changes
    /// the *reads*, never the answer. `false` is the *fresh* measurement: every directory beneath
    /// the root is re-read and re-`lstat`ed, and no row is believed. That is what a repair needs —
    /// `Folder size ▸ Recalculate` (§2's manual repair, §16 step 7) and the `dir-size-*.json` parity
    /// gate must be able to re-measure a directory whose *children* have rows, and a pruning walk
    /// cannot: a child row would be credited rather than read, so the one row the caller distrusts is
    /// exactly the one that would not be re-measured.
    ///
    /// The flag is about **trust**, not correctness. The arithmetic, the fan-out, the flags written
    /// and §8.2's "never prune on a `F_PARTIAL` row" rule are the same either way; a walk with this
    /// `false` writes exactly the rows a cold walk writes, `F_FROM_CACHE` included (§8.2 says the
    /// flag marks a total that took a shortcut, and this walk takes none).
    pub prune: bool,
}

impl Default for DirSizeOpts {
    fn default() -> Self {
        Self {
            walk_cap: None,
            progress_every: 256,
            // The cached walk: every current caller's behaviour, unchanged by adding the field.
            prune: true,
        }
    }
}

/// Sink the size walk reports through, so `services/` does not have to name the job type it is called
/// with: `Session` passes [`crate::jobs::Progress`] (which implements this), a test passes a recorder.
pub trait DirSizeSink: Send + Sync {
    /// `items` entries visited, `bytes` accumulated so far, `current` the last name seen (`""` at the
    /// end of a walk).
    fn report(&self, items: u64, bytes: u64, current: &str);
}

impl DirSizeSink for crate::jobs::Progress {
    fn report(&self, items: u64, bytes: u64, current: &str) {
        let name = (!current.is_empty()).then(|| current.to_string());
        // `set`, not `add`: the walk's numbers are cumulative already, and adding cumulative totals
        // every 256 items would quadratically overstate the progress bar.
        crate::jobs::Progress::set(self, bytes, items, name);
    }
}

/// A sink that drops everything (a cached-path read that has no listener).
#[derive(Clone, Copy, Debug, Default)]
pub struct SilentSink;

impl DirSizeSink for SilentSink {
    fn report(&self, _items: u64, _bytes: u64, _current: &str) {}
}

/// A sink that keeps only the final counters — what `dir_size_matches_go`'s cancellation test reads.
#[derive(Debug, Default)]
pub struct RecordingSink {
    /// Every report, in order.
    pub reports: std::sync::Mutex<Vec<(u64, u64, String)>>,
}

impl DirSizeSink for RecordingSink {
    fn report(&self, items: u64, bytes: u64, current: &str) {
        let mut guard = self
            .reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push((items, bytes, current.to_string()));
    }
}

// --------------------------------------------------------------------------------------- the service

/// The directory service: listing, the two caches, and the invalidation queue.
///
/// No `Debug`: the source is `dyn FsSource` (a filesystem, or a test's in-memory tree) and neither can
/// print anything meaningful.
pub struct DirService {
    source: Arc<dyn FsSource>,
    limits: Arc<Limits>,
    /// The folder-size cache (`docs/size-cache-design.md` §7): the one owner of every cached
    /// directory total. `DirService` used to hold its own 4 096-row `BoundedCache` of
    /// [`DirSizeStat`], which was a second, memory-only answer to the same question — and the
    /// listing's `files_count` and `Session::cached_dir_sizes` now both read from here, so a
    /// walked directory is one answer, durable, in one place.
    sizes: Arc<SizeService>,
    inner: std::sync::Mutex<DirInner>,
}

struct DirInner {
    pages: BoundedCache<String, DirPageValue>,
    /// Paths invalidated but not yet announced, keyed by token so repeats collapse (plan F2).
    pending: BTreeMap<String, PendingChange>,
    /// The coalescing window.
    coalesce: Duration,
}

#[derive(Clone, Debug)]
struct PendingChange {
    path: FsPath,
    first_seen: Instant,
    count: u32,
    cause: ChangeCause,
    origin: Option<Origin>,
}

impl DirService {
    /// A service over `source` with `limits` and the session's size cache, using the default
    /// page-cache capacity.
    #[must_use]
    pub fn new(source: Arc<dyn FsSource>, limits: Arc<Limits>, sizes: Arc<SizeService>) -> Self {
        Self::with_capacity(source, limits, sizes, 64)
    }

    /// As [`Self::new`], with an explicit page-cache capacity and the plan's coalescing window.
    #[must_use]
    pub fn with_capacity(
        source: Arc<dyn FsSource>,
        limits: Arc<Limits>,
        sizes: Arc<SizeService>,
        page_cache_cap: usize,
    ) -> Self {
        Self {
            source,
            limits,
            sizes,
            inner: std::sync::Mutex::new(DirInner {
                pages: BoundedCache::new(page_cache_cap),
                pending: BTreeMap::new(),
                coalesce: PROGRESS_THROTTLE,
            }),
        }
    }

    /// The size cache this listing resolves `files_count` from. `Session` owns the same `Arc`.
    #[must_use]
    pub fn sizes(&self) -> &Arc<SizeService> {
        &self.sizes
    }

    /// The configured limits.
    #[must_use]
    pub fn limits(&self) -> &Arc<Limits> {
        &self.limits
    }

    /// The filesystem source, for callers (the size walk, step 9's ops) that need it.
    #[must_use]
    pub fn source(&self) -> &Arc<dyn FsSource> {
        &self.source
    }

    /// One page of a listing, from the cache when it is fresh.
    ///
    /// Synchronous by contract: one `readdir` of one directory is plan §4.1's definition of a read that
    /// may run on the caller's thread ("they never block longer than one directory"). A cold archive
    /// manifest and a flat walk are jobs — step 13 and step 9 route those through `Session::page_dir`,
    /// which asks [`Self::cached_page`] first and spawns only when the cache cannot answer.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] when the directory is gone, [`CoreError::PermissionDenied`] when it
    /// cannot be read, [`CoreError::NotADir`] when it is a file, [`CoreError::VfsReadOnly`] when the
    /// path names an archive store (that is the archive service's listing, not this one).
    pub fn page(&self, req: &ListDir) -> Result<Arc<DirPage>, CoreError> {
        self.page_with_cancel(req, &CancelToken::new())
    }

    /// [`Self::page`] with the caller's cancel token — the form a job body calls, because a flat walk
    /// of a 10 000-entry tree is plan §4.1's definition of a read that must be interruptible.
    ///
    /// # Errors
    /// As [`Self::page`], plus [`CoreError::Cancelled`].
    pub fn page_with_cancel(
        &self,
        req: &ListDir,
        cancel: &CancelToken,
    ) -> Result<Arc<DirPage>, CoreError> {
        let key = self.key_for(req);
        let now = Instant::now();
        if let Some(hit) = self.fresh_page(&key, now) {
            return Ok(hit);
        }
        let page = Arc::new(
            self.read_page_flat(&req.path, req.cursor, key.limit, req.sort, req.flat, cancel)?,
        );
        let tier = DirCacheTier::for_entry_count(page.total_count);
        let ttl = self.limits.dir_cache_ttls[tier_index(tier)];
        let mut inner = lock(&self.inner);
        inner.pages.insert(
            key.token(),
            DirPageValue {
                store_root: req.path.clone(),
                page: Arc::clone(&page),
                fetched_at: now,
                invalidate_at: now + ttl,
                hits: 0,
                tier,
            },
        );
        drop(inner);
        Ok(page)
    }

    /// A cached page for `req`, `None` when it must be re-read.
    #[must_use]
    pub fn cached_page(&self, req: &ListDir) -> Option<Arc<DirPage>> {
        let key = self.key_for(req);
        self.fresh_page(&key, Instant::now())
    }

    fn key_for(&self, req: &ListDir) -> DirCacheKey {
        DirCacheKey {
            store_root: req.path.clone(),
            cursor: req.cursor,
            limit: self.limits.page_size(Some(req.limit)),
            sort: req.sort,
            flat: req.flat,
        }
    }

    fn fresh_page(&self, key: &DirCacheKey, now: Instant) -> Option<Arc<DirPage>> {
        let token = key.token();
        let mut inner = lock(&self.inner);
        let stale = inner
            .pages
            .peek(&token)
            .is_some_and(|v| v.invalidate_at < now);
        if stale {
            // An expired entry must not be served, and must not shadow the re-read: drop it.
            inner.pages.retain_keys(|k| *k == token);
            return None;
        }
        inner.pages.get_mut(&token).map(|v| {
            v.hits += 1;
            Arc::clone(&v.page)
        })
    }

    /// Read and page one directory, ignoring the cache.
    ///
    /// The Go algorithm, entry for entry (`api/dir.go:96-281`): read names, `stat` everything when the
    /// sort needs it, sort dirs-first, paginate, then `stat` the page window for the rows.
    ///
    /// # Errors
    /// As [`Self::page`].
    pub fn read_page(
        &self,
        path: &FsPath,
        cursor: Option<Cursor>,
        limit: usize,
        sort: SortSpec,
    ) -> Result<DirPage, CoreError> {
        self.read_page_flat(
            path,
            cursor,
            limit,
            sort,
            FlatMode::Off,
            &CancelToken::new(),
        )
    }

    /// [`Self::read_page`] plus the flat-listing mode and the cancel token.
    ///
    /// A flat request walks the tree ([`Self::walk_flat`]) and then does *exactly* what the plain
    /// listing does with the rows: the same [`sort_rows`] comparator over the base name (dirs first),
    /// the same pagination, the same page-window `lstat` for `mode`. That is what makes Go's
    /// `dir-flat-*.json` order — `d0`, `d0/d1`, `d0/d1/d2…` by base name, not by `rel_path` — fall out
    /// of the code rather than out of a special case.
    ///
    /// # Errors
    /// As [`Self::read_page`], plus [`CoreError::Cancelled`].
    pub fn read_page_flat(
        &self,
        path: &FsPath,
        cursor: Option<Cursor>,
        limit: usize,
        sort: SortSpec,
        flat: FlatMode,
        cancel: &CancelToken,
    ) -> Result<DirPage, CoreError> {
        let host = require_local(path)?;
        let meta = self.source.lstat(host.as_path()).map_err(|_| {
            // An entry the OS refuses gets its cached rows dropped (a directory deleted
            // outside the session must not leave a `F_SUBTREE_KNOWN` row for a subtree
            // nothing can reach), and the guard in `note_missing` makes the repeat visits
            // free: after the first drop the cache no longer knows the path, so every
            // later `NotFound` costs reads only.
            self.sizes.note_missing(&host);
            CoreError::NotFound {
                path: path.to_string(),
                source_path: Some(host.to_string_lossy()),
            }
        })?;
        if !(meta.kind.is_navigable_dir() || meta.kind.is_symlink()) {
            // Go: `if !info.IsDir() { 400 "Path is not a directory" }` (`api/dir.go:98-101`), where
            // `info` is `os.Stat` — so a *symlinked* directory passes, as it must. `FsSource::lstat`
            // answers the *link* (a directory behind a link is `Symlink`, not `Dir`), so the link
            // kind is let through the gate and `read_dir` below — which follows the link, exactly
            // as Go's `os.Stat` did — is the arbiter: a link to a directory lists, a link to a
            // file (or to nothing) fails the read and the caller shows the refusal.
            return Err(CoreError::NotADir {
                path: path.to_string(),
            });
        }
        let mut rows: Vec<Row> = if flat.is_flat() {
            let (rows, _stats) = self.walk_flat(&host, self.limits.flat_walk_cap, flat, cancel)?;
            rows
        } else {
            self.source
                .read_dir(&host)?
                .into_iter()
                .map(Row::at)
                .collect()
        };
        let needs_stats = matches!(sort.column, SortColumn::Size | SortColumn::Date);
        if needs_stats {
            // Go stats the whole row set only when the sort column needs it (`api/dir.go:166-171`
            // for the flat branch, `:186-196` for the plain one); the page window is re-statted below
            // either way, for `mode`.
            for row in &mut rows {
                row.info = self.stat_at(&host, &row.rel).ok();
            }
        }
        sort_rows(&mut rows, sort);
        let total_count = rows.len();
        let start = cursor.unwrap_or(Cursor::FIRST);
        let (page_rows, next, has_more) = cursor::page(rows.as_slice(), start, limit);
        // §10.1: the page's directory keys are resolved here, once, for the *window* — not for the
        // whole row set a flat walk produced. A page of plain files costs no cache work at all.
        let sizes = self.page_sizes(&host, page_rows);
        let entries: Vec<FileEntry> = page_rows
            .iter()
            .zip(sizes)
            .map(|(row, size)| self.build_entry(path, &host, row, flat.is_flat(), size))
            .collect();
        let loaded_so_far = usize::try_from(
            start
                .0
                .saturating_add(u64::try_from(entries.len()).unwrap_or(u64::MAX)),
        )
        .unwrap_or(total_count)
        .min(total_count);
        Ok(DirPage {
            path: path.clone(),
            entries,
            cursor: next,
            has_more,
            total_count,
            loaded_so_far,
        })
    }

    /// The `entry.Info()` half, which may fail: the caller then builds the degraded row.
    fn stat_at(&self, host: &AbsPath, rel: &str) -> Result<InfoEntry, CoreError> {
        let path = host.join_rel(rel)?;
        self.source.lstat(path.as_path())
    }

    /// The cached size rows for one page window, in row order, `None` for every row that is not a
    /// directory or has no row (§10.1: "one `sizes.resolve` for the page", and Go's behaviour of
    /// answering `files_count` only where `folder_sizes` had a row).
    ///
    /// The `AbsPath` each key is built from is the one [`Self::build_entry`] would have computed,
    /// so the join happens once per row here and nowhere else. A window with no directory row
    /// returns without touching the cache: opening a directory of files must not cost a lookup.
    fn page_sizes(&self, host: &AbsPath, rows: &[Row]) -> Vec<Option<SizeRecord>> {
        let keys: Vec<Option<SizeKey>> = rows
            .iter()
            .map(|row| {
                row.dirent
                    .kind()
                    .is_dir()
                    .then(|| host.join_rel(&row.rel).ok())
                    .flatten()
                    .map(|dir| SizeKey::host(&dir))
            })
            .collect();
        let asked: Vec<&SizeKey> = keys.iter().flatten().collect();
        if asked.is_empty() {
            return (0..rows.len()).map(|_| None).collect();
        }
        let answered = self.sizes.resolve(&asked);
        // `resolve` answers in order over the keys it was given, so the zip below is the stitch
        // back into the window: file rows take a `None`, directory rows consume one answer.
        let mut answered = answered.into_iter();
        keys.into_iter()
            .map(|key| match key {
                Some(_) => answered.next().flatten(),
                None => None,
            })
            .collect()
    }

    /// One row of the page window into its wire row.
    ///
    /// `size` is the row's cached directory total from [`Self::page_sizes`] — `None` for a file and
    /// for a directory nobody has walked — and it is the only reason `build_entry` reports a
    /// `files_count` at all (§10.1, `api/dir.go:249-257`).
    fn build_entry(
        &self,
        listing: &FsPath,
        host: &AbsPath,
        row: &Row,
        flat: bool,
        size: Option<SizeRecord>,
    ) -> FileEntry {
        // Go re-stats the page window unconditionally for the mode and preserves degraded rows.
        // `EntryStat` combines the target-aware dirent with the link metadata.
        let info = self.stat_at(host, &row.rel).ok();
        let entry_path = listing
            .join_rel(&row.rel)
            .unwrap_or_else(|_| listing.clone());
        // `rel_base` is the row itself for a plain listing, so `rel_path` comes out empty: Go fills
        // `rel_path` **only for a flat (recursive) listing** — `api/dir.go:141-149` sets it inside the
        // `flat=true` branch and leaves it `""` otherwise, which is why `dir-root.json` has no
        // `rel_path` key at all while `dir-flat-subdir.json` has `rel_path:"b"`.
        let rel_base = if flat {
            listing.clone()
        } else {
            entry_path.clone()
        };
        let stat = EntryStat::in_listing(entry_path.clone(), rel_base, row.dirent.clone(), info);
        // `files_count` is the one cache-shaped field on the wire, and `size` already resolved it
        // for this row (§10.1) — the row is never asked to look anything up.
        let files_count = size.map(|record| record.files);
        crate::entry::EntryBuilder::from_stat(&stat)
            .depth(row.depth)
            .files_count(files_count)
            .build()
    }

    /// The flat walk — `filepath.WalkDir` (`api/dir.go:132-180`), as an explicit stack.
    ///
    /// * **pre-order, per directory in lexical name order**, which is what `WalkDir` does and what makes
    ///   the *truncated* row set reproducible: a stack that popped directories in the wrong order would
    ///   drop a different 5 files than Go's walk did (`dir-flat-cap.json`).
    /// * a directory that will not read is **skipped, not an error** (Go's callback returns `nil` on
    ///   `walkErr`); the root itself is an error, because `read_page_flat` has already `lstat`ed it.
    /// * `no_folders` suppresses the directory *row* and still descends into it
    ///   (`api/dir.go:141-143` returns `nil`, not `SkipDir`) — that is why `dir-flat-nofolders.json`
    ///   still lists `b/c.txt`.
    /// * the cap is checked **after** the append (`api/dir.go:172-174`, `len(entries) >= limitWalk`), so a
    ///   walk that hit it kept exactly `cap` rows and `total_count == 10_000` with `has_more` true — the
    ///   cap is a row budget, not a refusal.
    /// * [`CancelToken::check`] runs per directory (and once up front), so a cancelled walk stops on a
    ///   directory boundary.
    pub(crate) fn walk_flat(
        &self,
        root: &AbsPath,
        cap: usize,
        mode: FlatMode,
        cancel: &CancelToken,
    ) -> Result<(Vec<Row>, WalkStats), CoreError> {
        let mut stats = WalkStats::default();
        let mut rows: Vec<Row> = Vec::new();
        cancel.check()?;
        let mut stack = vec![Frame::new(
            root.clone(),
            String::new(),
            self.source.read_dir(root)?,
        )];
        while let Some(frame) = stack.last_mut() {
            if frame.idx >= frame.names.len() {
                stack.pop();
                continue;
            }
            let entry = frame.names[frame.idx].clone();
            frame.idx += 1;
            let (parent, parent_rel) = (frame.path.clone(), frame.rel.clone());
            cancel.check()?;
            stats.visited += 1;
            let Ok(child) = parent.join(&entry.name) else {
                continue;
            };
            let rel = if parent_rel.is_empty() {
                entry.name.clone()
            } else {
                format!("{parent_rel}/{}", entry.name)
            };
            let is_dir = entry.kind().is_dir();
            if is_dir {
                stats.dirs += 1;
            }
            if mode.includes_dirs() || !is_dir {
                rows.push(Row::rel(entry, rel.clone()));
                stats.rows = rows.len();
                // After the append, as in Go: the kept count is what the cap bounds.
                if rows.len() >= cap {
                    stats.truncated = true;
                    return Ok((rows, stats));
                }
            }
            if is_dir && let Ok(names) = self.source.read_dir(&child) {
                stack.push(Frame::new(child, rel, names));
            }
        }
        stats.rows = rows.len();
        Ok((rows, stats))
    }

    // --------------------------------------------------------------------------------------- sizes

    /// Walk one directory tree, **fan out one row per directory, and prune on the rows that are
    /// already there** — design §8's frame walk, the thing §16 step 4 calls `dir_size_cached`.
    ///
    /// This is the same function the parity gate calls: the signature, the returned root total and
    /// the arithmetic are unchanged (§8.7 — `dir-size-*.json` still pins it, and the gate now asks
    /// for `prune: false` so those goldens are compared against a *fresh* disk measurement), and the
    /// frame stack is an implementation detail below the return value.
    ///
    /// * **Post-order emit (§8.1).** A [`SizeFrame`] owns its own `(bytes, files, dirs)`; when its
    ///   children are exhausted those numbers are final, so it writes its row and credits its
    ///   parent. Every row that reaches [`SizeService::record_walk`] is therefore a *complete*
    ///   subtree: a walk that is cancelled or capped mid-way leaves the finished rows behind (they
    ///   are true) and no half-frame, because a frame that has not finished is never emitted.
    ///   Rows travel in batches of [`SIZE_ROW_BATCH`] and the stack is the only other state — no
    ///   `map[string]DirSizeInfo` over the whole tree (`api/dir.go:375` is the thing not copied), so
    ///   **nothing is proportional to the number of directories**. What the stack *does* hold is one
    ///   `Vec<DirEntryLike>` plus one `Option<SizeRecord>` per **open** frame — the walk's frontier,
    ///   and the root's entry list is open until the root retires — so the bound is the depth plus
    ///   the widths along the open chain, at ~64 B per entry (measured: a 1 M-entry root holds a
    ///   63.9 MB deep copy for the walk's whole life, and a 1 M-*child-directory* root adds +144 MB
    ///   of `child_rows` temporaries and retained `cached` rows; a 100 k-entry folder, ~20 MB).
    ///   Bounded, not constant — the cheaper shape that would make it near-constant is named in
    ///   design §17.
    /// * **Prune (§8.2).** With [`DirSizeOpts::prune`] (the default) a child directory whose row is
    ///   present and *clean* is credited without being read; a row carrying [`F_PARTIAL`] is a lower
    ///   bound and is re-read (pruning on it would make one transient `EACCES` permanent). The
    ///   question for a frame's whole child list is one [`SizeService::lookup_many`], never one per
    ///   child (rev 2.1/F8). With the flag `false` neither the question nor the credit happens: the
    ///   walk re-measures everything, which is what a repair (`Recalculate`, §2) and the parity gate
    ///   need in order to distrust a *child* row rather than only their own root's.
    /// * **Cancellation** is checked at the flat walk's own boundaries: per item, and before each
    ///   directory read.
    /// * **§8.3**: nothing above the root is written — the root's own frame is the last one emitted
    ///   and `record_walk` drops anything outside `proof.root`'s subtree regardless.
    ///
    /// # Errors
    /// [`CoreError::NotFound`], [`CoreError::NotADir`], [`CoreError::Cancelled`],
    /// [`CoreError::CapacityExceeded`], or the source's own error.
    pub fn dir_size(
        &self,
        path: &AbsPath,
        opts: &DirSizeOpts,
        cancel: &CancelToken,
        progress: &dyn DirSizeSink,
    ) -> Result<DirSizeStat, CoreError> {
        let meta = self.source.lstat(path.as_path()).map_err(|_| {
            // Same rule as `read_page_flat`'s root gate: an entry the OS refuses gets its
            // cached rows dropped, and the guard in `note_missing` makes that free after
            // the first time.
            self.sizes.note_missing(path);
            CoreError::NotFound {
                path: path.to_string_lossy(),
                source_path: None,
            }
        })?;
        if !meta.kind.is_navigable_dir() {
            return Err(CoreError::NotADir {
                path: path.to_string_lossy(),
            });
        }
        // §8.4: the proof is captured *before* the first readdir, so a mutation that lands while
        // this walk is running costs the walk its rows instead of buying the cache a lie.
        let proof = self.sizes.proof(&SizeKey::host(path));
        // One timestamp for the whole fan-out: every row of one walk says when that walk ran.
        let walked_at = now_epoch_secs();
        let mut stack: Vec<SizeFrame> = vec![self.open_size_frame(path.clone(), opts.prune)];
        let mut rows: Vec<(SizeKey, SizeRecord)> = Vec::new();
        let mut visited: u64 = 0;
        // Files this walk *read*, which is the clock the progress throttle keeps. A pruned file is
        // not visited and must not move it: the throttle measures the work the walk is doing.
        let mut counted: u64 = 0;
        let mut last = String::new();
        // The root's answer, written the moment the root frame retires. A walk always ends that
        // way (the stack starts with the root and only empties when it pops), so the `0/0`
        // starting value is a formality the loop below overwrites.
        let mut root = DirSizeStat {
            path: path.clone(),
            bytes: 0,
            files_count: 0,
        };
        'walk: loop {
            // §8.1's post-order moment: retire every frame whose children are done, deepest first,
            // before taking another item. Chains of empty directories retire in one pass.
            while stack
                .last()
                .is_some_and(|frame| frame.next >= frame.entries.len())
            {
                // `last()` just said a frame is there; `pop` cannot disagree.
                let Some(frame) = stack.pop() else {
                    break 'walk;
                };
                let (record, was_root) = retire_size_frame(frame, &mut stack, walked_at, &mut rows);
                if rows.len() >= SIZE_ROW_BATCH {
                    self.flush_size_rows(&proof, &mut rows);
                }
                if was_root {
                    // The frame that just retired was the root's: its totals are the answer.
                    root.bytes = record.bytes;
                    root.files_count = record.files;
                    break 'walk;
                }
            }
            // One item of the top frame (the loop above guarantees it has one left).
            let Some(step) = stack.last_mut().and_then(SizeFrame::next_step) else {
                break 'walk;
            };
            // The flat walk's boundaries, unchanged: per item, before the item is looked at.
            if let Err(err) = cancel.check() {
                self.flush_size_rows(&proof, &mut rows);
                return Err(err);
            }
            visited += 1;
            if let Some(cap) = opts.walk_cap
                && usize::try_from(visited).unwrap_or(usize::MAX) > cap
            {
                self.flush_size_rows(&proof, &mut rows);
                return Err(CoreError::CapacityExceeded {
                    what: "dir_size walk",
                    limit: cap,
                });
            }
            last = step.name.clone();
            let Some(child) = step.child else {
                // A name the path layer refuses: lost, exactly as the flat walk lost it, and now
                // the row says so instead of silently losing the bytes (§2's "we lose it and say
                // so"). A lost *directory* also means a directory with no row, so not "known".
                if let Some(frame) = stack.last_mut() {
                    frame.lost_entry(step.is_dir);
                }
                continue;
            };
            if step.is_dir {
                // §8.2: a clean cached child is credited, not re-read — when the caller wants the
                // cached measurement at all (`DirSizeOpts::prune`). A `F_PARTIAL` row is a lower
                // bound, so it is re-walked even here — and if it is still unreadable its row is
                // rewritten with `F_PARTIAL` by the child frame itself.
                if opts.prune
                    && let Some(row) = step.hit.filter(|row| !row.has_flag(F_PARTIAL))
                {
                    if let Some(frame) = stack.last_mut() {
                        frame.prune_child(&row);
                    }
                    continue;
                }
                // The per-directory boundary the flat walk had before its `read_dir`.
                if let Err(err) = cancel.check() {
                    self.flush_size_rows(&proof, &mut rows);
                    return Err(err);
                }
                // §9.5: a child under a refused prefix gets no row, so promising "every child
                // directory has a row" (§6) would lie about it — a Size Tree scanning this frame
                // would silently miss that subtree. Its bytes are still counted: the refusal is about
                // caching, not about measuring.
                if self.sizes.is_denied(&SizeKey::host(&child))
                    && let Some(frame) = stack.last_mut()
                {
                    frame.known = false;
                }
                stack.push(self.open_size_frame(child, opts.prune));
                continue;
            }
            // A file: Go's `d.Info()` is an `lstat` (`api/dir.go:388-392`), and a refusal
            // contributes nothing to bytes *or* count — but it marks the frame partial, which is
            // the difference between a lower bound and a lie.
            let Ok(info) = self.source.lstat(child.as_path()) else {
                if let Some(frame) = stack.last_mut() {
                    frame.lost_entry(false);
                }
                continue;
            };
            if let Some(frame) = stack.last_mut() {
                frame.credit_file(u64::try_from(info.size()).unwrap_or(u64::MAX));
            }
            counted += 1;
            if counted.is_multiple_of(opts.progress_every.max(1)) {
                // The ROOT's running total, which a frame stack holds as the sum of its open
                // frames: every frame owns a disjoint slice of the root's subtree (its own files,
                // plus the children that already popped into it), so the sum is the root's total at
                // that instant — the same number the single-accumulator walk held after seeing the
                // same items. (The *sequence* of reports is not the old walk's: a LIFO stack of
                // pending directories visited the siblings in reverse, and this one goes depth-first
                // in readdir order. The value of `items` and of `bytes` at a given visited item is
                // the walk's own, as it always was; what is preserved is the contract of the two
                // fields.) Reporting only `stack[0].bytes` would lag every open child frame and print
                // `0 B` for a deep tree's whole first descent. `set`, not `add` — see
                // [`DirSizeSink`].
                let bytes = stack
                    .iter()
                    .fold(0u64, |sum, frame| sum.saturating_add(frame.bytes));
                progress.report(visited, bytes, &last);
            }
        }
        progress.report(visited, root.bytes, &last);
        // Whatever is left in the batch is complete and goes with the rest (§8.1: the last flush
        // is the root's own row).
        self.flush_size_rows(&proof, &mut rows);
        Ok(root)
    }

    /// Hand the accumulated rows to the size cache and reset the accumulator (§8.1's batch).
    ///
    /// Called on the normal end, every [`SIZE_ROW_BATCH`] rows, and on the cancel/cap error paths:
    /// a row is only ever handed over once its frame finished, so an abandoned walk still publishes
    /// the subtrees it truly measured and nothing else.
    fn flush_size_rows(&self, proof: &WalkProof, rows: &mut Vec<(SizeKey, SizeRecord)>) {
        if rows.is_empty() {
            return;
        }
        self.sizes.record_walk(proof, std::mem::take(rows));
    }

    /// Open one directory of the walk: its names, plus the cache's answer for its child
    /// directories (§8.2's one batched question per directory).
    ///
    /// `prune` is [`DirSizeOpts::prune`], and it decides whether the question is asked at all: a
    /// fresh-measurement walk (`false`) credits no row, so it does not go and read the cache either
    /// — one less batched lookup per directory, and no store transaction for an answer that would
    /// be thrown away.
    ///
    /// A directory that will not read opens empty and **partial**: it still gets its `0/0` row
    /// (§8.5, the golden database's `tree/noread-dir 0 0`), and it cannot claim
    /// [`F_SUBTREE_KNOWN`] because it never enumerated the children it would have to prove.
    fn open_size_frame(&self, dir: AbsPath, prune: bool) -> SizeFrame {
        let (entries, unreadable) = match self.source.read_dir(&dir) {
            // Go skips a subtree it cannot read (`api/dir.go:375-380`: the walk callback returns
            // nil on error), so an unreadable directory contributes nothing but is not an error.
            Ok(entries) => (entries, false),
            Err(_) => (Vec::new(), true),
        };
        let cached = if prune {
            self.child_rows(&dir, &entries)
        } else {
            Vec::new()
        };
        SizeFrame::open(dir, entries, cached, unreadable)
    }

    /// The cached rows of `entries`' directories, aligned with `entries` — **one**
    /// [`SizeService::lookup_many`] for the whole child list, so a cold 100 000-directory walk pays
    /// per *directory*, not per child (rev 2.1/F8). A directory with no child directory returns
    /// without asking at all, the same guard [`DirService::page_sizes`] uses for a page of files.
    fn child_rows(&self, dir: &AbsPath, entries: &[DirEntryLike]) -> Vec<Option<SizeRecord>> {
        let keys: Vec<Option<SizeKey>> = entries
            .iter()
            .map(|entry| {
                entry
                    .kind()
                    .is_dir()
                    .then(|| dir.join(&entry.name).ok())
                    .flatten()
                    .map(|child| SizeKey::host(&child))
            })
            .collect();
        let asked: Vec<&SizeKey> = keys.iter().flatten().collect();
        if asked.is_empty() {
            return Vec::new();
        }
        let answered = self.sizes.lookup_many(&asked);
        // `lookup_many` answers in order over the keys it was given, so the zip is the stitch back
        // into the child list (file rows take a `None`, directory rows consume one answer).
        let mut answered = answered.into_iter();
        keys.into_iter()
            .map(|key| match key {
                Some(_) => answered.next().flatten(),
                None => None,
            })
            .collect()
    }

    // -------------------------------------------------------------------------------- invalidation

    /// Say that `path`'s contents (or something under or above it) changed.
    ///
    /// `&FsPath`, so an archive member is nameable (plan §5.9). Cached pages go *immediately* — a
    /// coalescing window buys back staleness, which is the one thing a cache must never sell — and one
    /// [`EngineEvent::DirChanged`] is queued.
    pub fn invalidate(&self, path: &FsPath, cause: ChangeCause, origin: Option<Origin>) {
        let mut inner = lock(&self.inner);
        inner.pages.retain_where(|_, value| {
            let root = &value.store_root;
            *root == *path || root.starts_with(path) || path.starts_with(root)
        });
        let token = path.dir_token().to_string();
        let entry = inner.pending.entry(token).or_insert_with(|| PendingChange {
            path: path.clone(),
            first_seen: Instant::now(),
            count: 0,
            cause,
            origin,
        });
        entry.count += 1;
        // The most recent cause wins for the coalesced event: a watch-driven change that a local job
        // then repeated is a `LocalJob` change as far as the pane's spinner bookkeeping cares.
        if cause == ChangeCause::LocalJob {
            entry.cause = cause;
            entry.origin = origin;
        }
    }

    /// Release every invalidation whose coalescing window has elapsed: at most one
    /// [`EngineEvent::DirChanged`] per distinct path, however many invalidations that path received
    /// (plan F2 — a 2 000-file paste must not be 2 000 repaints).
    ///
    /// An invalidation younger than [`Self::coalesce_window`] is *held*, because the repeats that make a
    /// storm arrive inside one tick; releasing nothing for 50 ms and one event afterwards is the whole
    /// coalescing mechanism. [`Self::flush_invalidations`] is the end-of-job form that never holds.
    #[must_use]
    pub fn take_invalidations(&self) -> Vec<EngineEvent> {
        self.take_invalidations_at(Instant::now())
    }

    /// [`Self::take_invalidations`] with an injectable clock, so the window is testable without sleeping.
    #[must_use]
    pub fn take_invalidations_at(&self, now: Instant) -> Vec<EngineEvent> {
        let mut inner = lock(&self.inner);
        let window = inner.coalesce;
        let all = std::mem::take(&mut inner.pending);
        let mut held = BTreeMap::new();
        let mut out = Vec::new();
        for (token, change) in all {
            if now.duration_since(change.first_seen) >= window {
                out.push(EngineEvent::DirChanged {
                    path: change.path,
                    cause: change.cause,
                    origin: change.origin,
                });
            } else {
                held.insert(token, change);
            }
        }
        inner.pending = held;
        out
    }

    /// Release *everything*, ignoring the window: the shutdown and end-of-batch path.
    #[must_use]
    pub fn flush_invalidations(&self) -> Vec<EngineEvent> {
        let mut inner = lock(&self.inner);
        std::mem::take(&mut inner.pending)
            .values()
            .map(|p| EngineEvent::DirChanged {
                path: p.path.clone(),
                cause: p.cause,
                origin: p.origin,
            })
            .collect()
    }

    /// Anything waiting to be announced? `Session::wants_repaint` keeps the frame loop alive on this
    /// (plan F14: a held event is still an event on its way).
    #[must_use]
    pub fn has_pending_invalidations(&self) -> bool {
        !lock(&self.inner).pending.is_empty()
    }

    /// How many *distinct* paths are waiting to be announced, and how many invalidations those
    /// represent: the coalescing ratio, for a debug overlay.
    #[must_use]
    pub fn pending_invalidations(&self) -> (usize, u32) {
        let inner = lock(&self.inner);
        let raw = inner.pending.values().map(|p| p.count).sum();
        (inner.pending.len(), raw)
    }

    /// The coalescing window in force.
    #[must_use]
    pub fn coalesce_window(&self) -> Duration {
        lock(&self.inner).coalesce
    }

    /// Force every cached page to be stale: the `F5`/Refresh bypass, and the way the expiry test avoids
    /// sleeping for a TTL.
    pub fn expire_pages(&self) {
        let mut inner = lock(&self.inner);
        let keys: Vec<String> = inner.pages.iter().map(|(k, _)| k.clone()).collect();
        let past = Instant::now() - Duration::from_secs(1);
        for key in keys {
            if let Some(v) = inner.pages.get_mut(&key) {
                v.invalidate_at = past;
            }
        }
    }

    /// Discard every cached page (an `F5`/Refresh bypass, or a store-mode change).
    pub fn clear_page_cache(&self) -> usize {
        lock(&self.inner).pages.clear()
    }

    /// Cache counters, for the diagnostics pane.
    #[must_use]
    pub fn cache_stats(&self) -> DirCacheStats {
        let inner = lock(&self.inner);
        let (hits, misses) = inner.pages.counts();
        DirCacheStats {
            pages: inner.pages.len(),
            // The size cache is the service's, not the listing's (§7): the number here is the
            // mirror the listing reads, not the store's row count.
            sizes: self.sizes.mirror_len(),
            hits,
            misses,
        }
    }
}

/// The directory-cache counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirCacheStats {
    /// Cached pages.
    pub pages: usize,
    /// Size rows the cache service holds in memory (its mirror, not the store's row count —
    /// `crate::services::sizes::SizeService::mirror_len`).
    pub sizes: usize,
    /// Cache hits served.
    pub hits: u64,
    /// Reads the cache could not serve.
    pub misses: u64,
}

/// One pre-page row: the readdir half plus the optional stat half, plus where the row sits in the
/// listing. For a plain listing `rel` is the name and `depth` 0, which is what makes
/// [`DirService::build_entry`] one code path for both walks.
#[derive(Clone, Debug)]
pub struct Row {
    /// The `readdir` half (its `name` is the **base** name, which is what the sort compares).
    pub dirent: DirEntryLike,
    /// The stat half, filled only when the sort column needs it (`None` = not asked for, or it failed).
    pub info: Option<InfoEntry>,
    /// Listing-relative slash path (`rel_path` on the wire; the name for a plain listing).
    pub rel: String,
    /// `rel`'s separator count — Go's `depth` (`api/dir.go:153-160`), 0 for a top-level row.
    pub depth: i32,
}

impl Row {
    /// A row of a plain listing (or the walk's own first level): `rel` is the name.
    fn at(dirent: DirEntryLike) -> Self {
        let rel = dirent.file_name().to_string();
        Self {
            dirent,
            info: None,
            depth: 0,
            rel,
        }
    }

    /// A walked row, at its listing-relative path.
    fn rel(dirent: DirEntryLike, rel: String) -> Self {
        let depth = i32::try_from(rel.matches('/').count()).unwrap_or(i32::MAX);
        Self {
            dirent,
            info: None,
            depth,
            rel,
        }
    }
}

/// What a flat walk reports about itself (the counters a job summary and the tests read).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkStats {
    /// Rows kept — the number that becomes `total_count`.
    pub rows: usize,
    /// Directory entries seen, kept or not: `no_folders` suppresses rows, not directories.
    pub dirs: usize,
    /// Entries the walk looked at, including the rows it suppressed and the ones the cap cut off.
    pub visited: usize,
    /// The walk stopped because [`Limits::flat_walk_cap`] rows had been kept (`dir-flat-cap.json`).
    pub truncated: bool,
}

/// One open directory of the explicit walk stack, its names in Go's `os.ReadDir` order.
struct Frame {
    path: AbsPath,
    /// The directory's own listing-relative path (`""` for the root).
    rel: String,
    names: Vec<DirEntryLike>,
    idx: usize,
}

impl Frame {
    fn new(path: AbsPath, rel: String, mut names: Vec<DirEntryLike>) -> Self {
        // `WalkDir` sorts each directory's names lexically; the walk order *is* the truncation order.
        names.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            path,
            rel,
            names,
            idx: 0,
        }
    }
}

/// How many rows [`DirService::dir_size`] hands [`SizeService::record_walk`] at a time (§8.1:
/// batched writes, one service lock and one queue push per 1 024 directories, not per directory).
const SIZE_ROW_BATCH: usize = 1_024;

/// One open directory of the size walk (design §8's `SizeFrame`), the shape [`Frame`] has for the
/// flat listing walk.
///
/// A frame owns its own totals, which is the whole point: the flat stack the walk replaced had one
/// accumulator for the root, so no directory but the root ever had a number that was *its* own, and
/// there was no moment at which a directory's total was final. There is one now — when `next` passes
/// `entries`.
struct SizeFrame {
    /// The directory. Its row's key, and the parent of every child name.
    dir: AbsPath,
    /// Σ `lstat().st_size` credited *here*: the frame's own files, plus every child frame that has
    /// retired or pruned into it. Directories add no bytes of their own (Go's rule, §15).
    bytes: u64,
    /// Non-directory entries credited, same ownership.
    files: u64,
    /// Descendant directories in this subtree, the pruned ones included with their own descendants
    /// (§8.2's `dirs` is what the Size Tree reads to answer "fully cached?").
    dirs: u32,
    /// The `readdir` answer, in the order the source gave it (the size walk never sorts: order
    /// decides nothing the goldens pin, and `Frame`'s sort exists only because truncation depends
    /// on it there).
    entries: Vec<DirEntryLike>,
    /// The cache's answer for each child directory, aligned with `entries` (empty when the
    /// directory has no child directory, which is the common case and costs no lookup).
    cached: Vec<Option<SizeRecord>>,
    /// The next `entries` index to handle.
    next: usize,
    /// Something was lost on the way into `bytes`: this frame's own `read_dir` failed, a file would
    /// not `lstat`, or a name the path layer refused — so `bytes` is a **lower bound** (§8.2). The
    /// fourth case §8.2 lists, a total credited from a child's *partial* row, cannot happen: a
    /// partial row is re-read rather than pruned on, which is the whole point of the flag.
    partial: bool,
    /// Every descendant directory of this frame has a row of its own — the children read here, and
    /// each of *them* known (§6's "recursively"; see [`SizeFrame::credit_child`] for why that is
    /// the honest reading and not the local one). Two things clear it rather than assume it: a child
    /// the walk could not enumerate (its own children therefore have no rows), and a child under a
    /// §9.5 refused prefix, whose row `SizeService::record_walk` is about to drop — the walk asks
    /// [`SizeService::is_denied`] before it descends precisely so this flag stays true to its name.
    known: bool,
    /// This frame's own total took at least one shortcut (§8.2 pruned a child instead of reading
    /// it).
    from_cache: bool,
}

/// One entry of a frame, taken *out* of the frame so the stack is free to grow or shrink while the
/// entry is being handled.
struct SizeStep {
    /// The entry's name, for the progress line.
    name: String,
    /// The readdir kind's answer (`EntryKind::Dir` only: a link to a directory is a file at its
    /// link size, `api/dir.go:388-397`).
    is_dir: bool,
    /// The child path, or `None` when the path layer refused the name (a lost entry).
    child: Option<AbsPath>,
    /// The cache's row for this child directory, if it had one (`F_PARTIAL` included: the caller
    /// decides, §8.2).
    hit: Option<SizeRecord>,
}

impl SizeFrame {
    /// A frame over `dir`'s names. `unreadable` is the `read_dir` failure that leaves the frame
    /// empty: it still gets a row, and that row says it is not the whole story (§8.5).
    fn open(
        dir: AbsPath,
        entries: Vec<DirEntryLike>,
        cached: Vec<Option<SizeRecord>>,
        unreadable: bool,
    ) -> Self {
        Self {
            dir,
            bytes: 0,
            files: 0,
            dirs: 0,
            entries,
            cached,
            next: 0,
            partial: unreadable,
            known: !unreadable,
            from_cache: false,
        }
    }

    /// The next entry to handle, or `None` when the frame has none left — which is exactly the
    /// condition for retiring it (§8.1).
    fn next_step(&mut self) -> Option<SizeStep> {
        let entry = self.entries.get(self.next)?;
        let name = entry.name.clone();
        let is_dir = entry.kind().is_dir();
        let hit = self.cached.get(self.next).copied().flatten();
        let child = self.dir.join(&name).ok();
        self.next += 1;
        Some(SizeStep {
            name,
            is_dir,
            child,
            hit,
        })
    }

    /// An entry the walk could not use: a file Go would lose silently (`api/dir.go:388-392`,
    /// `d.Info()` failed) or a name the path layer refused. The total loses it and the row says so —
    /// but only a lost *directory* breaks the promise that every descendant has a row, because a
    /// lost file is not a directory, and `F_SUBTREE_KNOWN` is about directories. (An unreadable
    /// child *directory* is not this path: it opens its own frame, and that frame says it is
    /// partial and not known.)
    fn lost_entry(&mut self, is_dir: bool) {
        self.partial = true;
        if is_dir {
            self.known = false;
        }
    }

    /// One file this frame read (§15: bytes from the `lstat`, and the count goes up with it).
    fn credit_file(&mut self, size: u64) {
        self.bytes = self.bytes.saturating_add(size);
        self.files = self.files.saturating_add(1);
    }

    /// §8.2's prune: a child directory that already has a **clean** row is credited without being
    /// read. `row.dirs` is that child's descendants, so this frame gains the child itself plus what
    /// the child's row counted under it.
    ///
    /// A row carrying `F_PARTIAL` never reaches here (the caller re-reads it), which is why the
    /// credit does not have to propagate `partial` — and the reason it must never be pruned on is
    /// that a partial row is a lower bound: believing it once would make a transient `EACCES`
    /// permanent.
    fn prune_child(&mut self, row: &SizeRecord) {
        self.bytes = self.bytes.saturating_add(row.bytes);
        self.files = self.files.saturating_add(row.files);
        // `1 + row.dirs` as two saturating steps: a row whose `dirs` is `u32::MAX` (a corrupt or
        // hand-written one) must not panic the walk on an addition overflow.
        self.dirs = self.dirs.saturating_add(1).saturating_add(row.dirs);
        // The child's subtree is only as complete as its own row claims (§6).
        self.known &= row.has_flag(F_SUBTREE_KNOWN);
        self.from_cache = true;
    }

    /// A retired child frame, credited into its parent. The child is a descendant directory and got
    /// its row, so it counts in `dirs` even when it could not be read (§8.5's `0/0` row).
    fn credit_child(&mut self, child: &SizeFrame) {
        self.bytes = self.bytes.saturating_add(child.bytes);
        self.files = self.files.saturating_add(child.files);
        self.dirs = self.dirs.saturating_add(1).saturating_add(child.dirs);
        // §8.2: `F_PARTIAL` propagates upward into *every* ancestor, so a total that lost a child is
        // never believed as exact anywhere above the loss.
        self.partial |= child.partial;
        // §6 read literally — "every child directory has a row, **recursively**". A child that
        // could not be read is *handled* in §8.6's sense (it has a row saying so, so the parent
        // need not walk it), but its own children have no rows, so a prefix scan of the parent is
        // not a complete picture and the parent cannot promise one. `known` therefore ANDs rather
        // than merely asking "did I get a row for each child".
        self.known &= child.known;
    }

    /// The row's flags. `F_FROM_CACHE` is **not** propagated upward on purpose: it says which
    /// directory took a shortcut, so a scan of a walked tree can tell the skipped directories apart
    /// from the re-read ones; the ancestors of a shortcut took their own decision, and a flag that
    /// smeared upward would say "this total is assembled" for a directory that was read whole.
    /// Nothing prunes or invalidates on `F_FROM_CACHE` (§8.2 prunes on the *absence* of
    /// `F_PARTIAL`), so keeping it local costs nothing and buys provenance.
    const fn flags(&self) -> u16 {
        let mut flags = 0u16;
        if self.partial {
            flags |= F_PARTIAL;
        }
        if self.known {
            flags |= F_SUBTREE_KNOWN;
        }
        if self.from_cache {
            flags |= F_FROM_CACHE;
        }
        flags
    }
}

/// §8.1's emit: the frame's children are exhausted, so its numbers are final. Write its row, credit
/// the parent, and say whether this was the root (which ends the walk).
///
/// This is the only place a row is produced, and it is reached only from a finished frame — which
/// is what makes "a cancelled walk leaves no half-measured row" a property of the shape rather than
/// of a cleanup path: a frame that did not finish is simply never retired, so it never gets a row
/// and never sets `F_SUBTREE_KNOWN`.
fn retire_size_frame(
    frame: SizeFrame,
    stack: &mut [SizeFrame],
    walked_at: i64,
    rows: &mut Vec<(SizeKey, SizeRecord)>,
) -> (SizeRecord, bool) {
    let record = SizeRecord {
        bytes: frame.bytes,
        files: frame.files,
        dirs: frame.dirs,
        walked_at,
        flags: frame.flags(),
    };
    let was_root = match stack.last_mut() {
        Some(parent) => {
            parent.credit_child(&frame);
            false
        }
        None => true,
    };
    rows.push((SizeKey::host(&frame.dir), record));
    (record, was_root)
}

impl Row {
    fn is_dir(&self) -> bool {
        self.dirent.kind().is_navigable_dir()
    }
}

/// The listing order reads a pre-projection row through the same comparator a wire row uses
/// ([`crate::services::sort::SortRow`]), which is what keeps a page boundary and a header click in
/// agreement (plan §5.8: "re-sorts locally **without a refetch**").
impl crate::services::sort::SortRow for Row {
    fn sort_name(&self) -> String {
        self.dirent.file_name().to_lowercase()
    }

    fn raw_name(&self) -> &str {
        self.dirent.file_name()
    }

    fn is_dir(&self) -> bool {
        Row::is_dir(self)
    }

    fn sort_size(&self) -> i64 {
        size_of(self)
    }

    fn sort_mtime(&self) -> i64 {
        mtime_of(self)
    }
}

/// The listing must be a filesystem path to be read here; an archive path belongs to the archive
/// service, and this is plan §4.2's "one remaining `match` on `FsPath::Archive` in the dispatcher".
fn require_local(path: &FsPath) -> Result<AbsPath, CoreError> {
    if path.store.is_archive() {
        return Err(CoreError::VfsReadOnly {
            path: path.to_string(),
        });
    }
    path.host_abs().ok_or_else(|| CoreError::InvalidPath {
        raw: path.to_string(),
        reason: crate::error::PathReject::Relative,
    })
}

/// Go's `sortEntries` (`api/dir.go:286-320`): dirs first always, then the column.
///
/// Two documented differences from Go, both plan §6.2's kind of fix: the tiebreak on the raw name
/// makes the order deterministic (Go's `sort.Slice` is *unstable*, so equal sizes have no defined order
/// at all and a page boundary could show the same file twice), and reversing for `descending` reverses
/// **within** each class so the dirs-first invariant survives both directions
/// (`dir-sort-date-desc.json`).
fn sort_rows(rows: &mut [Row], sort: SortSpec) {
    crate::services::sort::sort_by(rows, sort);
}

fn size_of(row: &Row) -> i64 {
    row.info.as_ref().map_or(0, EntryLike::size)
}

fn mtime_of(row: &Row) -> i64 {
    row.info
        .as_ref()
        .and_then(|i| i.mtime_secs())
        .unwrap_or(GO_ZERO_TIME_UNIX)
}

fn tier_index(tier: DirCacheTier) -> usize {
    match tier {
        DirCacheTier::Small => 0,
        DirCacheTier::Mid => 1,
        DirCacheTier::Big => 2,
    }
}

/// Lock, ignoring poisoning: every field behind it is either fully updated or untouched, so one bad
/// job must not disable the cache for the session.
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// An in-memory source: the seam's whole point is that these tests never touch a disk. Interior
    /// mutable because the service holds the `Arc` while a test is still filling it in.
    #[derive(Default)]
    struct Fake {
        dirs: Mutex<BTreeMap<String, Vec<DirEntryLike>>>,
        stats: Mutex<BTreeMap<String, InfoEntry>>,
        reads: std::sync::atomic::AtomicU64,
    }

    impl Fake {
        fn new() -> Self {
            Self::default()
        }

        /// Add a directory and its contents (the entries are what `read_dir` will answer).
        fn add_dir(&self, path: &str, entries: Vec<DirEntryLike>) {
            self.dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.to_string(), entries);
        }

        /// Add a stat answer.
        fn add_stat(&self, path: &str, info: InfoEntry) {
            self.stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.to_string(), info);
        }

        /// A directory that stats as a directory, with `entries` inside it.
        fn add_tree(&self, path: &str, entries: Vec<DirEntryLike>) {
            self.add_stat(
                path,
                InfoEntry::new(path, EntryKind::Dir, 40, Some(1), Some(0o040755)),
            );
            self.add_dir(path, entries);
        }
    }

    impl FsSource for Fake {
        fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
            let _ = self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let guard = self
                .dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(&path.to_string_lossy())
                .cloned()
                .ok_or_else(|| CoreError::NotFound {
                    path: path.to_string_lossy(),
                    source_path: None,
                })
        }

        fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
            let guard = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(&path.display().to_string())
                .cloned()
                .ok_or_else(|| CoreError::NotFound {
                    path: path.display().to_string(),
                    source_path: None,
                })
        }
    }

    fn file(name: &str, size: i64, mtime: i64) -> (DirEntryLike, InfoEntry) {
        let dirent = DirEntryLike::new(name, EntryKind::File);
        let info = InfoEntry::new(name, EntryKind::File, size, Some(mtime), Some(0o100644));
        (dirent, info)
    }

    fn dir(name: &str) -> DirEntryLike {
        DirEntryLike::new(name, EntryKind::Dir)
    }

    /// The service over a fresh in-memory source and a **memory-only** size cache: every test's
    /// default, because `SizeService::memory_only` touches no file (§14) and a test that wants a
    /// row in the cache can hold the same `Arc` and `record_walk` into it.
    fn svc() -> (DirService, Arc<Fake>) {
        let fake = Arc::new(Fake::new());
        let limits = Arc::new(Limits::default());
        let sizes = SizeService::memory_only(&limits);
        let svc = DirService::new(fake.clone(), limits, sizes);
        (svc, fake)
    }

    fn abs(p: &str) -> AbsPath {
        AbsPath::from_path(p).expect("absolute")
    }

    /// The root gate follows the link, as Go's `os.Stat` did (what the guard's comment has always
    /// claimed): a symlinked root passes the kind gate, and the read — which the OS answers by
    /// following the link — is the arbiter. A link the read cannot answer for is refused *there*.
    #[test]
    fn a_symlinked_root_passes_the_gate_and_the_read_is_the_arbiter() {
        // (scoped: the `svc` binding shadows the `svc()` helper for the rest of the fn)
        {
            let (svc, fake) = svc();
            // `lstat` on a link answers the *link* (`Symlink`, not `Dir`) and `read_dir` answers the
            // target's rows — exactly what the OS seam does for a link to a directory.
            fake.add_stat(
                "/l",
                InfoEntry::new("l", EntryKind::Symlink, 7, Some(1), Some(0o120777)),
            );
            fake.add_dir("/l", vec![file("in", 3, 2).0]);
            fake.add_stat("/l/in", file("in", 3, 2).1);
            let page = svc
                .page(&ListDir::first(FsPath::fs("/l").unwrap()))
                .expect("a linked directory passes the gate");
            let names: Vec<&str> = page.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(
                names,
                vec!["in"],
                "the read followed the link to its target"
            );
        }

        {
            // A link whose read refuses (here: nothing behind the seam) is refused *by the read*,
            // not swallowed by the kind gate.
            let (svc, fake) = svc();
            fake.add_stat(
                "/bad",
                InfoEntry::new("bad", EntryKind::Symlink, 7, Some(1), Some(0o120777)),
            );
            let err = svc
                .page(&ListDir::first(FsPath::fs("/bad").unwrap()))
                .expect_err("the read is the arbiter");
            assert!(matches!(err, CoreError::NotFound { .. }), "{err:?}");
        }
    }

    #[test]
    fn listing_is_sorted_dirs_first_by_lowercased_name() {
        let (svc, fake) = svc();
        fake.add_dir(
            "/d",
            vec![file("b.txt", 10, 1).0, dir("Sub"), file("A.txt", 5, 2).0],
        );
        fake.add_stat(
            "/d",
            InfoEntry::new("d", EntryKind::Dir, 40, Some(1), Some(0o040755)),
        );
        fake.add_stat("/d/b.txt", file("b.txt", 10, 1).1);
        fake.add_stat("/d/A.txt", file("A.txt", 5, 2).1);
        fake.add_stat(
            "/d/Sub",
            InfoEntry::new("Sub", EntryKind::Dir, 60, Some(3), Some(0o040755)),
        );
        let page = svc
            .read_page(&FsPath::fs("/d").unwrap(), None, 10, SortSpec::DEFAULT_SORT)
            .expect("listing");
        let names: Vec<&str> = page.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["Sub", "A.txt", "b.txt"],
            "dirs first, then a lowercase compare"
        );
        assert_eq!(page.total_count, 3);
        assert_eq!(page.loaded_so_far, 3);
        assert!(!page.has_more);
        assert_eq!(page.cursor_wire(), Cursor::IS_LAST);
    }

    #[test]
    fn descending_keeps_dirs_first_and_pages_advance() {
        let (svc, fake) = svc();
        fake.add_dir(
            "/d",
            vec![
                file("a", 30, 1).0,
                file("b", 10, 2).0,
                file("c", 20, 3).0,
                dir("z"),
            ],
        );
        fake.add_stat(
            "/d",
            InfoEntry::new("d", EntryKind::Dir, 40, Some(1), Some(0o040755)),
        );
        for (entry, info) in [file("a", 30, 1), file("b", 10, 2), file("c", 20, 3)] {
            fake.add_stat(&format!("/d/{}", entry.name), info);
        }
        fake.add_stat(
            "/d/z",
            InfoEntry::new("z", EntryKind::Dir, 40, Some(0), Some(0o040755)),
        );
        let sort = SortSpec {
            column: SortColumn::Size,
            descending: true,
        };
        let page = svc
            .read_page(&FsPath::fs("/d").unwrap(), None, 2, sort)
            .expect("p1");
        assert_eq!(page.entries[0].name, "z", "the dir still leads");
        assert_eq!(page.entries[1].name, "a", "biggest file next");
        assert!(page.has_more);
        assert_eq!(page.cursor, Cursor(2));
        assert_eq!(page.cursor_wire(), "2");
        let p2 = svc
            .read_page(&FsPath::fs("/d").unwrap(), Some(Cursor(2)), 2, sort)
            .expect("p2");
        assert_eq!(p2.entries[0].name, "c");
        assert!(!p2.has_more);
        assert_eq!(p2.cursor_wire(), Cursor::IS_LAST);
    }

    #[test]
    fn a_row_that_cannot_be_statted_degrades_like_go() {
        let (svc, fake) = svc();
        // The readdir saw the name; the stat is refused — the `dir-perm-noexec.json` shape.
        fake.add_dir("/d", vec![dir("sub")]);
        fake.add_stat(
            "/d",
            InfoEntry::new("d", EntryKind::Dir, 40, Some(1), Some(0o040755)),
        );
        let page = svc
            .read_page(&FsPath::fs("/d").unwrap(), None, 10, SortSpec::DEFAULT_SORT)
            .expect("listing");
        let row = &page.entries[0];
        assert_eq!(row.mode, "unknown");
        assert_eq!(row.size, 0);
        assert!(
            row.is_dir,
            "the kind came from the readdir, not the failed stat"
        );
        // The typed form says "no mtime"; the *wire* form is Go's zero time (`dir-perm-noexec.json`'s
        // `mod_time: -62135596800`), which is what `contract_dirs` compares.
        assert!(row.mod_time.is_none());
        assert_eq!(
            crate::entry::datetime_to_unix(row.mod_time),
            GO_ZERO_TIME_UNIX
        );
    }

    #[test]
    fn the_second_page_hit_reads_the_directory_once() {
        let fake = Arc::new(Fake::new());
        fake.add_dir("/d", vec![file("a", 1, 1).0]);
        fake.add_stat(
            "/d",
            InfoEntry::new("d", EntryKind::Dir, 40, Some(1), Some(0o040755)),
        );
        fake.add_stat("/d/a", file("a", 1, 1).1);
        let counter = Arc::new(CountingSource::new(Arc::clone(&fake) as Arc<dyn FsSource>));
        let svc = DirService::new(
            Arc::clone(&counter) as Arc<dyn FsSource>,
            Arc::new(Limits::default()),
            SizeService::memory_only(&Limits::default()),
        );
        let req = ListDir::first(FsPath::fs("/d").unwrap());
        let first = svc.page(&req).expect("first read");
        let again = svc.page(&req).expect("cached read");
        assert!(Arc::ptr_eq(&first, &again), "the same Arc is served twice");
        assert_eq!(counter.reads(), 1, "one readdir for two page() calls");
        assert_eq!(svc.cache_stats().hits, 1);
        assert_eq!(svc.cache_stats().misses, 1);
        // An invalidation forces the re-read.
        svc.invalidate(&FsPath::fs("/d").unwrap(), ChangeCause::LocalJob, None);
        let _ = svc.page(&req).expect("third read");
        assert_eq!(counter.reads(), 2, "invalidation cleared the entry");
    }

    #[test]
    fn invalidation_drops_the_parent_and_the_subtree_too() {
        let (svc, fake) = svc();
        fake.add_tree("/d", vec![]);
        fake.add_tree("/d/sub", vec![]);
        let root = FsPath::fs("/d").unwrap();
        let sub = FsPath::fs("/d/sub").unwrap();
        svc.page(&ListDir::first(root.clone())).expect("root page");
        svc.page(&ListDir::first(sub.clone())).expect("sub page");
        assert_eq!(svc.cache_stats().pages, 2);
        // A change to a file inside `/d/sub` invalidates the sub listing and its parent's rows.
        svc.invalidate(&sub.join("f.txt").unwrap(), ChangeCause::Watcher, None);
        assert_eq!(
            svc.cache_stats().pages,
            0,
            "both the ancestor and the subtree entries went"
        );
    }

    #[test]
    fn repeated_invalidations_collapse_into_one_event() {
        let (svc, _fake) = svc();
        let p = FsPath::fs("/d").unwrap();
        for _ in 0..50 {
            svc.invalidate(&p, ChangeCause::LocalJob, Some(Origin(3)));
        }
        let (distinct, raw) = svc.pending_invalidations();
        assert_eq!((distinct, raw), (1, 50), "one path, fifty invalidations");
        // Still inside the window: the event is held, because more repeats may still be coming.
        let now = Instant::now();
        assert!(
            svc.take_invalidations_at(now).is_empty(),
            "held for the tick"
        );
        assert!(svc.has_pending_invalidations());
        let events = svc.take_invalidations_at(now + svc.coalesce_window());
        assert_eq!(
            events.len(),
            1,
            "one DirChanged for fifty invalidations (plan F2)"
        );
        assert!(matches!(
            events[0],
            EngineEvent::DirChanged {
                cause: ChangeCause::LocalJob,
                origin: Some(Origin(3)),
                ..
            }
        ));
        assert!(svc.take_invalidations().is_empty(), "the queue drained");
        // And the end-of-batch form releases a change that has not aged yet.
        svc.invalidate(&p, ChangeCause::External, None);
        assert_eq!(svc.flush_invalidations().len(), 1);
    }

    #[test]
    fn the_size_walk_matches_go_exactly_on_a_tiny_tree() {
        let (svc, fake) = svc();
        // root: `a` (10 B), `gone` (unstatable → skipped), `sub/` (file `c`, 5 B), `l` → a directory.
        fake.add_dir(
            "/r",
            vec![
                file("a", 10, 1).0,
                DirEntryLike::new("gone", EntryKind::File),
                dir("sub"),
                DirEntryLike::new("l", EntryKind::SymlinkDir),
            ],
        );
        fake.add_stat(
            "/r",
            InfoEntry::new("r", EntryKind::Dir, 60, Some(1), Some(0o040755)),
        );
        fake.add_tree("/r/sub", vec![file("c", 5, 2).0]);
        fake.add_stat("/r/a", file("a", 10, 1).1);
        fake.add_stat("/r/sub/c", file("c", 5, 2).1);
        fake.add_stat(
            "/r/l",
            InfoEntry::new("l", EntryKind::SymlinkDir, 3, Some(1), Some(0o120777)),
        );
        let stat = svc
            .dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk");
        // 10 (a) + 3 (l, counted by its *link* size: Go's `d.Info()` is lstat) + 5 (c); `gone` skipped.
        assert_eq!(stat.bytes, 18);
        assert_eq!(stat.files_count, 3);
        // …and the walk's answer is now in the size cache (the frame walk writes a row per
        // directory, so `/r/sub` has one too), and the root's own row is the walk's answer.
        let row = svc
            .sizes()
            .lookup(&SizeKey::host(&abs("/r")))
            .expect("the walk recorded its root row");
        assert_eq!((row.bytes, row.files), (18, 3));
        assert_eq!(row.dirs, 1, "/r/sub is the walk's one descendant directory");
        // `F_SUBTREE_KNOWN`: `sub` was descended and got its own row. `F_PARTIAL`: `gone` would not
        // `lstat`, so 18 is the number Go computed and a lower bound at once (§8.2). A lost *file*
        // does not unset `known` — the promise is about directories having rows.
        assert_eq!(
            row.flags,
            F_SUBTREE_KNOWN | F_PARTIAL,
            "a walk that finished, whose total is a lower bound"
        );
        let sub = svc
            .sizes()
            .lookup(&SizeKey::host(&abs("/r/sub")))
            .expect("the fan-out wrote the descendant row");
        assert_eq!((sub.bytes, sub.files, sub.dirs), (5, 1, 0));
        assert_eq!(sub.flags, F_SUBTREE_KNOWN, "a leaf read whole");
    }

    /// Part B's door at the engine: a `dir_size` whose root the OS refuses is the truth the size
    /// cache must follow — the dead directory's row and the ancestor total that counted its
    /// bytes leave through `note_missing`'s §9.2 triple, and the guard in `note_missing` makes a
    /// repeat refusal free (reads only).
    #[test]
    fn a_size_walk_of_a_directory_the_os_denies_forgets_its_stale_rows() {
        let (svc, _fake) = svc();
        let sizes = Arc::clone(svc.sizes());
        let proof = sizes.proof(&SizeKey::host(&abs("/r")));
        let now = now_epoch_secs();
        sizes.record_walk(
            &proof,
            vec![
                (
                    SizeKey::host(&abs("/r")),
                    SizeRecord {
                        bytes: 100,
                        files: 2,
                        dirs: 1,
                        walked_at: now,
                        flags: F_SUBTREE_KNOWN,
                    },
                ),
                (
                    SizeKey::host(&abs("/r/gone")),
                    SizeRecord {
                        bytes: 50,
                        files: 1,
                        dirs: 0,
                        walked_at: now,
                        flags: F_SUBTREE_KNOWN,
                    },
                ),
            ],
        );
        assert!(
            sizes.lookup(&SizeKey::host(&abs("/r/gone"))).is_some(),
            "premise: the cache believes the directory the disk has since lost"
        );
        // The fake answers no `lstat` for `/r/gone`: the walk's root gate refuses, and the
        // refusal is the note.
        let err = svc.dir_size(
            &abs("/r/gone"),
            &DirSizeOpts::default(),
            &CancelToken::new(),
            &SilentSink,
        );
        assert!(
            matches!(err, Err(CoreError::NotFound { .. })),
            "the walk reports the refusal: {err:?}"
        );
        assert!(
            sizes.lookup(&SizeKey::host(&abs("/r/gone"))).is_none(),
            "the dead row is gone"
        );
        assert!(
            sizes.lookup(&SizeKey::host(&abs("/r"))).is_none(),
            "…and so is the ancestor total that counted its bytes (§9.2's triple)"
        );
    }

    /// §10.1's read path, which is also Go's `/api/dir` behaviour (`api/dir.go:249-257`): a
    /// directory row's `files_count` is the size cache's row for that directory, and nothing else.
    /// Before this step the only way to get one was `DirService::put_size`.
    #[test]
    fn a_walked_directory_shows_its_count_on_the_next_listing() {
        let (svc, fake) = svc();
        fake.add_tree("/r", vec![dir("sub"), dir("untouched"), file("a", 10, 1).0]);
        fake.add_stat("/r/a", file("a", 10, 1).1);
        fake.add_tree("/r/sub", vec![file("c", 5, 2).0]);
        fake.add_stat("/r/sub/c", file("c", 5, 2).1);
        let list = || {
            svc.read_page(&FsPath::fs("/r").unwrap(), None, 10, SortSpec::DEFAULT_SORT)
                .expect("listing")
        };
        // Cold: no row, so no count — and never a `Some(0)` (`contract.rs::d01`).
        assert_eq!(named(&list(), "sub").files_count, None);
        assert_eq!(
            named(&list(), "a").files_count,
            None,
            "a file row never carries a directory's count (§1.7)"
        );
        // A walk of one subdirectory records its row…
        svc.dir_size(
            &abs("/r/sub"),
            &DirSizeOpts::default(),
            &CancelToken::new(),
            &SilentSink,
        )
        .expect("walk");
        // …and the *next* listing of the parent answers from the cache, row for row.
        assert_eq!(
            named(&list(), "sub").files_count,
            Some(1),
            "the walked directory gained its count"
        );
        assert_eq!(
            named(&list(), "untouched").files_count,
            None,
            "the directory nobody walked stays unknown"
        );
    }

    /// The same field with the row written by hand: the cache is the only source, so a row that
    /// says N files is what the row says — and a page of plain files costs no cache work at all
    /// (`page_sizes` returns before the batch when the window holds no directory).
    #[test]
    fn a_recorded_row_is_the_count_the_listing_reports() {
        let (svc, fake) = svc();
        fake.add_tree("/r", vec![dir("sub"), file("a", 1, 1).0]);
        fake.add_stat("/r/a", file("a", 1, 1).1);
        let key = SizeKey::host(&abs("/r/sub"));
        let proof = svc.sizes().proof(&key);
        svc.sizes().record_walk(
            &proof,
            vec![(
                key,
                SizeRecord {
                    bytes: 4_096,
                    files: 7,
                    dirs: 2,
                    walked_at: now_epoch_secs(),
                    flags: 0,
                },
            )],
        );
        let page = svc
            .read_page(&FsPath::fs("/r").unwrap(), None, 10, SortSpec::DEFAULT_SORT)
            .expect("listing");
        assert_eq!(named(&page, "sub").files_count, Some(7));
        assert_eq!(named(&page, "a").files_count, None);
    }

    /// The page's row by name — the listings are paged, so a test that reads a row by index is a
    /// test that breaks when the order changes.
    fn named(page: &DirPage, name: &str) -> FileEntry {
        page.entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "{name} is not in the page: {:?}",
                    page.entries.iter().map(|e| &e.name).collect::<Vec<_>>()
                )
            })
            .clone()
    }

    /// A source that asks for cancellation itself, at a fixed item: the deterministic version of "the
    /// user pressed cancel while the walk was mid-directory", with no sleeping and no racing threads.
    struct CancellingWalk {
        /// The token the walk under test carries.
        token: CancelToken,
        /// After how many `lstat` calls the cancellation is requested.
        after: u64,
        stats: std::sync::atomic::AtomicU64,
    }

    impl FsSource for CancellingWalk {
        fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
            if path.to_string_lossy() != "/r" {
                return Err(CoreError::NotFound {
                    path: path.to_string_lossy(),
                    source_path: None,
                });
            }
            Ok((0..5_000)
                .map(|i| DirEntryLike::new(format!("f{i}"), EntryKind::File))
                .collect())
        }

        fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
            let n = self.stats.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if n >= self.after {
                // The request lands mid-walk, and the very next item boundary must stop it.
                self.token.cancel();
            }
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name == "r" {
                return Ok(InfoEntry::new(
                    "r",
                    EntryKind::Dir,
                    40,
                    Some(1),
                    Some(0o040755),
                ));
            }
            Ok(InfoEntry::new(
                name,
                EntryKind::File,
                1,
                Some(1),
                Some(0o100644),
            ))
        }
    }

    #[test]
    fn the_size_walk_cancels_at_an_item_boundary() {
        let token = CancelToken::new();
        let walk = Arc::new(CancellingWalk {
            token: token.clone(),
            after: 100,
            stats: std::sync::atomic::AtomicU64::new(0),
        });
        let svc = DirService::new(
            Arc::clone(&walk) as Arc<dyn FsSource>,
            Arc::new(Limits::default()),
            SizeService::memory_only(&Limits::default()),
        );
        let sink = RecordingSink::default();
        let opts = DirSizeOpts {
            walk_cap: None,
            progress_every: 32,
            ..DirSizeOpts::default()
        };
        let err = svc
            .dir_size(&abs("/r"), &opts, &token, &sink)
            .expect_err("cancelled");
        assert!(matches!(err, CoreError::Cancelled), "{err:?}");
        // 5 000 entries were offered; the walk stopped at the first boundary after item 100.
        let stopped_at = walk.stats.load(std::sync::atomic::Ordering::Acquire);
        assert!(
            stopped_at < 200,
            "the walk stopped at {stopped_at}, not at 5 000 (plan F3: cancellation at an item boundary)"
        );
        assert!(
            !sink.reports.lock().map(|g| g.is_empty()).unwrap_or(true),
            "progress was reported before the cancellation"
        );
        // A cancelled walk writes no row for a frame it did not finish (§8.1). This tree's only
        // frame is the root's, so it writes nothing at all; the subtrees a cancelled walk *did*
        // finish are `a_cancelled_walk_leaves_no_half_measured_row`.
        assert!(
            svc.sizes().lookup(&SizeKey::host(&abs("/r"))).is_none(),
            "the root's frame never retired"
        );
    }

    #[test]
    fn the_walk_cap_reports_instead_of_undercounting() {
        let (svc, fake) = svc();
        fake.add_tree(
            "/r",
            (0..10)
                .map(|i| DirEntryLike::new(format!("f{i}"), EntryKind::File))
                .collect(),
        );
        for i in 0..10 {
            fake.add_stat(
                &format!("/r/f{i}"),
                InfoEntry::new("f", EntryKind::File, 1, Some(1), Some(0o100644)),
            );
        }
        let opts = DirSizeOpts {
            walk_cap: Some(4),
            ..DirSizeOpts::default()
        };
        let err = svc
            .dir_size(&abs("/r"), &opts, &CancelToken::new(), &SilentSink)
            .expect_err("capped");
        assert!(
            matches!(err, CoreError::CapacityExceeded { limit: 4, .. }),
            "{err:?}"
        );
        // And the uncapped default sees all ten (plan step-6 note: the size walk is not the listing cap).
        let stat = svc
            .dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("uncapped");
        assert_eq!((stat.bytes, stat.files_count), (10, 10));
    }

    /// The same as [`abs`], for a tree this test built under `crate::scratch`.
    fn abs_path(p: &std::path::Path) -> AbsPath {
        AbsPath::try_from(p).expect("a scratch path is absolute")
    }

    /// §8.1's fan-out: one walk of a root writes a row for **every** directory it visited, not one
    /// for the root. The numbers are the frame's own, so a parent's total is the sum of the rows
    /// under it plus its own files — which is what lets a later walk prune on any of them.
    #[test]
    fn walking_a_directory_caches_every_directory_beneath_it() {
        let (svc, fake) = svc();
        // /r: top.txt(2), a/, c/ · /r/a: a.txt(3), b/ · /r/a/b: deep.txt(5) · /r/c: empty.
        fake.add_tree("/r", vec![file("top", 2, 1).0, dir("a"), dir("c")]);
        fake.add_stat("/r/top", file("top", 2, 1).1);
        fake.add_tree("/r/a", vec![file("a", 3, 2).0, dir("b")]);
        fake.add_stat("/r/a/a", file("a", 3, 2).1);
        fake.add_tree("/r/a/b", vec![file("deep", 5, 3).0]);
        fake.add_stat("/r/a/b/deep", file("deep", 5, 3).1);
        fake.add_tree("/r/c", vec![]);
        let stat = svc
            .dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk");
        assert_eq!((stat.bytes, stat.files_count), (10, 3), "the root's total");
        // One row per directory, each with the subtree total *under that directory*.
        for (path, bytes, files, dirs) in [
            ("/r", 10u64, 3u64, 3u32),
            ("/r/a", 8, 2, 1),
            ("/r/a/b", 5, 1, 0),
            // An empty directory gets a row too (§8.5, the golden database's `tree/empty-dir 0 0`).
            ("/r/c", 0, 0, 0),
        ] {
            let row = svc
                .sizes()
                .lookup(&SizeKey::host(&abs(path)))
                .unwrap_or_else(|| panic!("{path} has a row after one walk of /r"));
            assert_eq!(
                (row.bytes, row.files, row.dirs),
                (bytes, files, dirs),
                "{path}"
            );
            assert_eq!(
                row.flags, F_SUBTREE_KNOWN,
                "{path}: every child directory was descended, so the row promises a complete scan"
            );
        }
        assert!(
            svc.sizes().subtree_known(&SizeKey::host(&abs("/r"))),
            "§6: one flag answers 'is this subtree already measured?'"
        );
    }

    /// §9.5 x §6: a directory the cache refuses is still *measured* into its parent's total, but the
    /// parent may not then claim a complete scan — a Size Tree that trusted the flag would never see
    /// the refused subtree at all.
    #[test]
    fn a_refused_directory_is_counted_but_breaks_the_complete_scan_promise() {
        let (svc, fake) = svc();
        // /r: keep.txt(2), app/(refused), data/(NOT refused) · /r/app: bytes(4) · /r/data: fine(1).
        // `data` is the control: without it, "the root does not promise" would also be satisfied by
        // a walk that never sets `F_SUBTREE_KNOWN` anywhere (rev 2.3/B5).
        fake.add_tree("/r", vec![file("keep", 2, 1).0, dir("app"), dir("data")]);
        fake.add_stat("/r/keep", file("keep", 2, 1).1);
        fake.add_tree("/r/app", vec![file("bytes", 4, 2).0]);
        fake.add_stat("/r/app/bytes", file("bytes", 4, 2).1);
        fake.add_tree("/r/data", vec![file("fine", 1, 3).0]);
        fake.add_stat("/r/data/fine", file("fine", 1, 3).1);
        svc.sizes().add_denied(&SizeKey::host(&abs("/r/app")));
        let stat = svc
            .dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk");
        assert_eq!(
            (stat.bytes, stat.files_count),
            (7, 3),
            "the refusal is about caching, so the refused subtree is still counted"
        );
        assert!(
            svc.sizes().lookup(&SizeKey::host(&abs("/r/app"))).is_none(),
            "§9.5: nothing under a refused prefix gets a row"
        );
        let data = svc
            .sizes()
            .lookup(&SizeKey::host(&abs("/r/data")))
            .expect("the walked child that is *not* refused has its row");
        assert!(
            data.has_flag(F_SUBTREE_KNOWN),
            "the control: the flag IS settable in this walk, so its absence above is the refusal's \
             doing and not a walk that never sets it (§6)"
        );
        assert!(
            !svc.sizes().subtree_known(&SizeKey::host(&abs("/r"))),
            "§6: the parent cannot promise a scan that is missing a child",
        );
    }

    /// §6's "recursively", and the reason `known` is **ANDed upward** rather than asked locally
    /// ([`SizeFrame::credit_child`]): a refusal two levels down must clear the promise all the way to
    /// the root, because the root's row is the one a Size Tree scan starts from — a root that
    /// promised "complete" would never descend into `/r/mid` and would never see that
    /// `/r/mid/app/deeper` has no row at all.
    #[test]
    fn a_denied_grandchild_clears_the_promise_all_the_way_to_the_root() {
        let (svc, fake) = svc();
        // /r: keep(1), mid/ · /r/mid: app/(refused), o(2) · /r/mid/app: x(4) and a child directory.
        fake.add_tree("/r", vec![file("keep", 1, 1).0, dir("mid")]);
        fake.add_stat("/r/keep", file("keep", 1, 1).1);
        fake.add_tree("/r/mid", vec![dir("app"), file("o", 2, 2).0]);
        fake.add_stat("/r/mid/o", file("o", 2, 2).1);
        fake.add_tree("/r/mid/app", vec![file("x", 4, 3).0]);
        fake.add_stat("/r/mid/app/x", file("x", 4, 3).1);
        fake.add_tree("/r/mid/app/deeper", vec![]);
        svc.sizes().add_denied(&SizeKey::host(&abs("/r/mid/app")));
        let stat = svc
            .dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk");
        assert_eq!(
            (stat.bytes, stat.files_count),
            (7, 3),
            "the refused subtree is measured into the root's total (§9.5)"
        );
        assert!(
            svc.sizes()
                .lookup(&SizeKey::host(&abs("/r/mid/app")))
                .is_none(),
            "no row under the refusal, at any depth"
        );
        let mid = svc
            .sizes()
            .lookup(&SizeKey::host(&abs("/r/mid")))
            .expect("`mid` was walked, so it has a row");
        assert!(
            !mid.has_flag(F_SUBTREE_KNOWN),
            "the parent of the refused prefix loses the promise: its child's rows do not exist"
        );
        assert!(
            !svc.sizes().subtree_known(&SizeKey::host(&abs("/r"))),
            "…and it clears upward with the retired frames, so the ROOT does not promise either"
        );
    }

    /// §8.2's prune, measured: the second walk of the same tree reads **one** directory (its own
    /// root, which it never prunes on itself) and credits the rest off the rows the first walk
    /// wrote — and the answer is identical, which is the only reason pruning is allowed at all.
    #[test]
    fn a_second_walk_reads_only_the_directories_it_has_not_measured() {
        let fake = Arc::new(Fake::new());
        fake.add_tree("/r", vec![file("top", 2, 1).0, dir("a"), dir("c")]);
        fake.add_stat("/r/top", file("top", 2, 1).1);
        fake.add_tree("/r/a", vec![file("a", 3, 2).0, dir("b")]);
        fake.add_stat("/r/a/a", file("a", 3, 2).1);
        fake.add_tree("/r/a/b", vec![file("deep", 5, 3).0]);
        fake.add_stat("/r/a/b/deep", file("deep", 5, 3).1);
        fake.add_tree("/r/c", vec![]);
        let limits = Arc::new(Limits::default());
        let counter = Arc::new(CountingSource::new(Arc::clone(&fake) as Arc<dyn FsSource>));
        let svc = DirService::new(
            Arc::clone(&counter) as Arc<dyn FsSource>,
            Arc::clone(&limits),
            SizeService::memory_only(&limits),
        );
        let walk = || {
            svc.dir_size(
                &abs("/r"),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk")
        };

        let first = walk();
        let first_reads = counter.reads();
        let first_stats = counter.stats();
        // Cold: the walk read all four directories and stat'ed the three files, plus the root gate.
        assert_eq!(first_reads, 4, "one readdir per directory of the tree");
        assert_eq!(
            first_stats, 4,
            "three files plus the root's own `lstat` gate"
        );

        let second = walk();
        assert_eq!(
            (second.bytes, second.files_count),
            (first.bytes, first.files_count),
            "a prune must never change an answer"
        );
        assert_eq!(
            counter.reads() - first_reads,
            1,
            "the warm walk re-read its own root and pruned all three children"
        );
        // Two, not one: the root's own `lstat` gate, and the root's own file, which is re-read
        // because a prune is about child *directories* — the frame the walk starts in is always
        // walked. No file under a pruned child is touched, which is what the 4 → 2 split shows.
        assert_eq!(
            counter.stats() - first_stats,
            2,
            "the root gate plus the root's own file, and nothing inside a pruned child"
        );
    }

    /// The other half of §8.2's promise, measured the same way: `DirSizeOpts::prune: false` is the
    /// **fresh** measurement (rev 2.3/B3), so on a tree every directory of which already has a clean
    /// row the walk reads them all again — exactly the readdir count a cold walk paid — and the rows
    /// it writes say so: no [`F_FROM_CACHE`] anywhere, because this walk took no shortcut. That is
    /// what `Folder size ▸ Recalculate` (§2's manual repair, §16 step 7) and the `dir-size-*.json`
    /// gate need: a pruning walk cannot re-measure the child row it is being asked to distrust, since
    /// a clean child row is *credited* rather than read.
    #[test]
    fn a_walk_that_declines_to_prune_re_reads_a_warm_tree_in_full() {
        let fake = Arc::new(Fake::new());
        // The tree of `a_second_walk_reads_only_the_directories_it_has_not_measured`, same counts.
        fake.add_tree("/r", vec![file("top", 2, 1).0, dir("a"), dir("c")]);
        fake.add_stat("/r/top", file("top", 2, 1).1);
        fake.add_tree("/r/a", vec![file("a", 3, 2).0, dir("b")]);
        fake.add_stat("/r/a/a", file("a", 3, 2).1);
        fake.add_tree("/r/a/b", vec![file("deep", 5, 3).0]);
        fake.add_stat("/r/a/b/deep", file("deep", 5, 3).1);
        fake.add_tree("/r/c", vec![]);
        let limits = Arc::new(Limits::default());
        let counter = Arc::new(CountingSource::new(Arc::clone(&fake) as Arc<dyn FsSource>));
        let svc = DirService::new(
            Arc::clone(&counter) as Arc<dyn FsSource>,
            Arc::clone(&limits),
            SizeService::memory_only(&limits),
        );
        let walk = |prune: bool| {
            svc.dir_size(
                &abs("/r"),
                &DirSizeOpts {
                    prune,
                    ..DirSizeOpts::default()
                },
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk")
        };

        let cold = walk(true);
        let cold_reads = counter.reads();
        let cold_stats = counter.stats();
        assert_eq!(cold_reads, 4, "cold: one readdir per directory");
        assert_eq!(
            cold_stats, 4,
            "cold: the root gate plus the tree's three files"
        );

        // Fully warm now: every child has a clean row, so the pruning walk reads its own root only.
        let warm = walk(true);
        assert_eq!(
            (warm.bytes, warm.files_count),
            (cold.bytes, cold.files_count),
            "§8.2: a prune changes the reads, never the answer"
        );
        assert_eq!(
            counter.reads() - cold_reads,
            1,
            "the warm walk pruned all three children"
        );
        let warm_reads = counter.reads();
        let warm_stats = counter.stats();

        // …and the same walk with the flag off pays the cold walk's readdir count again.
        let fresh = walk(false);
        assert_eq!(
            (fresh.bytes, fresh.files_count),
            (cold.bytes, cold.files_count),
            "a fresh walk agrees with the cached one to the byte, which is what makes pruning safe"
        );
        assert_eq!(
            counter.reads() - warm_reads,
            4,
            "prune: false re-read every directory of a fully warm tree, root and children alike"
        );
        assert_eq!(
            counter.stats() - warm_stats,
            4,
            "and re-`lstat`ed all three files plus its own root gate, the cold walk's number"
        );
        for path in ["/r", "/r/a", "/r/a/b", "/r/c"] {
            let row = svc
                .sizes()
                .lookup(&SizeKey::host(&abs(path)))
                .unwrap_or_else(|| panic!("{path}: the fresh walk still fans out (§8.1)"));
            assert_eq!(
                row.flags & F_FROM_CACHE,
                0,
                "{path}: nothing was credited from a row, so the row must not claim it was (§8.2)"
            );
        }
    }

    /// §8.1's post-order walk with §8.2's prune in the SAME entry list — the shape nothing else in
    /// here covers. `child_rows` answers positionally and `SizeFrame::next_step` stitches by index,
    /// so a one-slot shift either re-reads a child that had a row or skips a file, and only a frame
    /// that interleaves prunes, misses and files can tell which happened. Here: `/r`'s children are
    /// `f1, cached, f2, miss, f3, last`, with `cached` and `last` (the LAST slot, the off-by-one
    /// magnet) already walked and `miss` not (rev 2.3/B6).
    #[test]
    fn an_interleaved_frame_of_prunes_and_misses_walks_like_a_cold_one() {
        // (a helper, because the cold reference needs the same tree in its own source).
        fn build(fake: &Fake) {
            fake.add_tree(
                "/r",
                vec![
                    file("f1", 1, 1).0,
                    dir("cached"),
                    file("f2", 2, 1).0,
                    dir("miss"),
                    file("f3", 3, 1).0,
                    dir("last"),
                ],
            );
            for (name, size) in [("f1", 1), ("f2", 2), ("f3", 3)] {
                fake.add_stat(&format!("/r/{name}"), file(name, size, 1).1);
            }
            fake.add_tree("/r/cached", vec![file("a", 7, 2).0]);
            fake.add_stat("/r/cached/a", file("a", 7, 2).1);
            fake.add_tree("/r/miss", vec![file("b", 11, 3).0]);
            fake.add_stat("/r/miss/b", file("b", 11, 3).1);
            fake.add_tree("/r/last", vec![file("z", 13, 4).0]);
            fake.add_stat("/r/last/z", file("z", 13, 4).1);
        }
        let walk_of = |svc: &DirService, path: &str| {
            svc.dir_size(
                &abs(path),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk")
        };

        // The reference: the same tree, the same walk, an empty cache.
        let (cold_svc, cold_fake) = svc();
        build(&cold_fake);
        let cold = walk_of(&cold_svc, "/r");

        let (svc, fake) = svc();
        build(&fake);
        // Seed: two of the three children were walked on their own, so the root's frame sees
        // `cached` = hit, `miss` = miss, `last` = hit, interleaved with three files.
        walk_of(&svc, "/r/cached");
        walk_of(&svc, "/r/last");
        let counter = Arc::new(CountingSource::new(Arc::clone(&fake) as Arc<dyn FsSource>));
        let warm_svc = DirService::new(
            Arc::clone(&counter) as Arc<dyn FsSource>,
            Arc::new(Limits::default()),
            Arc::clone(svc.sizes()),
        );
        let reads_before = counter.reads();
        let stats_before = counter.stats();
        let warm = walk_of(&warm_svc, "/r");
        let reads = counter.reads() - reads_before;
        let stats = counter.stats() - stats_before;

        assert_eq!(
            (warm.bytes, warm.files_count),
            (cold.bytes, cold.files_count),
            "§8.2: 37 B / 6 files, once each, whether a child was credited or read"
        );
        assert_eq!(
            reads, 2,
            "`/r` and `/r/miss` only: both cached children were credited, not re-read (§8.2)"
        );
        assert_eq!(
            stats, 5,
            "the root's gate, the root's three files, and `miss`'s file — a pruned child's files \
             are never touched (§8.2's credit, not a re-`lstat`)"
        );
        // Every row of the pruned walk is byte-identical to the cold walk's, descendants included:
        // the prune must be invisible in the cache, not just in the root's total. `F_FROM_CACHE` is
        // the one flag that legitimately differs — it *means* "this total took a shortcut".
        for path in ["/r", "/r/cached", "/r/miss", "/r/last"] {
            let key = SizeKey::host(&abs(path));
            let cold_row = cold_svc
                .sizes()
                .lookup(&key)
                .unwrap_or_else(|| panic!("{path}: the cold walk wrote a row (§8.1)"));
            let warm_row = warm_svc
                .sizes()
                .lookup(&key)
                .unwrap_or_else(|| panic!("{path}: the pruned walk wrote a row (§8.1)"));
            assert_eq!(
                (
                    warm_row.bytes,
                    warm_row.files,
                    warm_row.dirs,
                    warm_row.flags & !F_FROM_CACHE
                ),
                (
                    cold_row.bytes,
                    cold_row.files,
                    cold_row.dirs,
                    cold_row.flags & !F_FROM_CACHE
                ),
                "{path}: a pruned child and a read child must produce the same row"
            );
        }
    }

    /// The off-by-one guard for `SizeFrame::next_step`: a frame whose ONLY directory slot is at the
    /// head of the entry list, and one whose only directory is at the tail. A `next` that led the
    /// `cached` index by one, or a `cached` built one slot short, would drop the prune in one of
    /// these two and the readdir count says which (rev 2.3/B6, with the interleaved frame above).
    #[test]
    fn a_lone_cached_child_at_the_head_or_the_tail_of_a_frame_is_the_one_pruned() {
        for head in [true, false] {
            let name = if head { "head" } else { "tail" };
            let fake = Arc::new(Fake::new());
            let entries = if head {
                vec![dir("head"), file("a", 1, 1).0, file("b", 2, 1).0]
            } else {
                vec![file("a", 1, 1).0, file("b", 2, 1).0, dir("tail")]
            };
            fake.add_tree("/r", entries);
            fake.add_stat("/r/a", file("a", 1, 1).1);
            fake.add_stat("/r/b", file("b", 2, 1).1);
            fake.add_tree(&format!("/r/{name}"), vec![file("deep", 4, 2).0]);
            fake.add_stat(&format!("/r/{name}/deep"), file("deep", 4, 2).1);
            let limits = Arc::new(Limits::default());
            let counter = Arc::new(CountingSource::new(Arc::clone(&fake) as Arc<dyn FsSource>));
            let svc = DirService::new(
                Arc::clone(&counter) as Arc<dyn FsSource>,
                Arc::clone(&limits),
                SizeService::memory_only(&limits),
            );
            // Warm the child alone: the frame's `cached` then has exactly one Some slot, the one
            // under test, at index 0 or at index 2.
            svc.dir_size(
                &abs(&format!("/r/{name}")),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("child walk");
            let before = counter.reads();
            let stat = svc
                .dir_size(
                    &abs("/r"),
                    &DirSizeOpts::default(),
                    &CancelToken::new(),
                    &SilentSink,
                )
                .expect("walk");
            assert_eq!(
                (stat.bytes, stat.files_count),
                (7, 3),
                "the {name} child's bytes came from its row, and no file was skipped for it"
            );
            assert_eq!(
                counter.reads() - before,
                1,
                "the {name} slot was the pruned one: `/r` was the only directory read (§8.2)"
            );
        }
    }

    /// §8.2's correction of rev 1: a row carrying `F_PARTIAL` is a **lower bound**, so it is never a
    /// prune — one transient `EACCES` must not become a permanent wrong number. The unreadable
    /// child still gets its `0/0` row (§8.5, the golden's `tree/noread-dir`), and the flag climbs
    /// into every ancestor of the walk.
    #[test]
    #[cfg(unix)]
    fn a_directory_that_could_not_be_read_is_never_pruned_on() {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::scratch::Scratch::new("core-size-noread");
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("dark")).expect("dark dir");
        std::fs::create_dir_all(tree.join("lit")).expect("lit dir");
        std::fs::write(tree.join("top.txt"), b"12345").expect("top file");
        std::fs::write(tree.join("dark/inner.txt"), b"678").expect("inner file");
        std::fs::write(tree.join("lit/ok.txt"), b"9").expect("lit file");
        std::fs::set_permissions(tree.join("dark"), std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let limits = Arc::new(Limits::default());
        let svc = DirService::new(
            Arc::new(OsDirRead),
            Arc::clone(&limits),
            SizeService::memory_only(&limits),
        );
        let walk = || {
            svc.dir_size(
                &abs_path(&tree),
                &DirSizeOpts::default(),
                &CancelToken::new(),
                &SilentSink,
            )
            .expect("walk")
        };
        let row = |p: &std::path::Path| {
            svc.sizes()
                .lookup(&SizeKey::host(&abs_path(p)))
                .expect("the walk wrote this row")
        };

        let cold = walk();
        assert_eq!(
            (cold.bytes, cold.files_count),
            (6, 2),
            "the unreadable directory contributes nothing (Go's skip, `api/dir.go:375-380`)"
        );
        let dark = row(&tree.join("dark"));
        assert_eq!(
            (dark.bytes, dark.files),
            (0, 0),
            "an unreadable directory still gets a row (the golden's `tree/noread-dir 0 0`)"
        );
        assert!(
            dark.has_flag(F_PARTIAL),
            "and the row says it is a lower bound"
        );
        assert!(
            !dark.has_flag(F_SUBTREE_KNOWN),
            "it never enumerated its children, so it cannot promise they have rows"
        );
        let top = row(&tree);
        assert!(
            top.has_flag(F_PARTIAL),
            "§8.2: the flag propagates upward into every ancestor"
        );
        assert!(
            !top.has_flag(F_SUBTREE_KNOWN),
            "…and so does the missing promise: `dark`'s own children have no rows"
        );
        assert!(
            !row(&tree.join("lit")).has_flag(F_PARTIAL),
            "the directory that read fine is not marked because its sibling failed"
        );

        // The mode comes back. The next walk must re-read the child — its row is partial, and a
        // partial row is never a prune — and the bytes it had to leave out appear.
        std::fs::set_permissions(tree.join("dark"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        let warm = walk();
        assert_eq!(
            (warm.bytes, warm.files_count),
            (9, 3),
            "the child's file is counted this time, so the child was walked and not pruned"
        );
        let dark = row(&tree.join("dark"));
        assert_eq!(
            (dark.bytes, dark.files),
            (3, 1),
            "the child's own row was rewritten"
        );
        assert!(
            !dark.has_flag(F_PARTIAL),
            "and the lower-bound flag is gone now that the row is honest"
        );
        let top = row(&tree);
        assert_eq!((top.bytes, top.files), (9, 3));
        assert!(
            top.has_flag(F_SUBTREE_KNOWN),
            "with every descendant finally read, the root can promise a complete scan"
        );
        assert!(
            top.has_flag(F_FROM_CACHE),
            "`lit` was pruned on its clean row, so the root's total is partly assembled"
        );
    }

    /// A source that asks for cancellation itself, mid-tree: the walk stops inside `d2`, so `d0`
    /// and `d1` finished and `d2`…`d4` and the root did not.
    struct CancellingTree {
        token: CancelToken,
        /// After how many file `lstat`s the cancellation is requested.
        after: u64,
        stats: std::sync::atomic::AtomicU64,
    }

    impl FsSource for CancellingTree {
        fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
            let text = path.to_string_lossy();
            if text == "/r" {
                return Ok((0..5)
                    .map(|i| DirEntryLike::new(format!("d{i}"), EntryKind::Dir))
                    .collect());
            }
            if let Some(dir) = text.strip_prefix("/r/") {
                return Ok((0..10)
                    .map(|i| DirEntryLike::new(format!("{dir}-f{i}"), EntryKind::File))
                    .collect());
            }
            Err(CoreError::NotFound {
                path: text,
                source_path: None,
            })
        }

        fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let n = self.stats.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            // The root's own gate is the first `lstat`; from file number `after` on, the walk is
            // cancelled on the way in.
            if name == "r" {
                return Ok(InfoEntry::new(
                    "r",
                    EntryKind::Dir,
                    40,
                    Some(1),
                    Some(0o040755),
                ));
            }
            if n >= self.after {
                self.token.cancel();
            }
            Ok(InfoEntry::new(
                name,
                EntryKind::File,
                1,
                Some(1),
                Some(0o100644),
            ))
        }
    }

    /// §8.1's promise, pinned: the walk only ever emits a *finished* frame, so a cancelled walk
    /// leaves real rows behind (the subtrees it completed) and no half-measured ones — the
    /// directories it stopped inside have **no** row, which renders `--`, never a wrong number.
    #[test]
    fn a_cancelled_walk_leaves_no_half_measured_row() {
        let token = CancelToken::new();
        // `r`'s gate is stat 1, `d0`'s ten files are 2..=11, `d1`'s are 12..=21: the cancellation
        // lands part-way into `d2`, so exactly `d0` and `d1` retire.
        let walk = Arc::new(CancellingTree {
            token: token.clone(),
            after: 24,
            stats: std::sync::atomic::AtomicU64::new(0),
        });
        let limits = Arc::new(Limits::default());
        let svc = DirService::new(
            Arc::clone(&walk) as Arc<dyn FsSource>,
            Arc::clone(&limits),
            SizeService::memory_only(&limits),
        );
        let err = svc
            .dir_size(&abs("/r"), &DirSizeOpts::default(), &token, &SilentSink)
            .expect_err("cancelled");
        assert!(matches!(err, CoreError::Cancelled), "{err:?}");
        // The two directories that finished have their full, correct rows…
        for name in ["d0", "d1"] {
            let row = svc
                .sizes()
                .lookup(&SizeKey::host(&abs(&format!("/r/{name}"))))
                .unwrap_or_else(|| panic!("/r/{name} finished, so it has a row"));
            assert_eq!(
                (row.bytes, row.files, row.dirs),
                (10, 10, 0),
                "a row for a finished frame is the whole subtree, not the part walked so far"
            );
            assert_eq!(
                row.flags, F_SUBTREE_KNOWN,
                "a leaf read whole is a known leaf"
            );
        }
        // …and everything that did not finish has nothing at all.
        for name in ["/r", "/r/d2", "/r/d3", "/r/d4"] {
            assert!(
                svc.sizes().lookup(&SizeKey::host(&abs(name))).is_none(),
                "{name} did not retire, so it wrote no row and set no flag"
            );
        }
        assert_eq!(
            svc.sizes().subtree(&SizeKey::host(&abs("/r")), 100).len(),
            2,
            "the fan-out flushed exactly the finished frames"
        );
    }

    #[test]
    fn archive_paths_are_refused_not_mis_read() {
        let (svc, _fake) = svc();
        let arc = FsPath::archive(abs("/a.zip"), None, "inner").unwrap();
        let err = svc
            .read_page(&arc, None, 10, SortSpec::DEFAULT_SORT)
            .expect_err("archive");
        assert!(matches!(err, CoreError::VfsReadOnly { .. }), "{err:?}");
    }

    #[test]
    fn bounded_cache_evicts_the_least_recently_used() {
        let mut c = BoundedCache::<u32, String>::new(2);
        c.insert(1, "a".into());
        c.insert(2, "b".into());
        let _ = c.get_mut(&1);
        c.insert(3, "c".into());
        assert_eq!(c.len(), 2);
        assert!(c.peek(&1).is_some(), "1 was used most recently");
        assert!(c.peek(&2).is_none(), "2 is the LRU casualty");
        assert_eq!(c.counts(), (1, 0));
    }

    #[test]
    fn a_stale_entry_is_dropped_not_served() {
        let (svc, fake) = svc();
        fake.add_tree("/d", vec![]);
        let req = ListDir::first(FsPath::fs("/d").unwrap());
        svc.page(&req).expect("first");
        assert!(svc.cached_page(&req).is_some(), "fresh entry is served");
        svc.expire_pages();
        assert!(
            svc.cached_page(&req).is_none(),
            "the expired entry is not served"
        );
    }

    // ------------------------------------------------------------------------------ the flat walk

    /// `/f` = `a.txt` + `sub/`; `sub` = `b.txt` + `deep/`; `deep` = `c.txt`.
    fn flat_fake() -> (DirService, Arc<Fake>) {
        let (svc, fake) = svc();
        fake.add_tree("/f", vec![file("a.txt", 2, 1).0, dir("sub")]);
        fake.add_stat("/f/a.txt", file("a.txt", 2, 1).1);
        fake.add_tree("/f/sub", vec![file("b.txt", 2, 1).0, dir("deep")]);
        fake.add_stat("/f/sub/b.txt", file("b.txt", 2, 1).1);
        fake.add_tree("/f/sub/deep", vec![file("c.txt", 3, 1).0]);
        fake.add_stat("/f/sub/deep/c.txt", file("c.txt", 3, 1).1);
        (svc, fake)
    }

    #[test]
    fn no_folders_suppresses_dir_rows_and_still_recurses() {
        let (svc, _fake) = flat_fake();
        let page = svc
            .read_page_flat(
                &FsPath::fs("/f").unwrap(),
                None,
                10,
                SortSpec::DEFAULT_SORT,
                FlatMode::MixedNoFolders,
                &CancelToken::new(),
            )
            .expect("no-folders listing");
        let rels: Vec<&str> = page.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(
            rels,
            ["a.txt", "sub/b.txt", "sub/deep/c.txt"],
            "`dir-flat-nofolders.json`: no directory rows, but `sub/deep` was still walked"
        );
        assert!(
            page.entries.iter().all(|e| !e.is_dir),
            "not one directory row survived"
        );
        // The walk's own counters say what the page cannot: the directories were *seen*.
        let (_rows, stats) = svc
            .walk_flat(
                &abs("/f"),
                100,
                FlatMode::MixedNoFolders,
                &CancelToken::new(),
            )
            .expect("walk");
        assert_eq!(
            (stats.rows, stats.dirs, stats.visited),
            (3, 2, 5),
            "rows suppressed, recursion not (`api/dir.go:141-143` returns nil, not SkipDir)"
        );
    }

    #[test]
    fn flat_rows_carry_rel_path_and_depth_and_grouped_walks_like_mixed() {
        let (svc, _fake) = flat_fake();
        let page = svc
            .read_page_flat(
                &FsPath::fs("/f").unwrap(),
                None,
                10,
                SortSpec::DEFAULT_SORT,
                FlatMode::Mixed,
                &CancelToken::new(),
            )
            .expect("flat listing");
        let got: Vec<(&str, &str, i32)> = page
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.rel_path.as_str(), e.depth))
            .collect();
        assert_eq!(
            got,
            [
                ("deep", "sub/deep", 1),
                ("sub", "sub", 0),
                ("a.txt", "a.txt", 0),
                ("b.txt", "sub/b.txt", 1),
                ("c.txt", "sub/deep/c.txt", 2),
            ],
            "dirs first by base name, `rel_path` from the listing root, `depth` = separator count"
        );
        // Grouped is a render over the same rows (`frontend/js/navigation.js:92-97`), so it must be
        // the *same* listing — a different page here would be a second walk to keep in sync.
        let grouped = svc
            .read_page_flat(
                &FsPath::fs("/f").unwrap(),
                None,
                10,
                SortSpec::DEFAULT_SORT,
                FlatMode::Grouped,
                &CancelToken::new(),
            )
            .expect("grouped listing");
        assert_eq!(
            grouped
                .entries
                .iter()
                .map(|e| &e.rel_path)
                .collect::<Vec<_>>(),
            page.entries.iter().map(|e| &e.rel_path).collect::<Vec<_>>(),
            "Grouped walks exactly like Mixed"
        );
        // A plain listing of the same directory has neither field (Go's `omitempty`).
        let plain = svc
            .read_page(&FsPath::fs("/f").unwrap(), None, 10, SortSpec::DEFAULT_SORT)
            .expect("plain listing");
        assert!(
            plain
                .entries
                .iter()
                .all(|e| e.rel_path.is_empty() && e.depth == 0),
            "only the flat walk fills `rel_path`/`depth`"
        );
    }

    #[test]
    fn the_flat_cap_counts_kept_rows_and_truncates_lexically() {
        let (svc, fake) = svc();
        fake.add_tree(
            "/c",
            (0..5)
                .map(|i| DirEntryLike::new(format!("f{i}"), EntryKind::File))
                .collect(),
        );
        for i in 0..5 {
            fake.add_stat(
                &format!("/c/f{i}"),
                InfoEntry::new("f", EntryKind::File, 1, Some(1), Some(0o100644)),
            );
        }
        let (rows, stats) = svc
            .walk_flat(&abs("/c"), 3, FlatMode::Mixed, &CancelToken::new())
            .expect("capped walk");
        let kept: Vec<&str> = rows.iter().map(|r| r.rel.as_str()).collect();
        assert_eq!(
            kept,
            ["f0", "f1", "f2"],
            "the kept rows are the lexically first ones — the truncation Go's `WalkDir` produced"
        );
        assert!(
            stats.truncated,
            "the cap was reached, not the end of the tree"
        );
        assert_eq!(stats.visited, 3, "the walk stopped at the cap");
        // And the page answers the way `dir-flat-cap.json` does: `total_count` *is* the cap and
        // `has_more` is true, because Go checks `len(entries) >= cap` **after** the append.
        let limits = Arc::new(Limits {
            flat_walk_cap: 3,
            ..Limits::default()
        });
        let svc = DirService::new(
            Arc::clone(&fake) as Arc<dyn FsSource>,
            limits,
            SizeService::memory_only(&Limits::default()),
        );
        let page = svc
            .read_page_flat(
                &FsPath::fs("/c").unwrap(),
                None,
                2,
                SortSpec::DEFAULT_SORT,
                FlatMode::Mixed,
                &CancelToken::new(),
            )
            .expect("capped page");
        assert_eq!(
            page.total_count, 3,
            "total_count is the cap, not the tree's 5"
        );
        assert!(page.has_more, "a truncated walk always has more");
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.cursor_wire(), "2");
        assert_eq!(page.loaded_so_far, 2);
    }

    #[test]
    fn a_flat_page_is_never_served_to_a_plain_request() {
        let (svc, _fake) = flat_fake();
        let plain = ListDir::first(FsPath::fs("/f").unwrap());
        let flat = ListDir {
            flat: FlatMode::Mixed,
            ..ListDir::first(FsPath::fs("/f").unwrap())
        };
        let plain_page = svc.page(&plain).expect("plain page");
        assert!(
            svc.cached_page(&flat).is_none(),
            "the flat request must not hit the plain entry — different row sets, same path"
        );
        let flat_page = svc.page(&flat).expect("flat page");
        assert!(!Arc::ptr_eq(&plain_page, &flat_page), "two distinct pages");
        assert_eq!((plain_page.total_count, flat_page.total_count), (2, 5));
        assert!(
            svc.cached_page(&plain).is_some(),
            "and both are cached apart"
        );
        assert!(
            Arc::ptr_eq(&flat_page, &svc.page(&flat).expect("cached flat")),
            "the flat entry is served from the flat key"
        );
    }

    /// A source that asks for cancellation the first time it reads a *sub*directory: the deterministic
    /// form of "the user hit cancel while the flat walk was descending".
    struct CancelOnSecondRead {
        inner: Arc<Fake>,
        token: CancelToken,
        after: u64,
        reads: std::sync::atomic::AtomicU64,
    }

    impl FsSource for CancelOnSecondRead {
        fn read_dir(&self, path: &AbsPath) -> Result<Vec<DirEntryLike>, CoreError> {
            if self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= self.after {
                self.token.cancel();
            }
            self.inner.read_dir(path)
        }

        fn lstat(&self, path: &Path) -> Result<InfoEntry, CoreError> {
            self.inner.lstat(path)
        }
    }

    #[test]
    fn the_flat_walk_cancels_on_a_directory_boundary() {
        let fake = Arc::new(Fake::new());
        fake.add_tree("/r", vec![dir("d1"), dir("d2")]);
        fake.add_tree("/r/d1", vec![file("x", 1, 1).0]);
        fake.add_tree("/r/d2", vec![file("y", 1, 1).0]);
        let token = CancelToken::new();
        let src = Arc::new(CancelOnSecondRead {
            inner: Arc::clone(&fake),
            token: token.clone(),
            after: 1,
            reads: std::sync::atomic::AtomicU64::new(0),
        });
        let svc = DirService::new(
            src as Arc<dyn FsSource>,
            Arc::new(Limits::default()),
            SizeService::memory_only(&Limits::default()),
        );
        let err = svc
            .read_page_flat(
                &FsPath::fs("/r").unwrap(),
                None,
                10,
                SortSpec::DEFAULT_SORT,
                FlatMode::Mixed,
                &token,
            )
            .expect_err("cancelled");
        assert!(matches!(err, CoreError::Cancelled), "{err:?}");
        // Uncancelled, the same walk completes — the cancellation was the token's, not the tree's.
        let svc = DirService::new(
            fake as Arc<dyn FsSource>,
            Arc::new(Limits::default()),
            SizeService::memory_only(&Limits::default()),
        );
        let page = svc
            .read_page_flat(
                &FsPath::fs("/r").unwrap(),
                None,
                10,
                SortSpec::DEFAULT_SORT,
                FlatMode::Mixed,
                &CancelToken::new(),
            )
            .expect("uncancelled");
        assert_eq!(page.total_count, 4, "d1, d2, x, y");
    }

    // The claim this file used to pin (`size_cache_is_keyed_canonically`) lives with the key type
    // now: `store::sizes::a_cleaned_spelling_is_the_same_row_as_the_clean_one`.
}

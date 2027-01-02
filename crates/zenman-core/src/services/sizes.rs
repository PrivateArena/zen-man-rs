//! The folder-size cache service (`docs/size-cache-design.md` §7): the memory mirror, the batch
//! resolver, the invalidation math, the mutation ring and its proof, and the durable queue with
//! its worker thread.
//!
//! This module never names `redb` — it talks to [`crate::store::sizes`] through [`SizeKey`]s and
//! [`SizeRecord`]s, the seam design §7 draws so the engine choice is one file's problem.
//!
//! # Keys, not paths
//!
//! Everything here speaks [`SizeKey`] (F1, §4): a host directory is
//! [`SizeKey::host(&AbsPath)`](SizeKey::host) — the one lossless entry point, because
//! `FsPath::relative` is lossy text — and an archive store is [`SizeKey::archive`]. Every planned
//! caller already holds an `AbsPath` (`Session::dir_size`, `Session::cached_dir_sizes`,
//! `DirService::build_entry`'s `host.join_rel(&row.rel)`, the walk, every `IndexOp` variant), so
//! the callers build the key and this service never has to guess which spelling of a path it was
//! handed. The one place that still translates is [`SizeService::note_ops`], whose ops carry
//! `AbsPath` subjects.
//!
//! # The shape of a read and a write
//!
//! * **Reads** answer from the mirror (one `Mutex`, §7's correction: the seq read, the ring
//!   append and the mirror insert must be atomic against invalidation, so they share one lock).
//!   A mirror miss falls through to the store in **one** read transaction per batch, never per
//!   row (§8's read-path rule); the transaction is dropped before the answer is returned, so no
//!   snapshot pins space against page reuse.
//! * **Writes** are never applied here and now: [`record_walk`](SizeService::record_walk) and
//!   [`note_ops`](SizeService::note_ops) update the mirror synchronously (that is the layer the UI
//!   reads, so `--` reappears on the next frame, §10.6) and queue the durable half to **one worker
//!   thread**, which coalesces (≤ 200 ms, ≤ 50 000 rows), applies removes before upserts in one
//!   write transaction, and picks the durability per §9.3 — `Immediate` when the batch contains a
//!   remove, `None` otherwise. The UI thread never touches a write transaction, because redb's
//!   `begin_write` *blocks*.
//! * **Store failures degrade, never propagate**: the worker notes the error once, stops writing
//!   for the current coalescing window, and the service keeps answering from the mirror — the
//!   same "degrade, don't fail" shape as [`crate::store::sql`]'s open errors in `Session::open`.
//!   The deletes that are already queued are kept (bounded) and retried, because §9.3's asymmetry
//!   says a lost upsert costs a re-walk while a lost delete re-materialises a wrong number.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::index::intent::IndexOp;
use crate::limits::Limits;
use crate::path::AbsPath;
use crate::store::sizes::{
    F_FROM_CACHE, F_SUBTREE_KNOWN, SizeBatch, SizeKey, SizeOpenOpts, SizeReader, SizeRecord,
    SizeStore,
};

/// The file the persistent mode owns, beside `zen-man.db` (design §14: derived from the data
/// directory, like `icons_dir()` is).
pub const SIZES_FILE_NAME: &str = "sizes.redb";

/// The worker's coalescing window (§7: "≤200 ms").
const COALESCE_WINDOW: Duration = Duration::from_millis(200);
/// The worker's batch cap in rows (§7: "≤50 000 rows"); hitting it commits without waiting.
const COALESCE_ROW_CAP: usize = 50_000;

/// A path removed while a Size Tree tab owned it, with the caller's best-known totals (the
/// delta-credit input of [`SizeService::note_removals_credited`], `size-tree` design §8.5's
/// no-re-walk rule; `size-cache` §9.3's pair-in-one-unit).
///
/// `is_dir` subjects take their exact totals from the service's own cached row (`bytes`,
/// `files`, `dirs` all live there); the `bytes`/`files` pair on this struct is the hint for
/// **file** subjects only, which have no row by design (`size-cache` §5: rows are directories).
#[derive(Clone, Debug)]
pub struct RemovedSubject {
    /// The removed path's store key (`SizeKey::host` for every caller today).
    pub key: SizeKey,
    /// `true` when the subject was a directory: its row (and subtree range) go with it.
    pub is_dir: bool,
    /// Total bytes — the service's own row for a dir subject, the caller's hint for a file.
    pub bytes: u64,
    /// Total file count, same sourcing as `bytes`.
    pub files: u64,
}

/// A walk's right to write its rows (§8.4): the `seq` the walk read at start, plus the root it
/// was for. `record_walk` compares the captured `seq` against the mutation ring under the one
/// lock, and drops (or discards) any batch a mutation landed inside.
#[derive(Clone, Debug)]
pub struct WalkProof {
    /// [`SizeService::proof`] snapshots `Memory.seq` at walk start.
    pub seq: u64,
    /// The directory the walk started from. §8.3's rule ("ancestors above the root are not
    /// written") is enforced against it by [`SizeService::record_walk`], and it is what a log
    /// line quotes.
    pub root: SizeKey,
}

/// The mirror's per-row footprint estimate: the encoded key, the 32-byte record, and the entry's
/// bookkeeping (`tick`, `bytes_hint`, map node). An estimate is enough: the cap is a memory bound,
/// and eviction means "unknown", never "wrong" (§7).
fn mirror_footprint(key: &[u8]) -> usize {
    key.len() + 64
}

/// One key's newest claim: which `seq` named it (for §8.4's "mutated since the walk started") and
/// when the claim happened, in the same clock as `SizeRecord::walked_at` (for F7's "is the row this
/// read found the one an invalidation was supposed to delete").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RingClaim {
    seq: u64,
    at: i64,
}

/// A mirrored row plus what it was charged to the cap.
#[derive(Clone, Copy, Debug)]
struct MirrorEntry {
    record: SizeRecord,
    charged: usize,
    /// LRU clock: bumped on every read, and the ordering key of the `Memory::lru` index (§7's
    /// "LRU by a per-hit tick, the `BoundedCache` idea, not the type" — the mirror must be
    /// range-scannable, and `BoundedCache`'s eviction *scan* is O(n) per victim, which in a
    /// 100 000-entry mirror is the 30-43 s stall this index replaces).
    tick: u64,
}

/// Everything under the one lock (§7): the mirror, the mutation ring, and the sequence they are
/// ordered against.
#[derive(Debug)]
struct Memory {
    mirror: BTreeMap<SizeKey, MirrorEntry>,
    /// `(tick, key)` for every mirror row, kept exactly in step with `mirror`. The key is part of
    /// the ordering so a tick collision (two rows touched in one operation) cannot drop an entry
    /// off the index; eviction is `pop_first`, i.e. O(log n) per victim.
    lru: BTreeSet<(u64, SizeKey)>,
    /// Keys claimed mutated, by the `seq` that claimed them (§8.4). The per-`seq` groups are what
    /// the overflow policy drops; [`Memory::ring_keys`] is the same set, ordered for the probe.
    ring: BTreeMap<u64, Vec<SizeKey>>,
    /// Every key in the ring → the newest claim of it. §8.4's probe asks whether any ring key lies
    /// in `[row, row+\1)`, which is one range descent here instead of a scan of the ring (a
    /// 10 000-op invalidation puts 10 000 keys in it — review A4's lesson about a per-row linear
    /// scan over a set like that).
    ring_keys: BTreeMap<SizeKey, RingClaim>,
    /// The clock of the newest claim (`RingClaim::at`), so a read can answer "nothing has been
    /// invalidated since this row was written" without touching the map at all.
    last_claim: i64,
    seq: u64,
    /// The oldest `seq` the ring can **no longer** see — the last one the overflow policy dropped
    /// (§8.4). A proof at exactly `low_water` is still covered (it needs `low_water + 1` onwards,
    /// which the ring holds); one below it is not, and its whole batch is discarded.
    low_water: u64,
    /// Mirror footprint against `limits.size_cache_mirror_bytes`.
    bytes: usize,
    tick: u64,
}

impl Memory {
    fn new() -> Self {
        Self {
            mirror: BTreeMap::new(),
            lru: BTreeSet::new(),
            ring: BTreeMap::new(),
            ring_keys: BTreeMap::new(),
            last_claim: 0,
            seq: 0,
            // Nothing has been claimed, so the ring covers everything from here on.
            low_water: 0,
            bytes: 0,
            tick: 0,
        }
    }

    /// Read and refresh recency, or report a miss (the caller decides what a miss means; expired
    /// rows are removed by the caller, not here, so the age policy lives with `Limits`).
    fn mirror_get(&mut self, key: &SizeKey) -> Option<SizeRecord> {
        let entry = self.mirror.get_mut(key)?;
        self.lru.remove(&(entry.tick, key.clone()));
        self.tick += 1;
        entry.tick = self.tick;
        self.lru.insert((self.tick, key.clone()));
        Some(entry.record)
    }

    fn mirror_insert(&mut self, key: SizeKey, record: SizeRecord) {
        self.tick += 1;
        let charged = mirror_footprint(key.bytes());
        let tick = self.tick;
        // A re-insert is a touch: the stale index entry has the old tick in its ordering key.
        if let Some(old) = self.mirror.get(&key) {
            self.lru.remove(&(old.tick, key.clone()));
        }
        self.lru.insert((tick, key.clone()));
        if let Some(old) = self.mirror.insert(
            key,
            MirrorEntry {
                record,
                charged,
                tick,
            },
        ) {
            self.bytes -= old.charged;
        }
        self.bytes += charged;
    }

    fn mirror_remove(&mut self, key: &SizeKey) {
        if let Some(entry) = self.mirror.remove(key) {
            self.lru.remove(&(entry.tick, key.clone()));
            self.bytes -= entry.charged;
        }
    }

    /// Drop every mirror row in `[lo, hi)`.
    fn mirror_remove_range(&mut self, lo: &[u8], hi: &[u8]) {
        let doomed: Vec<SizeKey> = self
            .mirror
            .range(SizeKey::from_raw(lo.to_vec())..SizeKey::from_raw(hi.to_vec()))
            .map(|(k, _)| k.clone())
            .collect();
        for k in doomed {
            self.mirror_remove(&k);
        }
    }

    /// `true` when the mirror holds this key **or any strict descendant of it** — one range
    /// descent over the key-ordered map (§8.4's probe shape), never a scan.
    fn mirror_has_at_or_under(&self, key: &SizeKey) -> bool {
        let (lo, hi) = key.self_or_subtree_bounds();
        self.mirror
            .range(SizeKey::from_raw(lo)..SizeKey::from_raw(hi))
            .next()
            .is_some()
    }

    /// Drop every mirror row older than `epoch` and return how many went (§13's prune, mirror half:
    /// the layer the UI reads must stop promising a row the prune has decided is gone, which is the
    /// same "synchronous in memory, queued on disk" split §9.3 draws for an invalidation). No ring
    /// claim is owed: a pruned row is *old*, and a walk that lands afterwards brings a `walked_at`
    /// of its own, which is a fresh measurement and not a resurrection.
    fn prune_mirror(&mut self, epoch: i64) -> usize {
        let doomed: Vec<SizeKey> = self
            .mirror
            .iter()
            .filter(|(_, entry)| entry.record.walked_at < epoch)
            .map(|(key, _)| key.clone())
            .collect();
        let count = doomed.len();
        for key in doomed {
            self.mirror_remove(&key);
        }
        count
    }

    /// Evict least-recently-touched rows until the cap holds, by popping the front of the LRU
    /// index. The first version of this copied `BoundedCache`'s `min_by_key` scan, which measured
    /// 30-43 s for one 1024-row `record_walk` into the default 8 MiB mirror (review A3) — and
    /// `record_walk` holds this lock, so that was a global stall, not a slow walk.
    fn mirror_evict(&mut self, cap: usize) {
        while self.bytes > cap {
            let Some((_tick, key)) = self.lru.pop_first() else {
                break;
            };
            if let Some(entry) = self.mirror.remove(&key) {
                self.bytes -= entry.charged;
            }
        }
    }

    /// §8.4/§9.4's marker: bump `seq` and name these keys as mutating, under the lock the caller
    /// already holds. Both `claim_mutating` (the app's own mutations, claimed *before* the files
    /// change) and `note_ops` (an invalidation *is* a claim, F2) go through here, so the sequence
    /// *read seq → filter → insert* can never observe one without the other.
    fn claim(&mut self, keys: &[SizeKey], at: i64) {
        if keys.is_empty() {
            return;
        }
        self.seq += 1;
        let seq = self.seq;
        for key in keys {
            self.ring_keys.insert(key.clone(), RingClaim { seq, at });
        }
        self.last_claim = at;
        self.ring.insert(seq, keys.to_vec());
    }

    /// The ring's overflow policy (§8.4): drop the oldest claims until the retained key count
    /// fits `cap`, remembering the newest `seq` that left. The count is in **keys**, not slots:
    /// one 10 000-op invalidation is one slot and 10 000 keys, and the bound exists to keep the
    /// probe and the memory honest.
    fn trim_ring(&mut self, cap: usize) {
        // `ring.len() > 1`: the newest claim is never dropped, however many keys it names — it is
        // the one F7's read guard still needs while its deletes are in the queue. Everything older
        // goes, and `low_water` records the newest seq that left, so a proof that would have needed
        // it is discarded whole (§8.4) rather than filtered against a hole.
        while self.ring_keys.len() > cap && self.ring.len() > 1 {
            let Some((dropped, keys)) = self.ring.pop_first() else {
                break;
            };
            for key in &keys {
                // Only forget the index entry when this group was the *newest* claim of that
                // key; a later claim has already overwritten it and must survive.
                if self.ring_keys.get(key).is_some_and(|c| c.seq == dropped) {
                    self.ring_keys.remove(key);
                }
            }
            self.low_water = dropped;
        }
    }

    /// §8.4's filter: `true` when the ring names a key at or below `row` after `since`, i.e.
    /// `row`'s total is a lie. A ring key `M` makes `row` a lie iff `row` is ancestor-or-self of
    /// `M` ([`SizeKey::is_ancestor_or_self`]), which at the byte level is exactly
    /// `M ∈ [row, row+\1)` — the range this probes.
    fn mutated_since(&self, since: u64, row: &SizeKey) -> bool {
        self.claimed_at_or_above(row, |claim| claim.seq > since)
    }

    /// F7: `true` when an invalidation happened *after* this stored row was written, at or above
    /// `row`. Such a row is the one that delete was supposed to remove — and if a read still finds
    /// it in the file, the durable half has not landed yet (§9.3 queues the delete; the mirror drop
    /// is synchronous). Returning it, or putting it back in the mirror, is how a `--` that the user
    /// was owed turns into the wrong number the next frame: answer unknown instead.
    ///
    /// The comparison is in seconds (`walked_at`'s clock), so a row written in the same second as
    /// the claim is kept: that row is either genuinely newer, or it is the racing case
    /// [`mutated_since`](Self::mutated_since) already catches by `seq`.
    fn invalidated_after(&self, row: &SizeKey, walked_at: i64) -> bool {
        if self.last_claim <= walked_at {
            // Nothing claimed since this row was written: no queued delete can be waiting for it.
            return false;
        }
        // (a) a claim at or below the row — something changed under it, so its total is the lie.
        if self.claimed_at_or_above(row, |claim| claim.at > walked_at) {
            return true;
        }
        // (b) a claim *above* the row — the row is inside a subtree an invalidation deleted in
        // memory and has not yet deleted in the file, so the copy the store still hands back is
        // the corpse of a delete in flight. The cut-points are the whole list (§4 rule 3), so
        // this is `depth` descents, not a scan.
        row.ancestors().any(|anc| {
            self.ring_keys
                .get(&SizeKey::from_raw(anc.to_vec()))
                .is_some_and(|claim| claim.at > walked_at)
        })
    }

    fn claimed_at_or_above(&self, row: &SizeKey, pick: impl Fn(&RingClaim) -> bool) -> bool {
        let hi = SizeKey::from_raw(row.subtree_end());
        self.ring_keys
            .range((Bound::Included(row), Bound::Excluded(&hi)))
            .any(|(_key, claim)| pick(claim))
    }
}

/// The queue's messages to the worker thread (§7's durable queue).
enum SizeMsg {
    /// Rows a walk proved: applied last in a batch, after the removes.
    Upsert { rows: Vec<(Vec<u8>, SizeRecord)> },
    /// Exact keys to delete (an invalidation's subject and ancestor chains, sorted and deduped).
    Remove(Vec<Vec<u8>>),
    /// One `[lo, hi)` subtree range to delete.
    SubtreeRemove { lo: Vec<u8>, hi: Vec<u8> },
    /// Delta credit (`size-tree` §8.5's no-re-walk delete, `size-cache` §9.3's pair in one
    /// unit): ancestor rows rewritten, subject rows and subject subtrees removed. Merged into
    /// [`Pending`] as a single message so the ancestor rewrite and the subject delete commit in
    /// **one** `write_batch` transaction — split across two commits, a crash between them
    /// re-materialises a wrong total either way, which is exactly what §9.3's asymmetry
    /// forbids.
    Credit {
        /// Rewritten ancestor rows (byte-ordered keys, one per credited strict ancestor).
        upserts: Vec<(Vec<u8>, SizeRecord)>,
        /// Subject keys (and a fallback subject's whole §9.2 chain) to delete.
        removes: Vec<Vec<u8>>,
        /// Subject subtree ranges (and fallback subjects' ranges) to delete.
        ranges: Vec<(Vec<u8>, Vec<u8>)>,
    },
    /// Commit everything queued so far `Immediate` and answer on the channel when the fsync is
    /// done (§9.3: the flush is how a lazy batch becomes durable).
    Flush(Sender<()>),
    /// Delete every row older than `epoch` and answer with the count (§13's user-triggered
    /// prune). A message and not a call because the delete opens a **write transaction**, which
    /// §7 permits only on this thread — `begin_write` blocks, and a frame that blocks is a frozen
    /// window. See [`SizeService::prune_before`].
    Prune {
        /// Rows with `walked_at` strictly below this unix second go.
        epoch: i64,
        /// Where the number of durable rows deleted answers.
        ack: Sender<usize>,
    },
}

/// The worker's coalescing state. Later messages win per key — a remove queued before an upsert
/// must not resurrect-protect a key the walk re-proved afterwards — so applying "removes before
/// upserts" inside one batch is safe only because the merge already resolved the order.
#[derive(Default)]
struct Pending {
    removes: BTreeSet<Vec<u8>>,
    ranges: BTreeSet<(Vec<u8>, Vec<u8>)>,
    upserts: BTreeMap<Vec<u8>, SizeRecord>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.removes.is_empty() && self.ranges.is_empty() && self.upserts.is_empty()
    }

    /// The batch-cap measure (§7's "≤50 000 rows"). Ranges count: a `note_ops` of 20 000 subtree
    /// removes against an empty upsert map used to report zero rows, so the cap never fired and
    /// the worker kept merging (review B2's 6.7 s flush).
    fn rows(&self) -> usize {
        self.removes.len() + self.upserts.len() + self.ranges.len()
    }

    fn push(&mut self, msg: SizeMsg) {
        match msg {
            SizeMsg::Upsert { rows } => {
                for (key, record) in rows {
                    // A row re-proved after an invalidation wins over the delete (§9.3's batch
                    // order is removes-then-upserts, so the merge has to know which came last).
                    self.removes.remove(&key);
                    self.upserts.insert(key, record);
                }
            }
            SizeMsg::Remove(keys) => {
                for key in keys {
                    self.upserts.remove(&key);
                    self.removes.insert(key);
                }
            }
            SizeMsg::SubtreeRemove { lo, hi } => {
                // The upsert map is *not* filtered here: that per-message `retain` was O(ranges ×
                // upserts) (review B2), and the answer only has to be right once, at
                // `take_batch`. See [`Pending::apply_ranges`].
                self.ranges.insert((lo, hi));
            }
            SizeMsg::Credit {
                upserts,
                removes,
                ranges,
            } => {
                // One unit, one order: upserts first, then removes, then ranges — the same
                // merge algebra as the three arms above, and the removes still win a key an
                // upsert named (a fallback subject's §9.2 chain may cross a credited chain in
                // the same call, and the delete is the conservative half). Upsert and remove
                // keys of one credit are disjoint by construction; the overlap case is the
                // fallback's, and it must delete.
                for (key, record) in upserts {
                    self.removes.remove(&key);
                    self.upserts.insert(key, record);
                }
                for key in removes {
                    self.upserts.remove(&key);
                    self.removes.insert(key);
                }
                for (lo, hi) in ranges {
                    self.ranges.insert((lo, hi));
                }
            }
            SizeMsg::Flush(_) => {
                // Handled by the worker before the merge; a flush never reaches the batch.
            }
            SizeMsg::Prune { .. } => {
                // As with the flush: the worker answers a prune on the spot, and its write
                // transaction runs *after* whatever was queued has been committed (§13), so a
                // prune is never a row in a batch — and a row the prune is about to delete can
                // never be re-published behind it.
            }
        }
    }

    /// Fold the queued subtree ranges into the pending upsert map **once**, and return the merged
    /// (disjoint, byte-ordered) ranges the batch will delete. Both collections are already in
    /// byte order, so merging the ranges and sweeping the rows is linear.
    fn apply_ranges(&mut self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut merged: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (lo, hi) in std::mem::take(&mut self.ranges) {
            match merged.last_mut() {
                // Touching or overlapping: one union range is all the store needs.
                Some(last) if lo <= last.1 => {
                    if hi > last.1 {
                        last.1 = hi;
                    }
                }
                _ => merged.push((lo, hi)),
            }
        }
        if merged.is_empty() {
            return merged;
        }
        let mut kept: Vec<(Vec<u8>, SizeRecord)> = Vec::with_capacity(self.upserts.len());
        let mut win = 0usize;
        for (key, record) in std::mem::take(&mut self.upserts) {
            while win < merged.len() && key >= merged[win].1 {
                win += 1;
            }
            if win < merged.len() && key >= merged[win].0 {
                // A queued row the range kills: the delete was the later claim for that subtree.
                continue;
            }
            kept.push((key, record));
        }
        self.upserts = kept.into_iter().collect();
        merged
    }

    fn take_batch(&mut self, force_durable: bool) -> SizeBatch {
        let subtree_removes = self.apply_ranges();
        SizeBatch {
            removes: std::mem::take(&mut self.removes).into_iter().collect(),
            subtree_removes,
            upserts: std::mem::take(&mut self.upserts).into_iter().collect(),
            force_durable,
        }
    }

    /// Put a failed batch's deletes back (§9.3: losing a delete re-materialises a wrong number,
    /// so the delete is what survives a retry; the upserts are re-walkable).
    fn requeue_deletes(&mut self, batch: SizeBatch) {
        self.removes.extend(batch.removes);
        self.ranges.extend(batch.subtree_removes);
    }

    /// No file to write to: keep the deletes, bounded, and drop the upserts. `pop_last` drops the
    /// *deepest* keys, so a chain keeps its ancestors — the rows whose loss costs the most re-work.
    fn keep_deletes_bounded(&mut self, cap: usize) {
        self.upserts.clear();
        while self.removes.len() > cap {
            self.removes.pop_last();
        }
        while self.ranges.len() > cap {
            self.ranges.pop_last();
        }
    }
}

/// The parts the worker and the service share, behind `Arc`s the worker can hold without a
/// reference back to the `SizeService` (whose `Drop` joins the worker — a cycle would deadlock).
struct Shared {
    /// The published read handle, `None` until the worker's open succeeds (§14: until then every
    /// `resolve` answers from the mirror alone, which renders `--`, which is today's behaviour).
    readers: Mutex<Option<Arc<SizeReader>>>,
    /// Set once the open attempt finished, successfully or not: "the worker is serving".
    ready: AtomicBool,
    /// The one note the degrade path writes: §14's `StartupNote::SizeCacheDisabled(reason)` text,
    /// which `Session::announce_size_note` reads once the worker has settled.
    note: Mutex<Option<String>>,
    /// §9.3 observability, mirrored from the store after every commit so the numbers outlive the
    /// worker (and its `Database`) — the durability tests read these.
    durable_commits: AtomicU64,
    /// Commits that asked for `Durability::None` and were granted it.
    lazy_commits: AtomicU64,
    /// Rows the store actually deleted, summed over every committed batch (§9.3's "~depth
    /// deletes" claim, which is otherwise only observable as the rows that remain).
    removed_keys: AtomicU64,
}

/// The folder-size cache: a bounded memory mirror of the store, a batch resolver, the
/// invalidation math, and one writer thread owning `sizes.redb` (§5, §7).
pub struct SizeService {
    limits: Arc<Limits>,
    mem: Mutex<Memory>,
    /// `None` in memory-only mode (and when the thread spawn failed): nothing is durable, ever.
    work: Mutex<Option<Sender<SizeMsg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shared: Arc<Shared>,
    /// §9.5's "not cached at all": keys under these prefixes are refused.
    denied: Mutex<Vec<SizeKey>>,
    /// Observability for the read path (and its test): keys that fell through to a store read.
    store_fallbacks: AtomicU64,
    /// … and the transactions those reads cost (F8: 40 keys in one batch must cost one, a
    /// per-child walk would cost one per child).
    store_txns: AtomicU64,
}

impl SizeService {
    /// A cache that never touches a file: every test's default, and what a `StoreMode::Ephemeral`
    /// or `NoDb` session gets (§14).
    #[must_use]
    pub fn memory_only(limits: &Limits) -> Arc<Self> {
        let shared = new_shared();
        // There is no open to wait for: a memory-only cache is in its final mode from the start.
        shared.ready.store(true, AtomicOrdering::Release);
        Arc::new(Self {
            limits: Arc::new(limits.clone()),
            mem: Mutex::new(Memory::new()),
            work: Mutex::new(None),
            worker: Mutex::new(None),
            shared: Arc::new(shared),
            denied: Mutex::new(Vec::new()),
            store_fallbacks: AtomicU64::new(0),
            store_txns: AtomicU64::new(0),
        })
    }

    /// A cache backed by `data_dir/sizes.redb`, opened — never before — by the one worker thread
    /// that owns it (§14: "startup cannot be slowed by this feature"; nothing in this constructor
    /// touches the filesystem). A failed open is noted, not returned: the service runs
    /// memory-only and the file is left untouched.
    #[must_use]
    pub fn persistent(data_dir: &Path, limits: &Limits) -> Arc<Self> {
        let limits = Arc::new(limits.clone());
        let (tx, rx) = channel::<SizeMsg>();
        let shared = Arc::new(new_shared());
        let denied = match AbsPath::from_path(data_dir) {
            Ok(abs) => vec![SizeKey::host(&abs)],
            // A data dir that is not an absolute path is a caller bug, and the worst case of
            // storing no denial is "rows under it are believed" — which §9.5 exists to prevent,
            // so say so in the note rather than fail the session.
            Err(_) => Vec::new(),
        };
        let service = Arc::new(Self {
            limits: Arc::clone(&limits),
            mem: Mutex::new(Memory::new()),
            work: Mutex::new(Some(tx)),
            worker: Mutex::new(None),
            shared: Arc::clone(&shared),
            denied: Mutex::new(denied),
            store_fallbacks: AtomicU64::new(0),
            store_txns: AtomicU64::new(0),
        });
        let path = data_dir.join(SIZES_FILE_NAME);
        let worker_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("zenman-size-cache".to_string())
            .spawn(move || worker_main(path, rx, worker_shared, limits));
        match spawned {
            Ok(handle) => *lock(&service.worker) = Some(handle),
            Err(e) => {
                // No thread: run as memory-only and say so (§14's degrade path — a failed spawn
                // is a resource-exhausted machine, not a size-cache bug to retry). Dropping the
                // receiver's peer means the queue sends become no-ops.
                *lock(&service.work) = None;
                *lock(&shared.note) = Some(format!("size-cache worker thread: {e}"));
                shared.ready.store(true, AtomicOrdering::Release);
            }
        }
        service
    }

    /// §9.5: is `key` under a prefix the cache refuses? The size walk asks once per child
    /// directory, because a directory whose row will be refused cannot be claimed by its parent's
    /// [`crate::store::sizes::F_SUBTREE_KNOWN`] — that flag's promise (§6) is "every child directory
    /// has a row", and a refused row is no row. Measurement is unaffected: the denial is about
    /// caching, not about counting bytes.
    #[must_use]
    pub fn is_denied(&self, key: &SizeKey) -> bool {
        let denied = lock(&self.denied);
        denied.iter().any(|p| p.is_ancestor_or_self(key))
    }

    /// Refuse to cache `key` or anything under it, from now on (§9.5: the app writes there through
    /// paths that report no ops — config saves, `install_icon`, the `.corrupt` copy — so a total
    /// that counted those bytes could never be kept honest). `persistent` denies the data directory
    /// on its own; `Session` adds its scratch paths here (`session.rs:624-634`).
    ///
    /// A refusal is also a **cleanup**: the rows the prefix already has are dropped from the mirror
    /// and queued for deletion from the store, because a row that survives the denial is still
    /// believed — a later walk would prune on it (§8.2 asks nothing but "clean row"), the parent
    /// would then promise a complete scan over a subtree the cache refuses to refresh (§6), and the
    /// row ages silently, which is the exact residual §9.5 exists to close. Deleting is also the
    /// only honest answer to a re-used data directory or a moved scratch path: the rows on disk may
    /// predate this process's denials entirely. The delete is queued like [`note_ops`]'s (§9.3: a
    /// batch containing a remove commits `Immediate`), so the mirror forgets synchronously and the
    /// file catches up on the worker's window — and, like `note_ops`, the drop is also a *claim*
    /// (F2), so no store read revives a row while that window is still open.
    ///
    /// The bare scheme is refused: `fs:` as a prefix would deny the whole host space, which §4
    /// rule 3 forbids as a *row* and §9.5 has no intention of forbidding as a *cache*. No key
    /// entry point produces such a value (F1); the guard is for [`SizeKey::from_raw`] bytes.
    ///
    /// [`note_ops`]: Self::note_ops
    pub fn add_denied(&self, key: &SizeKey) {
        if key.is_bare_scheme() {
            // Refused, silently: the entry points cannot produce such a key (F1), so the only way
            // to hand one over is [`SizeKey::from_raw`] on foreign bytes, and the answer to "deny
            // the whole `fs:` space" is no, not a panic in a debug build.
            return;
        }
        // `mem` before `denied`, the order `record_walk` takes them in: one walk holding the memory
        // lock cannot then be told "denied" and still be inserting its rows.
        let mut mem = lock(&self.mem);
        {
            let mut denied = lock(&self.denied);
            if !denied.iter().any(|p| p.bytes() == key.bytes()) {
                denied.push(key.clone());
            }
        }
        // (a) the mirror, self-and-subtree in one range (`[key, key+\1)`, §4 rule 2), then (b) the
        // durable queue. An *ancestor* row is left alone: the denial changes nothing about the bytes
        // under it, so the ancestor's total is still what its own walk measured.
        let (lo, hi) = key.self_or_subtree_bounds();
        mem.mirror_remove_range(&lo, &hi);
        // The claim that makes the drop stick (F2's lesson, applied to a refusal): until the queued
        // delete lands, the *file* still hands these rows back, and without a claim in the ring a
        // plain `lookup` would re-mirror the corpse of a delete in flight
        // (`invalidated_after`, which is exactly the guard `note_ops` relies on).
        let keys = [key.clone()];
        mem.claim(&keys, now_epoch_secs());
        let cap = self.limits.size_cache_proof_ring.max(1);
        mem.trim_ring(cap);
        let _ = self.send(SizeMsg::SubtreeRemove { lo, hi });
    }

    /// Snapshot the mutation sequence for a walk about to start (§8.4: the proof is captured at
    /// walk start, and `record_walk` honours any claim that landed since). `root` is the walk's
    /// own key: §8.3's "no rows above the root" is checked against it.
    #[must_use]
    pub fn proof(&self, root: &SizeKey) -> WalkProof {
        let mem = lock(&self.mem);
        WalkProof {
            seq: mem.seq,
            root: root.clone(),
        }
    }

    /// THE read (§8.1): one batch of directories, answered from the mirror, with misses resolved
    /// in one store transaction. A row older than `limits.size_cache_max_age` counts as unknown
    /// and is dropped from the mirror; any other row answers, flagged or not — `F_PARTIAL` and
    /// `F_FROM_CACHE` qualify the *walk* (what may be pruned on it), not the answer: a lower bound
    /// is still the best number the cache believes.
    ///
    /// Records, not [`FileSizes`](crate::metrics::FileSizes), because the page read and the walk
    /// prune (§8.2) want the same batched answer and only the prune can use the flags; a caller
    /// that wants the wire pair calls [`SizeRecord::sizes`].
    #[must_use]
    pub fn resolve(&self, dirs: &[&SizeKey]) -> Vec<Option<SizeRecord>> {
        // §12's page read and §8.2's batched prune question are the same operation; the two
        // names are kept because the two callers (§10.1's page materialisation and the walk)
        // read differently, and one of them is what `Session` will expose.
        self.lookup_many(dirs)
    }

    /// Many directories in one read transaction (§8.2 asks per child directory, and a cold
    /// 100 000-directory walk must not pay 100 000 `begin_read`s — review B4). The answer is
    /// aligned to `dirs`, misses included.
    #[must_use]
    pub fn lookup_many(&self, dirs: &[&SizeKey]) -> Vec<Option<SizeRecord>> {
        let now = now_epoch_secs();
        let mut out: Vec<Option<SizeRecord>> = vec![None; dirs.len()];
        let mut misses: Vec<(usize, &SizeKey)> = Vec::new();
        {
            let mut mem = lock(&self.mem);
            for (ix, key) in dirs.iter().enumerate() {
                match mem.mirror_get(key) {
                    Some(record) if self.fresh(record.walked_at, now) => out[ix] = Some(record),
                    Some(_) => mem.mirror_remove(key),
                    None => misses.push((ix, key)),
                }
            }
        }
        if misses.is_empty() {
            return out;
        }
        let Some(reader) = self.reader() else {
            return out;
        };
        // F7: the seq *before* the transaction opened. An invalidation that lands while the read
        // is in flight would otherwise re-materialise its row in the mirror on the next frame.
        let seq_before = lock(&self.mem).seq;
        let refs: Vec<&SizeKey> = misses.iter().map(|(_, key)| *key).collect();
        self.store_txns.fetch_add(1, AtomicOrdering::AcqRel);
        let Ok(rows) = reader.read_many(&refs) else {
            // A store read failure is not a user-facing error: `--` is always preferred to a
            // wrong number, and there is no wrong number here.
            return out;
        };
        self.store_fallbacks
            .fetch_add(misses.len() as u64, AtomicOrdering::AcqRel);
        let mut mem = lock(&self.mem);
        for ((ix, key), record) in misses.iter().zip(rows) {
            let Some(record) = record else { continue };
            if !self.fresh(record.walked_at, now) {
                continue;
            }
            // The racing invalidation (F7 proper): the answer may still stand for this frame, but
            // the race may not buy a row in the layer every later frame reads.
            if seq_before != mem.seq && mem.mutated_since(seq_before, key) {
                continue;
            }
            // The queued delete that has not reached the file yet: this row is the one that
            // invalidation was supposed to remove, so the frame is owed a `--`.
            if mem.invalidated_after(key, record.walked_at) {
                continue;
            }
            out[*ix] = Some(record);
            mem.mirror_insert((*key).clone(), record);
        }
        let cap = self.limits.size_cache_mirror_bytes;
        mem.mirror_evict(cap);
        drop(mem);
        out
    }

    /// One directory's record, mirror first then the store (§8.2's prune check; a page of children
    /// wants [`lookup_many`](Self::lookup_many), which costs one transaction, not one per child).
    #[must_use]
    pub fn lookup(&self, dir: &SizeKey) -> Option<SizeRecord> {
        let now = now_epoch_secs();
        {
            let mut mem = lock(&self.mem);
            if let Some(record) = mem.mirror_get(dir) {
                if self.fresh(record.walked_at, now) {
                    return Some(record);
                }
                mem.mirror_remove(dir);
            }
        }
        let reader = self.reader()?;
        // F7, as in `lookup_many`: snapshot the seq the store read is racing against.
        let seq_before = lock(&self.mem).seq;
        self.store_txns.fetch_add(1, AtomicOrdering::AcqRel);
        let record = reader
            .read_many(&[dir])
            .ok()?
            .into_iter()
            .next()
            .flatten()?;
        if !self.fresh(record.walked_at, now) {
            return None;
        }
        let mut mem = lock(&self.mem);
        if seq_before != mem.seq && mem.mutated_since(seq_before, dir) {
            // The read raced an invalidation: `--`, never the number it was racing (§2).
            return None;
        }
        if mem.invalidated_after(dir, record.walked_at) {
            return None;
        }
        mem.mirror_insert(dir.clone(), record);
        let cap = self.limits.size_cache_mirror_bytes;
        mem.mirror_evict(cap);
        Some(record)
    }

    /// `true` when the row promises every child directory has a row (design D6: one flag, then
    /// a prefix scan is a complete picture).
    #[must_use]
    pub fn subtree_known(&self, root: &SizeKey) -> bool {
        self.lookup(root)
            .is_some_and(|record| record.has_flag(F_SUBTREE_KNOWN))
    }

    /// This directory and its cached descendants, pre-order, capped (§12's Size Tree read).
    /// The store supplies the bulk and the mirror overrides it row by row (a landing walk
    /// refreshes rows before the durable batch runs).
    #[must_use]
    pub fn subtree(&self, root: &SizeKey, limit: usize) -> Vec<(SizeKey, SizeRecord)> {
        let mut rows: BTreeMap<SizeKey, SizeRecord> = BTreeMap::new();
        if let Some(reader) = self.reader()
            && let Ok(got) = reader.read_subtree(root, limit)
        {
            for (raw, record) in got {
                rows.insert(SizeKey::from_raw(raw), record);
            }
        }
        let (lo, hi) = root.self_or_subtree_bounds();
        let mem = lock(&self.mem);
        for (mirror_key, entry) in mem
            .mirror
            .range(SizeKey::from_raw(lo)..SizeKey::from_raw(hi))
        {
            rows.insert(mirror_key.clone(), entry.record);
        }
        drop(mem);
        rows.into_iter().take(limit).collect()
    }

    /// The `n` biggest rows the cache holds, descending by bytes, ties in pre-order (§13's "biggest
    /// 200 cached folders" question, §12's last table row).
    ///
    /// Both layers answer, and the **mirror wins a key it shares with the file**: the mirror is a
    /// window on the file, so in the healthy case every mirrored key is *also* a file row, and a
    /// merge with no identity in between them returned the same directory twice and spent the cap
    /// on the duplicate (review finding 2: `size_largest(4)` over four directories answered with
    /// two). One key, one row, the mirror's value — which is the rule `subtree` already applies
    /// and §10.6 states for every read. A row the file does not have yet (a walk that has not been
    /// committed, §9.3) is in the answer all the same.
    ///
    /// The heap compares `bytes`-then-key, and the key *is* the identity in pre-order (§4 rule 1),
    /// so a tie cannot be decided by which layer the row was read from. Allocation is per
    /// **survivor**, never per scanned row — the discipline
    /// [`LargestHeap`](crate::store::sizes::LargestHeap) exists to keep (§13's 500 k-row scan) — and
    /// the file's list is cut at `n + m` because at most `m` of the merged top-`n` can arrive from
    /// the mirror, so nothing below that line can reach the answer.
    ///
    /// **Call from a job, never from a frame:** this is a full range scan of the file (§13 —
    /// "hundreds of ms cold", which is right for a user-triggered verb and wrong for anything
    /// automatic). It is a *read*, so §7 allows the caller's own thread: read transactions are MVCC
    /// snapshots that never block the writer, and none of them escapes this call. The mirror lock is
    /// taken *after* the scan, never across it, so a walk on the worker cannot be made to wait for
    /// an analytics query.
    #[must_use]
    pub fn largest(&self, n: usize) -> Vec<(SizeKey, SizeRecord)> {
        if n == 0 {
            return Vec::new();
        }
        let fresh = self.mirror_len();
        let seed = n.saturating_add(fresh);
        // The file's rows first, and outside the lock: the scan is the slow half (§7), and the
        // worker needs the same lock to publish a walk.
        let mut file: Vec<(SizeKey, SizeRecord)> = Vec::new();
        if let Some(reader) = self.reader() {
            // A failed scan is "fewer rows than there are", never "a wrong number": the same
            // degradation every other read in this file answers with.
            if let Ok(rows) = reader.largest(seed) {
                file = rows
                    .into_iter()
                    .map(|(raw, record)| (SizeKey::from_raw(raw), record))
                    .collect();
            }
        }
        let mut merged: Vec<(SizeKey, SizeRecord)> = {
            let mem = lock(&self.mem);
            // Keyed by the encoded bytes, which is the one name both layers use for a directory.
            let mut rows: BTreeMap<&SizeKey, SizeRecord> =
                file.iter().map(|(key, r)| (key, *r)).collect();
            for (key, entry) in &mem.mirror {
                rows.insert(key, entry.record);
            }
            rows.into_iter()
                .map(|(key, record)| (key.clone(), record))
                .collect()
        };
        // The order `LargestHeap::finish` gives its survivors, rebuilt over the merged set because
        // the merge is where the bytes of a shared key change.
        merged.sort_unstable_by(|a, b| {
            b.1.bytes
                .cmp(&a.1.bytes)
                .then_with(|| a.0.bytes().cmp(b.0.bytes()))
        });
        merged.truncate(n);
        merged
    }

    /// Delete every row older than `epoch` (§13), and answer with the number the cache lost.
    ///
    /// Why this is a message to the worker and not a call: the delete half opens a **write
    /// transaction**, and `redb`'s `begin_write` *blocks* (§7) — a prune that ran on the UI thread
    /// would freeze the window until the worker's batch landed. So the mirror is trimmed here,
    /// synchronously (that is the layer every frame reads, and §9.3's rule is that the `--` shows up
    /// before the disk write does), and the durable scan runs on the worker thread, which commits
    /// what it has queued **first** so a walk's row cannot be re-published over the delete the
    /// caller just asked for.
    ///
    /// The answer is the durable count when there is one, and the mirror's own count when there is
    /// no file to ask (memory-only mode, or a store that never opened) — in the healthy case the
    /// mirror is a window on the file, so the two are the same number.
    ///
    /// **Call from a job**: this blocks until the worker's commit lands (one write transaction, one
    /// fsync, §9.3).
    pub fn prune_before(&self, epoch: i64) -> usize {
        let mirror_dropped = lock(&self.mem).prune_mirror(epoch);
        let (ack_tx, ack_rx) = channel();
        {
            let guard = lock(&self.work);
            let Some(sender) = guard.as_ref() else {
                return mirror_dropped;
            };
            if sender.send(SizeMsg::Prune { epoch, ack: ack_tx }).is_err() {
                return mirror_dropped;
            }
        }
        match ack_rx.recv() {
            // A healthy file that held nothing old answers `0`, and its mirror held nothing old
            // either (the mirror is a window on the file): the two branches agree.
            Ok(durable) if durable > 0 => durable,
            Ok(_) | Err(_) => mirror_dropped,
        }
    }

    /// Store a walk's rows, filtered by the proof (§8.4, exactly): equal `seq` ⇒ store; else drop
    /// any row that is an ancestor-or-self of a key claimed mutated since; `proof.seq <
    /// low_water` ⇒ discard the whole batch. §9.5's denied prefixes are refused regardless of the
    /// proof, and so is any row above the proof's root (§8.3: writing an ancestor would assert a
    /// total that omits the un-walked siblings — the one way to produce a confident wrong number,
    /// so this is a *drop*, not a debug-only assert: a walk with that bug loses rows instead of
    /// caching lies). The survivors go into the mirror synchronously and onto the durable queue
    /// under the same lock, so the queue order matches the mirror order.
    pub fn record_walk(&self, proof: &WalkProof, rows: Vec<(SizeKey, SizeRecord)>) {
        if rows.is_empty() {
            return;
        }
        let mut mem = lock(&self.mem);
        // One lock across *read seq → filter → insert* (§7): a `note_ops` cannot land between
        // the filter and the mirror insert and let a stale row through.
        if proof.seq < mem.low_water {
            // The ring overflowed and can no longer say what moved since this walk started: the
            // whole batch is unprovable (§8.4). Lost work costs a re-walk; a wrong number does not.
            return;
        }
        let denied = lock(&self.denied);
        let stale = proof.seq != mem.seq;
        let mut kept: Vec<(Vec<u8>, SizeRecord)> = Vec::with_capacity(rows.len());
        for (key, record) in rows {
            // §8.3: only the root's own subtree may be written by this walk.
            if !proof.root.is_ancestor_or_self(&key) {
                continue;
            }
            // §9.5: rows under the session's own data directory are never cached.
            if denied.iter().any(|p| p.is_ancestor_or_self(&key)) {
                continue;
            }
            if stale && mem.mutated_since(proof.seq, &key) {
                continue;
            }
            kept.push((key.bytes().to_vec(), record));
        }
        drop(denied);
        for (key, record) in &kept {
            mem.mirror_insert(SizeKey::from_raw(key.clone()), *record);
        }
        let cap = self.limits.size_cache_mirror_bytes;
        mem.mirror_evict(cap);
        // Queue under the same lock: the durable order then matches the mirror order, and the
        // worker's per-key merge (§9.3) sees the truth. `send` takes the queue lock *under* the
        // memory lock — no path takes them in the other order.
        if !kept.is_empty() {
            let _ = self.send(SizeMsg::Upsert { rows: kept });
        }
    }

    /// §9.4's pre-mutation marker: bump `seq` and append to the ring *before* the filesystem
    /// change, from the same sites that later call [`note_ops`](Self::note_ops). Memory-only,
    /// costs a `Vec` push, and it is what turns §8.4 from theatre into a real filter.
    pub fn claim_mutating(&self, dirs: &[&SizeKey]) {
        if dirs.is_empty() {
            return;
        }
        let keys: Vec<SizeKey> = dirs.iter().map(|k| (*k).clone()).collect();
        let at = now_epoch_secs();
        let mut mem = lock(&self.mem);
        mem.claim(&keys, at);
        let cap = self.limits.size_cache_proof_ring.max(1);
        mem.trim_ring(cap);
    }

    /// §9.2's unconditional triple, both sides of every op except `AttributesChanged` (mode bits
    /// are not in Σ `st_size`, so a `chmod -R` must not wipe ancestor chains for nothing): delete
    /// the subject, its whole subtree range, and every strict ancestor. An op on a path that may
    /// be an archive host also purges the `ar:<host>` store space, because the host file's bytes
    /// changed. The mirror drops synchronously; the deletes are queued sorted for the worker
    /// (§9.3: 10 000 ops ⇒ ~depth durable removes).
    ///
    /// An invalidation is also a **claim** (F2): it bumps `seq` and names its subjects in the
    /// ring, so a walk whose proof predates it cannot re-publish what was just deleted. The
    /// watcher path (`session.rs:2484-2490`) reports ops with no `claim_mutating` in front of
    /// them, and without this the stale walk both resurrected the row and cancelled its queued
    /// durable delete — a wrong number that survived restarts.
    ///
    /// Named `note_ops`, not `invalidate`, because `DirService::invalidate` (a listing invalidation
    /// by cause) and `Session::invalidate` (the same, per path) already own that verb with other
    /// meanings.
    pub fn note_ops(&self, ops: &[IndexOp]) {
        let mut exact: BTreeSet<SizeKey> = BTreeSet::new();
        let mut ranges: BTreeSet<(Vec<u8>, Vec<u8>)> = BTreeSet::new();
        let mut subjects: Vec<SizeKey> = Vec::new();
        for op in ops {
            if matches!(op, IndexOp::AttributesChanged { .. }) {
                continue;
            }
            let paths: Vec<&AbsPath> = match op {
                IndexOp::Renamed { from, to } | IndexOp::Moved { from, to } => vec![from, to],
                other => vec![other.subject()],
            };
            for path in paths {
                // Every `IndexOp` subject is a host path (§4's F1 rule: `SizeKey::host` is the
                // one entry point for `fs:`; an `ar:` subject would need an `FsPath`, which no
                // op variant carries yet — §1.8, §17.2).
                let key = SizeKey::host(path);
                subjects.push(key.clone());
                exact.insert(key.clone());
                let (lo, hi) = key.subtree_bounds();
                ranges.insert((lo, hi));
                for ancestor in key.ancestors() {
                    exact.insert(SizeKey::from_raw(ancestor.to_vec()));
                }
                // §9.2's archive rule: this path may name an archive host, whose store rows the
                // mutation just lied about. One more range, cheap when there are none.
                let host = SizeKey::archive_host_prefix(path);
                let (alo, ahi) = host.self_or_subtree_bounds();
                ranges.insert((alo, ahi));
            }
        }
        if exact.is_empty() && ranges.is_empty() {
            return;
        }
        let mut mem = lock(&self.mem);
        // F2, under the same lock as the mirror edits below: the claim and the delete are one
        // step, so no walk can slip between "the ring knows" and "the mirror forgot".
        mem.claim(&subjects, now_epoch_secs());
        // §9.2 rule 3 needs no second pass over the mirror: every strict ancestor of a subject is
        // in `exact` and is deleted, so no row survives with a flag that has just become a lie
        // (the loop this replaces was provably vacuous *and* quadratic — review A4).
        for key in &exact {
            mem.mirror_remove(key);
        }
        for (lo, hi) in &ranges {
            mem.mirror_remove_range(lo, hi);
        }
        let cap = self.limits.size_cache_proof_ring.max(1);
        mem.trim_ring(cap);
        // Queue under the same lock (see `record_walk`'s note): the worker's merge resolves
        // per-key order, so the queue must reflect the true order of claims.
        let removes: Vec<Vec<u8>> = exact.into_iter().map(|k| k.bytes().to_vec()).collect();
        let _ = self.send(SizeMsg::Remove(removes));
        for (lo, hi) in ranges {
            let _ = self.send(SizeMsg::SubtreeRemove { lo, hi });
        }
    }

    /// The cache's "the OS says this directory is gone" note: a directory the engine just tried
    /// to read and the filesystem refused with `NotFound` gets the §9.2 triple — its row, its
    /// subtree range and every strict ancestor — dropped through [`note_ops`](Self::note_ops)
    /// with one [`IndexOp::Deleted`], so the parent's cached total (which still counted the
    /// dead child's bytes) goes too and the deletes ride the next coalesced `Immediate` batch
    /// (§9.3). Like `dir_size_fresh`'s reset this is a **sizes-only** note — nothing the user
    /// indexed is known to have changed, so it never goes through `Session::note_index` (§9.5's
    /// shape) — and like every `note_ops` caller this one never waits on `flush()`: a job
    /// thread must not block on an fsync.
    ///
    /// The **guard first** is the contract: a repeated "gone" signal costs reads only. Once the
    /// cache has forgotten the path, [`knows_at_or_under`](Self::knows_at_or_under) says no and
    /// the call is a no-op — no mirror claim against the mutation ring, no queued removes, no
    /// durable commit.
    pub fn note_missing(&self, dir: &AbsPath) {
        if !self.knows_at_or_under(&SizeKey::host(dir)) {
            return;
        }
        self.note_ops(std::slice::from_ref(&IndexOp::Deleted {
            path: dir.clone(),
        }));
    }

    /// Does the cache hold `key` or anything under it? Mirror first — one `BTreeMap` range
    /// descent under the existing lock. On a mirror miss the file gets the cheapest existing
    /// question (`read_subtree` capped at one row: a read transaction, never a dirty writer),
    /// and any error maps to `false`: a probe that failed must not cause a write, and a lost
    /// note only ever costs a re-walk, never a wrong number (§2). No reader (memory-only
    /// session) means the mirror's `false` is final.
    fn knows_at_or_under(&self, key: &SizeKey) -> bool {
        if lock(&self.mem).mirror_has_at_or_under(key) {
            return true;
        }
        match self.reader() {
            Some(reader) => reader
                .read_subtree(key, 1)
                .is_ok_and(|rows| !rows.is_empty()),
            None => false,
        }
    }

    /// The delta half of a Size-Tree delete (`size-tree` design §8.5's "get the numbers back"
    /// without a re-walk; `size-cache` §9.2's triple, minus the ancestor deletions).
    ///
    /// Where [`note_ops`](Self::note_ops) deletes the whole §9.2 triple for a removed path, this
    /// **subtracts** instead: each removed subject's total comes off every strict ancestor row
    /// still in the mirror, `F_SUBTREE_KNOWN` is kept (the flag asserts row *existence* per child
    /// dir, and removing one child's row does not falsify it for the rest — clearing it would
    /// force the re-walk this call exists to avoid), `F_PARTIAL` is kept verbatim (lower bound −
    /// lower bound = lower bound, §8.6's flag propagation), and `F_FROM_CACHE` is added — the
    /// credited total was assembled from cached children, not re-read from disk (diagnostic only,
    /// §12). Only the subject's own row is deleted (plus its subtree range, for a dir).
    ///
    /// * Totals: a dir subject uses the service's own cached row — it is the only holder of
    ///   `dirs` (`Tab::sizes`' `FileSizes` has no room, §12/D10); a file subject uses the
    ///   caller's hint, since files have no row by design (§5). A subject with neither falls
    ///   back to the plain §9.2 triple **inside this call** — that path's ancestors go the way
    ///   `note_ops` would have taken them, which is the Size Tree's re-arm gate's cue for one
    ///   prune walk (today's behaviour, no regression).
    /// * `walked_at` is stamped **now**, not kept: the claim below has `at == now`, and with the
    ///   old stamp F7(a)'s `claim.at > walked_at` would make the row's own durable copy
    ///   permanently unreadable after a mirror eviction — a `--`-after-eviction bug.
    /// * Underflow clamps with `saturating_sub` and touches no flag: underflow means the cache
    ///   was already lying, the delta did not create the doubt, and forcing `--` here would
    ///   re-walk a tree whose numbers are no worse than they were a frame ago.
    /// * Proof/ring ordering (§8.4, F2): the claim of every subject happens under the same lock
    ///   as the mirror edits, so a walk whose proof predates the delete dies in
    ///   [`record_walk`](Self::record_walk)'s filter — the subject's ring key lies inside every
    ///   strict ancestor's probe range, and a stale walk cannot resurrect the pre-delete total.
    /// * Durability (§9.3, §7): the rewritten rows and the deletes leave as **one**
    ///   [`SizeMsg::Credit`], so the ancestor rewrite and the subject delete share one write
    ///   transaction — the pair must never split across commits.
    ///
    /// Subjects that nest (both a directory and something under it in one call) keep the
    /// outermost only: its row's total already contains the inner one's, and crediting both
    /// would subtract twice. Returns the number of subjects whose totals were actually credited
    /// (fallbacks excluded — the caller's toast detail).
    pub fn note_removals_credited(&self, subjects: &[RemovedSubject]) -> usize {
        if subjects.is_empty() {
            return 0;
        }
        let now = now_epoch_secs();
        let mut mem = lock(&self.mem);
        // F2, under the same lock as every mirror edit below: the claim names every subject, so
        // no walk can slip between "the ring knows" and "the mirror subtracted".
        let keys: Vec<SizeKey> = subjects.iter().map(|s| s.key.clone()).collect();
        mem.claim(&keys, now);
        let cap = self.limits.size_cache_proof_ring.max(1);
        mem.trim_ring(cap);
        // Drop nested subjects before any total is read — **against every other subject, not
        // only earlier ones**: with `[inner, outer]` an earlier-only check keeps both, the outer
        // pre-read still contains the inner, and the ancestors lose the inner's bytes twice
        // (confidently, with `F_SUBTREE_KNOWN` kept). Keep the outermost of a chain; for one key
        // spelled twice, keep the first spelling. Then read every total *before* any row is
        // removed — a subject's subtree delete would otherwise erase a later subject's row
        // inside the same call.
        let kept: Vec<usize> = subjects
            .iter()
            .enumerate()
            .filter(|(ix, s)| {
                !subjects.iter().enumerate().any(|(j, o)| {
                    j != *ix && o.key.is_ancestor_or_self(&s.key) && (o.key != s.key || j < *ix)
                })
            })
            .map(|(ix, _)| ix)
            .collect();
        let totals: Vec<Option<(u64, u64, u32)>> = kept
            .iter()
            .map(|&ix| {
                let s = &subjects[ix];
                if s.is_dir {
                    // dirs delta = the subject's own descendant dirs + the subject itself.
                    mem.mirror_get(&s.key)
                        .map(|row| (row.bytes, row.files, row.dirs.saturating_add(1)))
                } else if s.bytes > 0 || s.files > 0 {
                    Some((s.bytes, s.files, 0))
                } else {
                    None
                }
            })
            .collect();
        let mut credited = 0usize;
        let mut upserts: Vec<(Vec<u8>, SizeRecord)> = Vec::new();
        let mut removes: Vec<Vec<u8>> = Vec::new();
        let mut ranges: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        // Pass 1, credits: subtract, delete only the subject. A missing ancestor is skipped —
        // its store copy reads `--` from the claim moment on (F7(a)), which is the same visible
        // answer as deleting it, and higher ancestors are still credited independently.
        for (&ix, total) in kept.iter().zip(&totals) {
            let s = &subjects[ix];
            let Some((b, f, d)) = *total else {
                continue;
            };
            let before = upserts.len();
            for ancestor in s.key.ancestors() {
                let anc = SizeKey::from_raw(ancestor.to_vec());
                if let Some(row) = mem.mirror_get(&anc) {
                    let next = SizeRecord {
                        bytes: row.bytes.saturating_sub(b),
                        files: row.files.saturating_sub(f),
                        dirs: row.dirs.saturating_sub(d),
                        walked_at: now,
                        flags: row.flags | F_FROM_CACHE,
                    };
                    mem.mirror_insert(anc.clone(), next);
                    upserts.push((anc.bytes().to_vec(), next));
                }
            }
            mem.mirror_remove(&s.key);
            removes.push(s.key.bytes().to_vec());
            if s.is_dir {
                let (lo, hi) = s.key.subtree_bounds();
                mem.mirror_remove_range(&lo, &hi);
                ranges.push((lo, hi));
            }
            // The count only credits subjects whose chain actually moved a row (nit: a subject
            // whose every ancestor is missing rewrote nothing).
            if upserts.len() > before {
                credited += 1;
            }
        }
        // Pass 2, fallbacks: the §9.2 triple for subjects with no known total, applied after
        // every credit so a triple never deletes a row this call just rewrote and then has the
        // queue delete anyway — the remove wins per key in `Pending::push`, and the mirror must
        // end where the queue will.
        for (&ix, total) in kept.iter().zip(&totals) {
            if total.is_some() {
                continue;
            }
            let s = &subjects[ix];
            mem.mirror_remove(&s.key);
            removes.push(s.key.bytes().to_vec());
            let (lo, hi) = s.key.subtree_bounds();
            mem.mirror_remove_range(&lo, &hi);
            ranges.push((lo, hi));
            for ancestor in s.key.ancestors() {
                let anc = SizeKey::from_raw(ancestor.to_vec());
                mem.mirror_remove(&anc);
                removes.push(anc.bytes().to_vec());
            }
        }
        // One message, one batch (§9.3's pair): never split this into three sends.
        let _ = self.send(SizeMsg::Credit {
            upserts,
            removes,
            ranges,
        });
        credited
    }

    /// Make the cache durable before returning: the exit path, a `Recalculate`, the tests (§9.3).
    /// Memory-only mode answers immediately — there is nothing to make durable. A store that failed
    /// with a retryable reason is re-opened here, which is §14's "retrying the open later is a
    /// plain second open" and the only caller of
    /// [`crate::store::sizes::SizeStoreError::is_retryable`].
    ///
    /// A queue with rows commits them `Immediate`; an empty queue commits only when a previous lazy
    /// batch has not been promised a durable follow-up yet (`Worker::promote_lazy`), which is what
    /// lets the shell's autosave tick call this without paying a syscall every time. Rows a power
    /// cut would lose anyway cost a re-walk, never a wrong number (§9.3).
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = channel();
        {
            let guard = lock(&self.work);
            let Some(sender) = guard.as_ref() else {
                return;
            };
            if sender.send(SizeMsg::Flush(ack_tx)).is_err() {
                return; // the worker is gone; the service is memory-only from here.
            }
        }
        // Block until the worker's `Immediate` commit lands. A disconnected ack means the worker
        // died between the send and the commit — degraded, noted, and never a hang.
        let _ = ack_rx.recv();
    }

    /// Mirror rows currently held (the future Settings panel's number, and the tests' eye). The
    /// mirror is a bounded window on the cache, not the cache: the store's own count is
    /// [`crate::store::sizes::SizeStoreStats::rows`].
    #[must_use]
    pub fn mirror_len(&self) -> usize {
        lock(&self.mem).mirror.len()
    }

    /// `true` when the mirror holds no rows (the cold-start assertion).
    #[must_use]
    pub fn is_mirror_empty(&self) -> bool {
        self.mirror_len() == 0
    }

    /// `true` when the service is in its final mode: the worker's open attempt finished
    /// (successfully or not), or this is a memory-only cache. Before that, `resolve` answers from
    /// a mirror that is still empty, which renders `--` — exactly today's behaviour (§14).
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(AtomicOrdering::Acquire)
    }

    /// The one-sentence reason the cache is not durable (`SizeStoreError`'s text, or the spawn
    /// failure), `None` while the file is healthy. §14's `StartupNote::SizeCacheDisabled` payload:
    /// `Session::open` takes it when the failure was synchronous (the spawn), and
    /// `Session::announce_size_note` takes it from the first poll after the worker reports.
    #[must_use]
    pub fn failure_note(&self) -> Option<String> {
        lock(&self.shared.note).clone()
    }

    /// Keys that fell through to a store read so far (the read-path test's assertion). Part of
    /// the diagnostic-counter family (`store_fallback_reads`, [`store_read_txns`](Self::store_read_txns),
    /// [`durable_commits`](Self::durable_commits), [`lazy_commits`](Self::lazy_commits),
    /// [`durable_removed_keys`](Self::durable_removed_keys)): all `pub` on one rule, because they
    /// are the seams a cost/behaviour test counts on — including integration tests outside this
    /// crate (`tests/size_tree.rs` counts `store_read_txns`).
    #[must_use]
    pub fn store_fallback_reads(&self) -> u64 {
        self.store_fallbacks.load(AtomicOrdering::Acquire)
    }

    /// Read transactions this service opened (F8's bound: a page, not a row). Also the seam a
    /// frame-cost test counts on: `Size Tree` §8's pass must not open one per logic frame, and a
    /// miss in [`lookup`](Self::lookup) is exactly such a transaction. Same family and same rule
    /// as [`store_fallback_reads`](Self::store_fallback_reads).
    #[must_use]
    pub fn store_read_txns(&self) -> u64 {
        self.store_txns.load(AtomicOrdering::Acquire)
    }

    /// Commits the worker made with the `Immediate` (fsync) policy (§9.3). The policy applied,
    /// counted by the store that applied it; a swapped policy makes this and
    /// [`lazy_commits`](Self::lazy_commits) disagree with the batch shapes in the tests. Same
    /// diagnostic-counter family as [`store_fallback_reads`](Self::store_fallback_reads).
    #[must_use]
    pub fn durable_commits(&self) -> u64 {
        self.shared.durable_commits.load(AtomicOrdering::Acquire)
    }

    /// Commits the worker made with `Durability::None` (upsert-only batches). Same family as
    /// [`store_fallback_reads`](Self::store_fallback_reads).
    #[must_use]
    pub fn lazy_commits(&self) -> u64 {
        self.shared.lazy_commits.load(AtomicOrdering::Acquire)
    }

    /// Rows the store actually deleted across every committed batch: the number §9.3's "~depth
    /// deletes" claim is about, which "rows that remain" cannot distinguish from "nothing was
    /// attempted". Same diagnostic-counter family as
    /// [`store_fallback_reads`](Self::store_fallback_reads).
    #[must_use]
    pub fn durable_removed_keys(&self) -> u64 {
        self.shared.removed_keys.load(AtomicOrdering::Acquire)
    }

    fn fresh(&self, walked_at: i64, now: i64) -> bool {
        match self.limits.size_cache_max_age {
            None => true,
            Some(age) => {
                now.saturating_sub(walked_at) <= i64::try_from(age.as_secs()).unwrap_or(i64::MAX)
            }
        }
    }

    fn reader(&self) -> Option<Arc<SizeReader>> {
        lock(&self.shared.readers).clone()
    }

    fn send(&self, msg: SizeMsg) -> bool {
        let guard = lock(&self.work);
        match guard.as_ref() {
            Some(sender) => sender.send(msg).is_ok(),
            None => false,
        }
    }
}

impl Drop for SizeService {
    fn drop(&mut self) {
        // Close the queue and join: the worker commits whatever remains with `force_durable`
        // when the sender goes away (§7's lifetime rule, `Session` owning the service).
        drop(lock(&self.work).take());
        let handle = lock(&self.worker).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// The worker's state: the file, the queue, and the two facts about the last failure that decide
/// whether a later attempt is worth making (§14).
struct Worker {
    path: PathBuf,
    opts: SizeOpenOpts,
    limits: Arc<Limits>,
    shared: Arc<Shared>,
    /// The store, once an open has succeeded. The worker owns it, and with it every write
    /// transaction (§7).
    store: Option<SizeStore>,
    /// The last open or batch failed: writes stop until a `flush()` retries (§14's "note it once,
    /// keep serving the mirror"), reads keep working through the published handle.
    failed: bool,
    /// The last failure was of the kind a second open can fix
    /// ([`crate::store::sizes::SizeStoreError::is_retryable`], whose only caller is `commit`). It
    /// only *drives* a retry while `store` is `None` — i.e. when this process never opened the
    /// file — so a retry can never meet the in-process `DatabaseAlreadyOpen` that our own
    /// published read handle would cause.
    retryable: bool,
    pending: Pending,
    queued_since: Instant,
    /// A [`crate::store::sizes::BatchReport`] was committed `Durability::None` and has not been
    /// followed by a durable one yet, so the cache holds bytes that a power cut would cost a
    /// re-walk of. `flush()` owes those a promotion (§9.3), and it is the only reason an
    /// *empty* batch is ever worth a transaction.
    promote_lazy: bool,
}

impl Worker {
    fn new(path: PathBuf, shared: Arc<Shared>, limits: Arc<Limits>) -> Self {
        let opts = SizeOpenOpts {
            cache_bytes: limits.size_cache_mirror_bytes,
            repair_budget: Duration::from_millis(limits.size_cache_repair_budget_ms),
        };
        Self {
            path,
            opts,
            limits,
            shared,
            store: None,
            failed: false,
            retryable: false,
            pending: Pending::default(),
            queued_since: Instant::now(),
            promote_lazy: false,
        }
    }

    /// §14's open (and its "retrying the open later is a plain second open"): bounded in time,
    /// never deleting, and the first quiescent point — the age prune (§13) runs here, then the
    /// compaction that may shrink the file it just emptied (§14): the cache's vacuum, on the one
    /// handle nothing else holds, before `shared.ready` is set.
    fn open(&mut self) {
        match SizeStore::open(&self.path, &self.opts) {
            Ok(mut store) => {
                // §13's backstop, before any reader handle exists (§7's quiescent point): rows
                // nobody has re-walked inside `size_cache_max_age` leave the file now, so the
                // compaction below has live bytes under half the file to act on. A prune failure
                // is *not* an open failure: the rows it missed still answer unknown through
                // `fresh()` (§2) and the next open retries.
                if let Some(age) = self.limits.size_cache_max_age {
                    let epoch = now_epoch_secs()
                        .saturating_sub(i64::try_from(age.as_secs()).unwrap_or(i64::MAX));
                    match store.prune_before(epoch) {
                        Ok(removed) => {
                            self.shared
                                .removed_keys
                                .fetch_add(removed as u64, AtomicOrdering::AcqRel);
                            self.mirror_counters();
                        }
                        // The same shape as `Worker::prune`'s error half: the handle stays (a
                        // failed scan is not a damaged file), the reason is noted once.
                        Err(e) => {
                            self.failed = true;
                            self.retryable = e.is_retryable();
                            note_once(&self.shared, &e.to_string());
                            self.mirror_counters();
                        }
                    }
                }
                // Before any reader handle exists (§7's quiescent point).
                maybe_compact(&mut store);
                let reader = Arc::new(store.reader());
                *lock(&self.shared.readers) = Some(reader);
                self.store = Some(store);
                self.failed = false;
                self.retryable = false;
                self.mirror_counters();
            }
            Err(e) => {
                note_once(&self.shared, &e.to_string());
                self.failed = true;
                self.retryable = e.is_retryable();
                self.store = None;
            }
        }
        self.shared.ready.store(true, AtomicOrdering::Release);
    }

    /// §13's prune, run on the only thread allowed to open a write transaction (§7). The queued
    /// rows go to the file **first**: a walk that landed inside the coalescing window is otherwise
    /// invisible to the scan (so a stale row the caller asked to delete would survive), and the
    /// same row could then be committed *after* the delete, resurrecting it. Committing first makes
    /// both orders impossible, and it is the reason this is not folded into the next batch.
    ///
    /// A store that never opened, or one whose scan failed, answers `0`: the caller already got its
    /// mirror trimmed, and a lost prune costs the rows a re-scan of the file, never a wrong number.
    fn prune(&mut self, epoch: i64) -> usize {
        self.commit(true);
        let Some(store) = self.store.as_mut() else {
            return 0;
        };
        match store.prune_before(epoch) {
            Ok(removed) => {
                self.failed = false;
                self.mirror_counters();
                removed
            }
            Err(e) => {
                // Like a failed batch: the handle stays (a failed scan is not a damaged file), the
                // reason is noted once, and the caller's number is `0`.
                self.failed = true;
                self.retryable = e.is_retryable();
                note_once(&self.shared, &e.to_string());
                self.mirror_counters();
                0
            }
        }
    }

    /// Mirror the store's commit counters into [`Shared`], where the service (and its tests) can
    /// still read them after the worker's `Database` is gone.
    fn mirror_counters(&mut self) {
        let Some(counts) = self
            .store
            .as_ref()
            .map(|s| (s.durable_commits() as u64, s.lazy_commits() as u64))
        else {
            return;
        };
        self.shared
            .durable_commits
            .store(counts.0, AtomicOrdering::Release);
        self.shared
            .lazy_commits
            .store(counts.1, AtomicOrdering::Release);
    }

    /// Apply what is queued. `force` is the `flush()`/shutdown path: it re-opens a store the last
    /// attempt lost (§14's "retrying the open later is a plain second open") and commits even
    /// after a failure, because that is the promise `flush()` makes. A non-forced commit against a
    /// failed store is skipped — the deletes stay queued, they are not dropped per window.
    fn commit(&mut self, force: bool) {
        if self.pending.is_empty() && !force {
            return;
        }
        if self.failed && !force {
            return;
        }
        if self.store.is_none() && self.retryable {
            // §14's "retrying the open later is a plain second open", on the one path that owes a
            // result to a caller: `flush()`.
            self.open();
        }
        if self.store.is_none() {
            // Still no file to write to: keep the deletes (§9.3's asymmetry — losing a delete
            // re-materialises a wrong number), drop the upserts (a lost row costs a re-walk), and
            // stay bounded until a later flush finds the file again.
            let cap = self.limits.size_cache_proof_ring.max(1);
            self.pending.keep_deletes_bounded(cap);
            return;
        }
        let batch = self.pending.take_batch(force);
        let nothing_to_do = batch.removes.is_empty()
            && batch.subtree_removes.is_empty()
            && batch.upserts.is_empty();
        // An empty batch is a transaction, and a transaction is an fsync when forced — so an idle
        // `flush()` on a save tick would pay a syscall for nothing. It is worth paying only when a
        // lazy batch is still un-promised (§9.3's asymmetry: that data is a re-walk, not a wrong
        // number, so it waits for a *reason* to be written); a delete is never in an empty batch.
        if nothing_to_do && !(batch.force_durable && self.promote_lazy) {
            return;
        }
        let written = match self.store.as_mut() {
            Some(store) => store.write_batch(&batch),
            // Unreachable — the branch above returns when there is no store — but the safe answer
            // to a surprise is to put the deletes back on the queue, not to panic (§9.3: a lost
            // delete is the wrong number, and `expect` is banned on this path).
            None => {
                self.pending.requeue_deletes(batch);
                return;
            }
        };
        match written {
            Ok(report) => {
                self.failed = false;
                self.promote_lazy = !report.durable;
                self.shared
                    .removed_keys
                    .fetch_add(report.removed_total() as u64, AtomicOrdering::AcqRel);
                self.mirror_counters();
            }
            Err(e) => {
                // The batch is atomic: nothing was applied, so the deletes go back on the queue
                // and a later commit — or the next flush — can still make them real.
                self.failed = true;
                // The handle stays: a failed *batch* does not invalidate the `Database`, and
                // re-opening a path this process still holds would only meet
                // `DatabaseAlreadyOpen`. Only an open that never succeeded is retried.
                self.retryable = e.is_retryable();
                note_once(&self.shared, &e.to_string());
                self.pending.requeue_deletes(batch);
                let cap = self.limits.size_cache_proof_ring.max(1);
                self.pending.keep_deletes_bounded(cap);
                self.mirror_counters();
            }
        }
    }
}

/// The worker's loop: open (bounded, §14), publish, coalesce, commit, and on any store error note
/// once and keep serving the mirror. Never panics: a size cache that cannot be written is a lost
/// re-walk, not a dead session.
fn worker_main(path: PathBuf, rx: Receiver<SizeMsg>, shared: Arc<Shared>, limits: Arc<Limits>) {
    let mut worker = Worker::new(path, shared, limits);
    worker.open();
    'worker: loop {
        // Wait for the next message; with a half-full batch, wait at most the rest of the
        // coalescing window, then commit what arrived (§7: "whatever is queued, ≤200 ms").
        let msg = if worker.pending.is_empty() {
            match rx.recv() {
                Ok(msg) => Some(msg),
                // The service dropped its sender: this is the shutdown path. An empty-batch
                // `Immediate` commit here is what makes earlier `Durability::None` batches real
                // (§9.3), so it runs even when there is nothing queued.
                Err(_) => {
                    // The shutdown path: commit whatever is queued, and promote a lazy batch that
                    // never got its durable follow-up. `Worker` owns the store's handle, but the
                    // published reader keeps the `Database` alive past this point, so redb's own
                    // drop-promotion cannot be relied on here (§9.3).
                    worker.commit(true);
                    break 'worker;
                }
            }
        } else {
            let remaining = COALESCE_WINDOW.saturating_sub(worker.queued_since.elapsed());
            match rx.recv_timeout(remaining) {
                Ok(msg) => Some(msg),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    worker.commit(true);
                    break 'worker;
                }
            }
        };
        match msg {
            Some(SizeMsg::Flush(ack)) => {
                worker.commit(true);
                let _ = ack.send(());
                worker.queued_since = Instant::now();
            }
            Some(SizeMsg::Prune { epoch, ack }) => {
                let removed = worker.prune(epoch);
                let _ = ack.send(removed);
                worker.queued_since = Instant::now();
            }
            Some(other) => {
                if worker.pending.is_empty() {
                    worker.queued_since = Instant::now();
                }
                worker.pending.push(other);
                if worker.pending.rows() >= COALESCE_ROW_CAP {
                    worker.commit(false);
                    worker.queued_since = Instant::now();
                }
            }
            None => {
                // The window expired with rows queued.
                worker.commit(false);
                worker.queued_since = Instant::now();
            }
        }
    }
    // §14's second quiescent point would be here, after the shutdown flush — but a published
    // reader defeats the exclusivity proof, so compaction stays a step-9 decision (see the design
    // §7 note); the durable commit above is what shutdown owes.
}

/// §14: compact at the quiescent point when the live bytes have fallen under half the file.
/// Right after open this store holds the only handle, so the exclusivity proof holds by
/// construction; a refusal or failure is simply the next open's problem.
fn maybe_compact(store: &mut SizeStore) {
    let Ok(stats) = store.stats() else { return };
    if stats.file_bytes == 0 || stats.approximate_live_bytes * 2 >= stats.file_bytes {
        return;
    }
    let _ = store.compact();
}

fn note_once(shared: &Shared, why: &str) {
    let mut note = lock(&shared.note);
    if note.is_none() {
        *note = Some(why.to_string());
    }
}

fn new_shared() -> Shared {
    Shared {
        readers: Mutex::new(None),
        ready: AtomicBool::new(false),
        note: Mutex::new(None),
        durable_commits: AtomicU64::new(0),
        lazy_commits: AtomicU64::new(0),
        removed_keys: AtomicU64::new(0),
    }
}

/// The current unix seconds, the same clock `walked_at` stores.
pub(crate) fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Lock, ignoring poisoning: every field behind these locks is either fully updated or untouched,
/// so one bad job must not disable the cache for the session — the same helper `services/dirs.rs`
/// and `index/watcher.rs` keep per module (the crate's house form of the `PoisonError::into_inner`
/// one-liner; the third copy this replaces was the complaint, and the answer is one name).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::FsPath;
    use crate::scratch::Scratch;
    use crate::store::sizes::{F_FROM_CACHE, F_PARTIAL, SizeOpenOpts};

    fn abs(text: &str) -> AbsPath {
        AbsPath::from_path(text).expect("absolute test path")
    }

    /// The only way a test can name a host directory, exactly as production must (F1).
    fn key(text: &str) -> SizeKey {
        SizeKey::host(&abs(text))
    }

    /// Does the mirror/store answer for this host directory? The keys are cheap to build, and a
    /// test that leaked one to keep a reference alive would be a worse shape than the call.
    fn has(svc: &SizeService, text: &str) -> bool {
        svc.lookup(&key(text)).is_some()
    }

    fn ar_key(host: &str, nested: Option<&str>, member: &str) -> SizeKey {
        let path = FsPath::archive(abs(host), nested.map(str::to_string), member)
            .expect("archive store path");
        SizeKey::archive(&path).expect("archive key")
    }

    fn rec(bytes: u64, walked_at: i64, flags: u16) -> SizeRecord {
        SizeRecord {
            bytes,
            files: bytes % 100,
            dirs: 0,
            walked_at,
            flags,
        }
    }

    fn row(text: &str, record: SizeRecord) -> (SizeKey, SizeRecord) {
        (key(text), record)
    }

    fn proof_for(svc: &SizeService, root: &str) -> WalkProof {
        svc.proof(&key(root))
    }

    fn wait_ready(svc: &SizeService) {
        for _ in 0..2_500 {
            if svc.is_ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the worker never finished its open attempt");
    }

    /// Wait for `done` to become true, so the worker's timing is a condition and not a sleep.
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what} never happened");
    }

    fn reopen(dir: &Path) -> SizeStore {
        SizeStore::open(
            &dir.join(SIZES_FILE_NAME),
            &SizeOpenOpts {
                cache_bytes: 1024 * 1024,
                repair_budget: Duration::from_secs(5),
            },
        )
        .expect("reopened after the worker joined")
    }

    fn limits(build: impl FnOnce(&mut Limits)) -> Limits {
        // These tests are about the cache's *machinery*, and their fixtures date rows to 1970
        // (`rec(bytes, 5_000, flags)`); the shipped default age would call every one of them
        // expired. Tests that are about the age set it explicitly (`Some(60)` etc.) on top.
        let mut l = Limits {
            size_cache_max_age: None,
            ..Limits::default()
        };
        build(&mut l);
        l
    }

    // --------------------------------------------------------------------------------  the mirror

    #[test]
    fn the_mirror_evicts_the_least_recently_used_row_at_its_byte_cap() {
        // One entry is `key.len() + 64` charged; the key here is 6 bytes, so ~70 each, and the cap
        // admits two.
        let svc = SizeService::memory_only(&limits(|l| l.size_cache_mirror_bytes = 150));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(1, 1, 0))]);
        svc.record_walk(&proof, vec![row("/b", rec(2, 1, 0))]);
        assert_eq!(svc.mirror_len(), 2, "two fit");
        svc.record_walk(&proof, vec![row("/c", rec(3, 1, 0))]);
        assert_eq!(svc.mirror_len(), 2, "three do not");
        assert!(has(&svc, "/c"), "the new row is in");
        assert!(
            !has(&svc, "/a"),
            "the coldest (inserted first, never re-read) is out — and out means unknown, not wrong"
        );
    }

    #[test]
    fn a_re_read_row_survives_eviction_over_a_cold_one() {
        let svc = SizeService::memory_only(&limits(|l| l.size_cache_mirror_bytes = 150));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(1, 1, 0))]);
        svc.record_walk(&proof, vec![row("/b", rec(2, 1, 0))]);
        assert!(has(&svc, "/a"), "touch /a so it is warmer");
        svc.record_walk(&proof, vec![row("/c", rec(3, 1, 0))]);
        assert!(has(&svc, "/a"));
        assert!(!has(&svc, "/b"));
    }

    #[test]
    fn an_expired_row_is_dropped_from_the_mirror_and_answers_unknown() {
        let svc = SizeService::memory_only(&limits(|l| {
            l.size_cache_max_age = Some(Duration::from_secs(60));
        }));
        let proof = proof_for(&svc, "/");
        // `walked_at` in the past beyond the age: the walk wrote it, the mirror holds it, the read
        // policy rejects it (§2: max-age is the backstop, not the walk's problem).
        svc.record_walk(&proof, vec![row("/old", rec(9, 1_000, 0))]);
        let answers = svc.resolve(&[&key("/old")]);
        assert_eq!(answers, vec![None], "60 s cannot reach back to 1970");
        assert_eq!(svc.mirror_len(), 0, "and the row is gone, not re-believed");
    }

    #[test]
    fn a_fresh_row_with_no_flags_or_a_qualifying_flag_still_answers() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/clean", rec(1, 5_000, 0)),
                row("/partial", rec(2, 5_000, F_PARTIAL)),
                row("/cached", rec(3, 5_000, F_FROM_CACHE)),
            ],
        );
        let answers = svc.resolve(&[&key("/clean"), &key("/partial"), &key("/cached")]);
        let bytes: Vec<u64> = answers.iter().map(|a| a.expect("answers").bytes).collect();
        assert_eq!(bytes, [1, 2, 3], "flags qualify the walk, not the answer");
        // … and the record still says which of them was a lower bound (§8.2's prune reads this).
        let flags: Vec<u16> = answers
            .iter()
            .map(|a| a.expect("answers").flags)
            .rev()
            .collect();
        assert_eq!(flags, vec![F_FROM_CACHE, F_PARTIAL, 0]);
        // The wire pair is one call away for the listing row.
        assert_eq!(
            answers[0].expect("a").sizes(),
            crate::metrics::FileSizes {
                bytes: 1,
                files: Some(1)
            }
        );
    }

    // F12/§8.2: a file key is a miss, and it must never hit the same-named directory's row.
    #[test]
    fn a_file_key_misses_and_never_hits_the_directory_of_the_same_name() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(11, 5_000, 0))]);
        // `/a/b.txt` is a file: no walk writes it, and reading it must not borrow `/a`'s number.
        assert!(!has(&svc, "/a/b.txt"));
        assert_eq!(
            svc.resolve(&[&key("/a/b.txt"), &key("/a")]),
            vec![None, Some(rec(11, 5_000, 0))],
            "one key, one answer: the batch does not shift or leak"
        );
    }

    // --------------------------------------------------------------------------------  the proof

    #[test]
    fn a_stale_proof_drops_the_rows_a_mutation_touched_and_stores_the_rest() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.claim_mutating(&[&key("/a/b")]);
        // `/a/b` (the mutated key itself) and `/a` (an ancestor — a child changed under it) are
        // lies now; `/z` is untouched. Descendants are not this filter's job: they die with the
        // invalidation's subtree delete, which runs on both sides of the same op (§9.2).
        svc.record_walk(
            &proof,
            vec![
                row("/a/b", rec(1, 1, 0)),
                row("/a", rec(2, 1, 0)),
                row("/z", rec(3, 1, 0)),
            ],
        );
        assert!(!has(&svc, "/a/b"), "the mutated subject itself");
        assert!(!has(&svc, "/a"), "its ancestor chain");
        assert!(has(&svc, "/z"), "everything else lands");
    }

    #[test]
    fn a_fresh_proof_stores_everything() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(1, 1, 0))]);
        svc.claim_mutating(&[&key("/other")]);
        let fresh = proof_for(&svc, "/");
        svc.record_walk(&fresh, vec![row("/b", rec(2, 1, 0))]);
        assert!(has(&svc, "/a"));
        assert!(has(&svc, "/b"));
    }

    #[test]
    fn ring_overflow_discards_the_whole_stale_batch() {
        let svc = SizeService::memory_only(&limits(|l| l.size_cache_proof_ring = 1));
        let stale = proof_for(&svc, "/");
        svc.claim_mutating(&[&key("/one")]);
        svc.claim_mutating(&[&key("/two")]);
        // The ring now covers only `/two`; it can no longer say what happened since `stale.seq`,
        // so nothing from that walk is trustworthy (§8.4's overflow policy).
        svc.record_walk(
            &stale,
            vec![row("/a", rec(1, 1, 0)), row("/b", rec(2, 1, 0))],
        );
        assert_eq!(
            svc.mirror_len(),
            0,
            "the whole batch is discarded, not filtered"
        );
    }

    // §8.3: a row above the walk's root would assert a total that omits the un-walked siblings.
    #[test]
    fn a_row_above_the_walk_root_is_dropped_not_cached() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/a/b");
        svc.record_walk(
            &proof,
            vec![
                row("/a/b", rec(1, 1, 0)),
                row("/a/b/c", rec(2, 1, 0)),
                // The two lies a buggy walk could tell: the parent, and a directory off to the
                // side that this walk never entered at all.
                row("/a", rec(3, 1, 0)),
                row("/elsewhere", rec(4, 1, 0)),
            ],
        );
        assert!(has(&svc, "/a/b"), "the root itself lands");
        assert!(has(&svc, "/a/b/c"), "and its children");
        assert!(
            !has(&svc, "/a"),
            "§8.3: an ancestor of the root is never written, and the drop is not a debug-only \
             assertion — a walk with that bug loses rows, it never caches a wrong total"
        );
        assert!(!has(&svc, "/elsewhere"));
        assert_eq!(svc.mirror_len(), 2);
    }

    // --------------------------------------------------------------------------------  invalidation

    #[test]
    fn note_ops_deletes_the_subject_the_subtree_and_the_whole_ancestor_chain() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/", rec(0, 1, F_SUBTREE_KNOWN)),
                row("/a", rec(1, 1, F_SUBTREE_KNOWN)),
                row("/a/b", rec(2, 1, F_SUBTREE_KNOWN)),
                row("/a/b/c", rec(3, 1, 0)),
                row("/sibling", rec(4, 1, F_SUBTREE_KNOWN)),
            ],
        );
        svc.note_ops(&[IndexOp::Created {
            path: abs("/a/b/c/new.txt"),
        }]);
        for text in ["/", "/a", "/a/b", "/a/b/c"] {
            assert!(!has(&svc, text), "{text} is part of the chain");
        }
        assert!(
            has(&svc, "/sibling"),
            "a row off the chain is untouched, flag and all: §9.2 rule 3's survivors are exactly \
             the rows that are not ancestors of a subject, and a scan for them would be vacuous \
             (review A4)"
        );
        assert_eq!(svc.mirror_len(), 1);
    }

    // F2: an invalidation is also a claim. The watcher reports `Created`/`Pruned` with no
    // `claim_mutating` in front of them (`session.rs:2484-2490`), so without the seq bump a walk
    // whose proof predates the op re-publishes the deleted row *and* cancels its queued durable
    // delete (`Pending::push` drops a remove a later upsert names) — a wrong number that survives
    // restarts.
    #[test]
    fn an_invalidation_without_a_claim_still_stops_a_stale_walk_resurrecting_the_row() {
        let dir = Scratch::new("sizes-invalidate-is-a-claim");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(41, 5_000, 0))]);
        svc.flush();
        assert!(has(&svc, "/a"), "the row is believed");

        // An external change, reported the way the watcher reports it: an op, no claim.
        svc.note_ops(&[IndexOp::Created {
            path: abs("/a/new.txt"),
        }]);
        assert!(!has(&svc, "/a"), "the mirror forgot");
        assert_eq!(
            svc.resolve(&[&key("/a")]),
            vec![None],
            "and the batch read cannot buy the row back out of the file while its delete is              still queued (§10.6: the frame is owed a `--`, not the old number)"
        );

        // The stale walk lands afterwards and tries to re-publish what was just deleted.
        svc.record_walk(&proof, vec![row("/a", rec(41, 5_000, 0))]);
        assert!(
            !has(&svc, "/a"),
            "the proof predates the invalidation, so the row is unprovable"
        );
        // And the durable half: the queued delete must survive the queued upsert that the same
        // (rejected) batch would have cancelled. Nothing was queued, so the file still has the
        // row from the first flush until the delete runs — assert the end state, not the middle.
        svc.flush();
        drop(svc); // joins the worker; the final commit is durable.
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key("/a")]).expect("read")[0],
            None,
            "the row is gone from the file too: the delete was not cancelled"
        );
    }

    // F1, the review's measured failure: a row written through the lossless host key used to be
    // invisible to `SizeKey::of`'s lossy key, and unreachable by invalidation — a wrong number
    // that survived restarts. One directory, one key, one non-UTF-8 name in the chain.
    #[cfg(unix)]
    #[test]
    fn one_directory_written_by_the_key_reads_and_invalidates_through_the_api() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        let dir = Scratch::new("sizes-one-key");
        let odd = AbsPath::from_path(OsString::from_vec(b"/data/\xff/new-dir/x".to_vec()))
            .expect("non-utf8 path");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let key = SizeKey::host(&odd);
        let proof = svc.proof(&SizeKey::host(&abs("/data")));
        svc.record_walk(&proof, vec![(key.clone(), rec(1234, 5_000, 0))]);
        svc.flush();
        // Written through `host`, read through the API — and through a *second* call to `host`,
        // which is the only way a caller can name it.
        assert_eq!(svc.lookup(&key), Some(rec(1234, 5_000, 0)));
        assert_eq!(
            svc.resolve(&[&SizeKey::host(&odd)]),
            vec![Some(rec(1234, 5_000, 0))],
            "the same path re-keyed is the same row"
        );
        // A mutation *inside* it, reported the way the ops seam reports it, reaches the row: the
        // op's subject is a child of the directory the walk wrote, and `note_ops` keys it through
        // the same `SizeKey::host`, so its ancestor chain names the row exactly.
        let child = AbsPath::from_path(OsString::from_vec(
            b"/data/\xff/new-dir/x/file.txt".to_vec(),
        ))
        .expect("non-utf8 child");
        svc.note_ops(&[IndexOp::Created { path: child }]);
        assert_eq!(
            svc.lookup(&key),
            None,
            "the row is gone from the mirror, and the lossy text cannot hide it from the delete"
        );
        svc.flush();
        drop(svc);
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key]).expect("read")[0],
            None,
            "and gone from the file: the durable delete found the key it was told to remove"
        );
    }

    // F7's second half: the mirror delete is synchronous and the file delete is queued, so for a
    // moment the store still hands back rows that the invalidation has already buried.
    #[test]
    fn a_read_cannot_revive_a_row_whose_subtree_delete_is_still_queued() {
        let dir = Scratch::new("sizes-queued-delete");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/a", rec(1, 5_000, 0)),
                row("/a/b", rec(2, 5_000, 0)),
                row("/a/b/c", rec(3, 5_000, 0)),
            ],
        );
        svc.flush();
        assert!(has(&svc, "/a/b/c"), "all three are believed");
        svc.note_ops(&[IndexOp::Pruned { path: abs("/a/b") }]);
        assert!(!has(&svc, "/a"), "the ancestor chain, deleted outright");
        assert!(!has(&svc, "/a/b"), "the subject");
        assert!(
            !has(&svc, "/a/b/c"),
            "and a descendant the range delete will take: the store still has the row, which is \
             exactly the copy a naive read would put back in the mirror"
        );
        svc.flush();
        drop(svc);
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key("/a/b/c")]).expect("read")[0],
            None,
            "the queued delete landed, so the mirror and the file agree on `--`"
        );
    }

    #[test]
    fn a_merge_case_deletes_the_child_of_a_to_that_has_no_row_itself() {
        // `move_item` turns a directory-onto-directory into a merge and reports one op on the
        // *destination* (§9.2): the `to` has no row of its own, but its children's rows are now
        // a lie, so the subtree delete must not be conditioned on the subject existing.
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/dst/child", rec(1, 1, 0))]);
        assert!(!has(&svc, "/dst"), "the subject has no row");
        svc.note_ops(&[IndexOp::Moved {
            from: abs("/src"),
            to: abs("/dst"),
        }]);
        assert!(!has(&svc, "/dst/child"), "the merged-into subtree is gone");
    }

    #[test]
    fn a_moved_away_subtrees_rows_are_gone() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/src/x", rec(1, 1, 0)),
                row("/src/x/deep", rec(2, 1, 0)),
                row("/dst", rec(3, 1, 0)),
            ],
        );
        svc.note_ops(&[IndexOp::Moved {
            from: abs("/src/x"),
            to: abs("/dst/x"),
        }]);
        assert!(!has(&svc, "/src/x"), "the old subject");
        assert!(
            !has(&svc, "/src/x/deep"),
            "a moved-away subtree must not survive to be pruned-on under a re-created name"
        );
        assert!(!has(&svc, "/dst"), "the destination's chain too");
    }

    #[test]
    fn attributes_changed_invalidates_nothing() {
        // §9.2: mode bits are not in Σ st_size, so `chmod -R` over thousands of files must not
        // wipe ancestor chains for nothing.
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![row("/a", rec(1, 1, 0)), row("/a/b", rec(2, 1, 0))],
        );
        svc.note_ops(&[IndexOp::AttributesChanged { path: abs("/a/b") }]);
        assert_eq!(svc.mirror_len(), 2, "a chmod is not a size event");
        assert!(has(&svc, "/a"));
    }

    // --------------------------------------------------------------------------------  delta credit
    //
    // `note_removals_credited` (size-tree §8.5, size-cache §9.3's pair in one unit): a delete
    // under a live Size Tree subtracts ancestors instead of deleting them.

    /// A row with all five fields spelled out — the delta math is about `dirs`, which `rec`
    /// cannot express.
    fn drec(bytes: u64, files: u64, dirs: u32, flags: u16) -> SizeRecord {
        SizeRecord {
            bytes,
            files,
            dirs,
            walked_at: 5_000,
            flags,
        }
    }

    fn subject(text: &str, is_dir: bool, bytes: u64, files: u64) -> RemovedSubject {
        RemovedSubject {
            key: key(text),
            is_dir,
            bytes,
            files,
        }
    }

    #[test]
    fn note_removals_credited_subtracts_ancestors_keeps_known_and_drops_the_subject() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/"), drec(100, 10, 5, F_SUBTREE_KNOWN)),
                (key("/a"), drec(60, 6, 3, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(30, 3, 2, F_SUBTREE_KNOWN)),
                (key("/a/b/c"), drec(10, 1, 0, F_SUBTREE_KNOWN)),
                (key("/sibling"), drec(40, 4, 2, F_SUBTREE_KNOWN)),
            ],
        );
        // A dir subject: its totals come from its own row, the hint is ignored.
        let n = svc.note_removals_credited(&[subject("/a/b/c", true, 0, 0)]);
        assert_eq!(n, 1, "the subject was credited, not fallen back");
        let root = svc.lookup(&key("/")).expect("root keeps its row");
        assert_eq!((root.bytes, root.files, root.dirs), (90, 9, 4));
        let a = svc.lookup(&key("/a")).expect("a keeps its row");
        assert_eq!((a.bytes, a.files, a.dirs), (50, 5, 2));
        assert_eq!(
            root.flags,
            F_SUBTREE_KNOWN | F_FROM_CACHE,
            "known survives (the delta is not a doubt), cache-added (the total is assembled)"
        );
        assert_eq!(a.flags, F_SUBTREE_KNOWN | F_FROM_CACHE);
        assert!(!has(&svc, "/a/b/c"), "only the subject's own row goes");
        assert_eq!(
            svc.lookup(&key("/sibling")).expect("off-chain").bytes,
            40,
            "a row off the chain is untouched, flag and all"
        );
    }

    #[test]
    fn note_removals_credited_drops_the_inner_of_nested_subjects_in_any_order() {
        // The antichain is order-free: with `[inner, outer]` an earlier-only check kept both,
        // the outer's pre-read still contained the inner, and every shared ancestor lost the
        // inner's bytes twice — confidently, with `F_SUBTREE_KNOWN` kept. One subtract, period.
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 5, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(30, 3, 2, F_SUBTREE_KNOWN)),
                (key("/a/b/c"), drec(10, 1, 0, F_SUBTREE_KNOWN)),
            ],
        );
        let n = svc
            .note_removals_credited(&[subject("/a/b/c", true, 0, 0), subject("/a/b", true, 0, 0)]);
        assert_eq!(
            n, 1,
            "only the outer is credited; the inner rides inside its total"
        );
        let a = svc.lookup(&key("/a")).expect("credited once");
        assert_eq!((a.bytes, a.files, a.dirs), (70, 7, 2));
        assert!(!has(&svc, "/a/b"), "the outer subject's row goes");
        assert!(
            !has(&svc, "/a/b/c"),
            "and the inner with it, inside the outer's subtree range"
        );
    }

    #[test]
    fn note_removals_credited_mixed_credit_and_fallback_removes_win_per_key() {
        // Pass 2's §9.2 triple for an unknown-total subject reaches an ancestor pass 1 just
        // rewrote: per key the remove wins (mirror and queue end where the batch ends), and a
        // credited sibling row off the fallback's chain survives untouched.
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 5, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(30, 3, 2, F_SUBTREE_KNOWN)),
                (key("/a/b/c"), drec(10, 1, 0, F_SUBTREE_KNOWN)),
            ],
        );
        let n = svc
            .note_removals_credited(&[subject("/a/b/c", true, 0, 0), subject("/a/x", true, 0, 0)]);
        assert_eq!(n, 1);
        assert!(
            svc.lookup(&key("/a")).is_none(),
            "the fallback's ancestor remove beats the credit's rewrite"
        );
        assert!(svc.lookup(&key("/")).is_none());
        assert_eq!(
            svc.lookup(&key("/a/b"))
                .expect("credited row survives")
                .bytes,
            20,
            "the credit landed before the chain above it was dropped"
        );
    }

    #[test]
    fn note_removals_credited_file_hint_subtracts_bytes_and_one_file() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 3, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(40, 4, 1, F_SUBTREE_KNOWN)),
            ],
        );
        // A file subject: no row exists for it (§5), so the caller's hint is the total.
        let n = svc.note_removals_credited(&[subject("/a/b/f.txt", false, 40, 1)]);
        assert_eq!(n, 1);
        let b = svc.lookup(&key("/a/b")).expect("parent credited");
        assert_eq!(
            (b.bytes, b.files, b.dirs),
            (0, 3, 1),
            "bytes and files subtract, dirs does not (a file is not a directory)"
        );
        let a = svc.lookup(&key("/a")).expect("grandparent credited");
        assert_eq!((a.bytes, a.files, a.dirs), (60, 9, 3));
    }

    #[test]
    fn note_removals_credited_keeps_partial_on_ancestors() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 3, F_PARTIAL)),
                (key("/a/b"), drec(30, 3, 1, F_PARTIAL)),
            ],
        );
        svc.note_removals_credited(&[subject("/a/b/c.bin", false, 10, 1)]);
        let a = svc.lookup(&key("/a")).expect("credited");
        assert_eq!((a.bytes, a.files), (90, 9));
        assert_eq!(
            a.flags,
            F_PARTIAL | F_FROM_CACHE,
            "lower bound − lower bound = lower bound (§8.6), and a credit never ADDS known"
        );
    }

    #[test]
    fn note_removals_credited_clamps_underflow_without_touching_flags() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![(key("/a"), drec(5, 1, 1, F_SUBTREE_KNOWN))]);
        // The file hint claims more bytes than its ancestor's row holds: the cache was already
        // lying, the delta did not create the doubt, so clamp to 0 and keep the flags —
        // forcing `--` here would re-walk a tree no worse than it was a frame ago.
        svc.note_removals_credited(&[subject("/a/b.txt", false, 30, 3)]);
        let a = svc.lookup(&key("/a")).expect("still answers");
        assert_eq!(
            (a.bytes, a.files, a.dirs),
            (0, 0, 1),
            "dirs untouched by a file"
        );
        assert_eq!(a.flags, F_SUBTREE_KNOWN | F_FROM_CACHE);
    }

    #[test]
    fn note_removals_credited_missing_ancestor_reads_none_after_claim() {
        // The F7 interplay: an ancestor the mirror no longer holds is *skipped* by the delta,
        // and its store copy then reads `--` on its own — the subject claim lies inside the
        // ancestor's probe range, so `invalidated_after` (F7 a) poisons the pre-delete total.
        let dir = Scratch::new("sizes-credit-missing-anc");
        let svc = SizeService::persistent(dir.path(), &limits(|l| l.size_cache_mirror_bytes = 150));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![(key("/a"), drec(100, 10, 2, 0))]);
        svc.record_walk(&proof, vec![(key("/a/b"), drec(40, 4, 1, 0))]);
        assert_eq!(svc.mirror_len(), 2, "both fit the window");
        svc.record_walk(&proof, vec![(key("/a/b/c"), drec(10, 1, 0, 0))]);
        assert_eq!(
            svc.mirror_len(),
            2,
            "the coldest ancestor fell out of the window"
        );
        svc.flush();
        let n = svc.note_removals_credited(&[subject("/a/b/c", true, 0, 0)]);
        assert_eq!(n, 1, "the subject was still credited from its own row");
        assert_eq!(
            svc.lookup(&key("/a/b")).map(|r| r.bytes),
            Some(30),
            "the resident ancestor is subtracted"
        );
        assert!(
            svc.lookup(&key("/a")).is_none(),
            "the evicted ancestor's store copy is unreadable behind the claim — `--`, never a
             pre-delete total bought back out of the file"
        );
        svc.flush();
    }

    #[test]
    fn note_removals_credited_dir_without_row_falls_back_to_the_triple() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 2, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(40, 4, 1, F_SUBTREE_KNOWN)),
            ],
        );
        // `/a/x` has no row: nothing to subtract, so the §9.2 triple runs inside the call —
        // the chain goes, which is the re-arm gate's cue for one prune walk (today's behaviour).
        let n = svc.note_removals_credited(&[subject("/a/x", true, 0, 0)]);
        assert_eq!(n, 0, "a fallback is not a credit");
        assert!(!has(&svc, "/a/x"), "the subject");
        assert!(
            !has(&svc, "/a"),
            "and the ancestor chain, exactly like `note_ops`"
        );
        assert!(
            has(&svc, "/a/b"),
            "a row off the chain survives, flag and all"
        );
    }

    #[test]
    fn note_removals_credited_stale_walk_cannot_resurrect_ancestors() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 2, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(40, 4, 1, F_SUBTREE_KNOWN)),
                (key("/a/b/c"), drec(10, 1, 0, F_SUBTREE_KNOWN)),
            ],
        );
        let stale = proof_for(&svc, "/");
        svc.note_removals_credited(&[subject("/a/b/c", true, 0, 0)]);
        // The walk read the tree before the delete and lands after it, re-publishing pre-delete
        // totals for the subject and every ancestor: the credit's ring claim names the subject,
        // which lies inside every ancestor's probe range, so all three rows die in the filter.
        svc.record_walk(
            &stale,
            vec![
                (key("/a"), drec(100, 10, 2, 0)),
                (key("/a/b"), drec(40, 4, 1, 0)),
                (key("/a/b/c"), drec(10, 1, 0, 0)),
            ],
        );
        assert_eq!(
            svc.lookup(&key("/a")).map(|r| r.bytes),
            Some(90),
            "the credited total survives, not the resurrected one"
        );
        assert_eq!(svc.lookup(&key("/a/b")).map(|r| r.bytes), Some(30));
        assert!(!has(&svc, "/a/b/c"), "and the subject stays deleted");
    }

    #[test]
    fn note_removals_credited_credit_and_delete_are_one_atomic_batch() {
        // §9.3's pair in one unit: the ancestor rewrite and the subject delete share one write
        // transaction, so no commit order can leave a resurrectable wrong row behind.
        let dir = Scratch::new("sizes-credit-atomic");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 3, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(40, 4, 1, F_SUBTREE_KNOWN)),
                (key("/a/b/c"), drec(10, 1, 0, F_SUBTREE_KNOWN)),
                (key("/a/b/c/deep"), drec(4, 1, 0, F_SUBTREE_KNOWN)),
            ],
        );
        svc.flush();
        let before = svc.durable_commits();
        svc.note_removals_credited(&[subject("/a/b/c", true, 0, 0)]);
        svc.flush();
        assert_eq!(
            svc.durable_commits(),
            before + 1,
            "one `Immediate` commit carries rewrite and deletes together"
        );
        drop(svc); // joins the worker; nothing is left pending.
        let store = reopen(dir.path());
        let got = store
            .reader()
            .read_many(&[
                &key("/a"),
                &key("/a/b"),
                &key("/a/b/c"),
                &key("/a/b/c/deep"),
            ])
            .expect("read");
        assert_eq!(
            got[0].map(|r| r.bytes),
            Some(90),
            "credited ancestor is durable"
        );
        assert_eq!(got[1].map(|r| r.bytes), Some(30));
        assert_eq!(got[2], None, "the subject row is gone from the file");
        assert_eq!(got[3], None, "and its subtree range with it");
    }

    #[test]
    fn note_removals_credited_then_note_ops_sibling_chain_still_deletes() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                (key("/a"), drec(100, 10, 3, F_SUBTREE_KNOWN)),
                (key("/a/b"), drec(40, 4, 1, F_SUBTREE_KNOWN)),
                (key("/a/sib"), drec(30, 3, 1, F_SUBTREE_KNOWN)),
                (key("/a/sib/kid"), drec(20, 2, 0, F_SUBTREE_KNOWN)),
            ],
        );
        svc.note_removals_credited(&[subject("/a/b/x.bin", false, 10, 1)]);
        assert_eq!(svc.lookup(&key("/a")).map(|r| r.bytes), Some(90));
        // A later ordinary invalidation on a sibling: the funnel still deletes the whole chain,
        // credited rows included — a credit is not a protective seal.
        svc.note_ops(&[IndexOp::Deleted {
            path: abs("/a/sib/kid"),
        }]);
        for text in ["/a", "/a/sib", "/a/sib/kid"] {
            assert!(!has(&svc, text), "{text} is part of the §9.2 chain");
        }
        assert!(
            has(&svc, "/a/b"),
            "a row off the chain survives the sibling's triple"
        );
    }

    #[test]
    fn an_op_on_an_archive_host_purges_its_ar_store() {
        // §9.2's archive rule, exercised through the mirror: a row keyed in `ar:` space under the
        // op'd host file goes with it (the host bytes changed). §1.8: nothing writes `ar:` rows
        // yet, so the test seeds the mirror directly through `record_walk`.
        let svc = SizeService::memory_only(&limits(|_| {}));
        let member = ar_key("/x.zip", None, "docs");
        let proof = svc.proof(&member);
        svc.record_walk(&proof, vec![(member.clone(), rec(7, 1, 0))]);
        assert!(svc.lookup(&member).is_some());
        svc.note_ops(&[IndexOp::Refreshed {
            path: abs("/x.zip"),
        }]);
        assert!(
            svc.lookup(&member).is_none(),
            "the host file changed size, so every member total in its store is suspect"
        );
    }

    // --------------------------------------------------------------------------------  §9.5 denial

    #[test]
    fn record_walk_refuses_keys_under_the_denied_prefix() {
        let dir = Scratch::new("sizes-denied");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let inside = format!("{}/config", dir.path().display());
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/a", rec(1, 1, 0)),
                (key(&inside), rec(2, 1, 0)),
                // A sibling of the denied tree, to prove the denial is a prefix test and not an
                // "anything at all was denied" test.
                row("/b", rec(3, 1, 0)),
            ],
        );
        assert!(
            has(&svc, "/a") && has(&svc, "/b"),
            "the walk's own rows land"
        );
        assert!(
            svc.lookup(&key(&inside)).is_none(),
            "the data dir is written through paths that report no ops (§9.5)"
        );
        assert_eq!(svc.mirror_len(), 2);
        svc.flush();
        drop(svc);
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key(&inside)]).expect("read")[0],
            None,
            "the denial reaches the file, not just the mirror"
        );
    }

    // F12: `add_denied` had no test at all, and the bare-scheme key that `SizeKey::of` used to be
    // able to manufacture would have denied the entire `fs:` space.
    #[test]
    fn add_denied_denies_a_prefix_and_refuses_a_scheme() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        svc.add_denied(&key("/data/app"));
        let proof = svc.proof(&key("/"));
        svc.record_walk(
            &proof,
            vec![
                (key("/data/app/config.json/x"), rec(1, 1, 0)),
                (key("/data/elsewhere"), rec(2, 1, 0)),
            ],
        );
        assert!(
            svc.lookup(&key("/data/app/config.json/x")).is_none(),
            "under the denial"
        );
        assert!(
            svc.lookup(&key("/data/elsewhere")).is_some(),
            "a sibling of the denied tree is not denied"
        );
        // The bare scheme, hand-made: refused, so `fs:` alone can never switch the cache off.
        svc.add_denied(&SizeKey::from_raw(b"fs:".to_vec()));
        svc.record_walk(&proof, vec![row("/z", rec(3, 1, 0))]);
        assert!(has(&svc, "/z"), "the whole `fs:` space is still cacheable");
    }

    /// A refusal is a **cleanup**, not only a filter (rev 2.3/C2): a row written *before* the denial
    /// appeared would otherwise be pruned on forever — §8.2 asks nothing of a prune but "clean row",
    /// and a row under a refused prefix can never be rewritten, so it would age in silence inside a
    /// parent that keeps promising a complete scan (§6). That is the residual §9.5 was written to
    /// prevent, so `add_denied` deletes what it denies: mirror now, durable store on the worker's
    /// window (§9.3: a batch with a remove commits `Immediate`).
    #[test]
    fn add_denied_deletes_the_rows_the_refused_prefix_already_had() {
        let dir = Scratch::new("sizes-denied-sweep");
        {
            let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(
                &proof,
                vec![
                    row("/data/app", rec(7, 1, 0)),
                    row("/data/app/logs", rec(5, 1, 0)),
                    row("/data/elsewhere", rec(3, 1, 0)),
                ],
            );
            assert!(
                svc.lookup(&key("/data/app")).is_some()
                    && svc.lookup(&key("/data/app/logs")).is_some(),
                "the rows exist before the denial does (the re-used data dir, the moved scratch path)"
            );
            svc.flush();
            svc.add_denied(&key("/data/app"));
            assert!(
                svc.lookup(&key("/data/app")).is_none(),
                "§9.5: the denied prefix's own row is gone from the mirror"
            );
            assert!(
                svc.lookup(&key("/data/app/logs")).is_none(),
                "and every row under it, in one prefix range (§4 rule 2)"
            );
            assert!(
                svc.lookup(&key("/data/elsewhere")).is_some(),
                "a sibling of the refused prefix keeps its row: this is a prefix rule, not a switch"
            );
            let after = proof_for(&svc, "/");
            svc.record_walk(&after, vec![row("/data/app", rec(9, 2, 0))]);
            assert!(
                svc.lookup(&key("/data/app")).is_none(),
                "and a later walk still refuses to write it back (§9.5)"
            );
            svc.flush();
        }
        let store = reopen(dir.path());
        let got = store
            .reader()
            .read_many(&[
                &key("/data/app"),
                &key("/data/app/logs"),
                &key("/data/elsewhere"),
            ])
            .expect("read");
        assert_eq!(
            got[0], None,
            "the denied row is gone from the file, not only from this process"
        );
        assert_eq!(got[1], None, "so is its descendant");
        assert_eq!(got[2], Some(rec(3, 1, 0)), "the sibling was never touched");
    }

    // --------------------------------------------------------------------------------  the store path

    #[test]
    fn resolve_falls_through_to_the_store_once_and_then_answers_from_the_mirror() {
        let dir = Scratch::new("sizes-fallback");
        let svc = SizeService::persistent(
            dir.path(),
            &limits(|l| l.size_cache_mirror_bytes = 160), // two rows, not three
        );
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(11, 5_000, 0))]);
        svc.flush();
        assert_eq!(
            svc.resolve(&[&key("/a")]),
            vec![Some(rec(11, 5_000, 0))],
            "the walk's own row is in the mirror"
        );
        assert_eq!(
            svc.store_fallback_reads(),
            0,
            "and no store read was needed"
        );
        // Push `/a` out through the front door: two more rows exceed the cap.
        svc.record_walk(&proof, vec![row("/b", rec(22, 5_000, 0))]);
        svc.record_walk(&proof, vec![row("/c", rec(33, 5_000, 0))]);
        svc.flush();
        let warmed = svc.resolve(&[&key("/a")]);
        assert_eq!(warmed[0].map(|r| r.bytes), Some(11), "the store answered");
        assert_eq!(svc.store_fallback_reads(), 1, "one key fell through");
        let again = svc.resolve(&[&key("/a")]);
        assert_eq!(again[0].map(|r| r.bytes), Some(11));
        assert_eq!(
            svc.store_fallback_reads(),
            1,
            "and now the mirror holds it: the store was read once"
        );
    }

    // F8: the cold walk asks for a page of children at a time, not one transaction each.
    #[test]
    fn lookup_many_answers_a_whole_batch_from_one_store_transaction() {
        let dir = Scratch::new("sizes-lookup-many");
        let rows: Vec<(SizeKey, SizeRecord)> = (0..40)
            .map(|ix| (key(&format!("/kids/d{ix:02}")), rec(ix, 5_000, 0)))
            .collect();
        {
            let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(&proof, rows.clone());
            svc.flush();
        }
        // A fresh service is a fresh process: the mirror is empty and the file has the rows.
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        assert!(svc.is_mirror_empty(), "cold start");
        let refs: Vec<&SizeKey> = rows.iter().map(|(k, _)| k).collect();
        let got = svc.lookup_many(&refs);
        assert_eq!(got.len(), 40);
        assert!(
            got.iter()
                .enumerate()
                .all(|(ix, a)| *a == Some(rec(ix as u64, 5_000, 0))),
            "aligned to the input, in order"
        );
        assert_eq!(svc.store_fallback_reads(), 40, "40 keys fell through");
        assert_eq!(
            svc.store_read_txns(),
            1,
            "and one transaction read them: the 40 `lookup` calls §8.2 would otherwise pay for a \
             cold 100 000-directory walk are the thing this exists to avoid (review B4)"
        );
        assert_eq!(svc.mirror_len(), 40, "and the mirror now holds all of them");
        let again = svc.lookup_many(&refs);
        assert_eq!(again, got);
        assert_eq!(
            svc.store_read_txns(),
            1,
            "the second page read costs nothing"
        );
    }

    #[test]
    fn ten_thousand_ops_sharing_three_ancestors_cost_three_removed_rows() {
        let dir = Scratch::new("sizes-bulk");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/", rec(0, 5_000, 0)),
                row("/a", rec(1, 5_000, 0)),
                row("/a/b", rec(2, 5_000, 0)),
            ],
        );
        svc.flush();
        // A 10 000-file paste reports one op per entry, all into `/a/b` (§9.3).
        let ops: Vec<IndexOp> = (0..10_000)
            .map(|ix| IndexOp::Created {
                path: abs(&format!("/a/b/file-{ix:05}.txt")),
            })
            .collect();
        let started = Instant::now();
        svc.note_ops(&ops);
        let elapsed = started.elapsed();
        svc.flush();
        // The count that matters is the rows the store actually deleted, not the rows that remain
        // (review E5: `stats().rows == 0` is also what "nothing was attempted" looks like).
        assert_eq!(
            svc.durable_removed_keys(),
            3,
            "10 003 queued deletes hit exactly the three cached rows"
        );
        assert_eq!(svc.mirror_len(), 0, "the mirror lost the chain");
        assert!(
            elapsed < Duration::from_secs(2),
            "§9.3's cost claim: 10 000 ops sharing ancestors is ~depth deletes, and it runs on \
             the session thread — the quadratic `F_SUBTREE_KNOWN` scan this replaces took 6-8 s \
             (review A4), which is why no cross-mirror scan may come back"
        );
        drop(svc); // joins the worker; the final commit is durable.
        let store = reopen(dir.path());
        assert_eq!(
            store.stats().expect("stats").rows,
            0,
            "exactly the three cached ancestor rows were removed — no more, no less"
        );
    }

    // F3: the eviction index, on the bookkeeping (the timing test is the next one).
    #[test]
    fn a_hundred_thousand_rows_into_a_small_mirror_leave_the_cap_honest() {
        let svc = SizeService::memory_only(&limits(|l| l.size_cache_mirror_bytes = 8_192));
        let proof = proof_for(&svc, "/");
        let started = Instant::now();
        for batch in 0..100 {
            let rows: Vec<(SizeKey, SizeRecord)> = (0..1_000)
                .map(|ix| {
                    let n = batch * 1_000 + ix;
                    (key(&format!("/big/d{n:06}")), rec(n, 5_000, 0))
                })
                .collect();
            svc.record_walk(&proof, rows);
        }
        let elapsed = started.elapsed();
        // 100 000 rows in, cap 8 KiB: what is left is the *warmest* window, and the byte
        // bookkeeping must agree with the rows that are actually in the map.
        assert!(
            svc.mirror_len() > 0 && svc.mirror_len() < 300,
            "the mirror kept a window of {} rows",
            svc.mirror_len()
        );
        let held: usize = lock(&svc.mem).bytes;
        assert!(
            held <= 8_192 + 128,
            "the charged bytes ({held}) stay at the cap ({} rows) once the last batch evicted \
             back to it",
            svc.mirror_len()
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "100 batches of 1 000 rows: {elapsed:?}"
        );
    }

    // F3, the shape that used to be quadratic: one batch into a mirror that cannot hold it, so
    // every row is both an insert and an eviction. The old `min_by_key` scan cost 30-43 s per
    // 1 024-row batch (review A3, measured against the default 8 MiB cap); with the LRU index the
    // same work is a few milliseconds. The bound is 1 s rather than the ~20 ms the work costs, and
    // that is deliberate: the 20 000-directory tree in `tests/perf_size_walk.rs` runs in the same
    // process pool and starves this one of a core, and a 100 ms bound turned a scheduling accident
    // into a red suite. Still 30× under the pathology this exists to catch.
    #[test]
    fn one_giant_batch_into_a_tiny_mirror_is_not_quadratic() {
        let svc = SizeService::memory_only(&limits(|l| l.size_cache_mirror_bytes = 256));
        let proof = proof_for(&svc, "/");
        let rows: Vec<(SizeKey, SizeRecord)> = (0..40_000)
            .map(|ix| (key(&format!("/walk/d{ix:05}")), rec(ix, 5_000, 0)))
            .collect();
        let started = Instant::now();
        svc.record_walk(&proof, rows);
        let elapsed = started.elapsed();
        assert!(
            svc.mirror_len() >= 2 && svc.mirror_len() < 20,
            "the mirror holds only what the cap allows: {} rows",
            svc.mirror_len()
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "40 000 inserts+evictions took {elapsed:?}; the scan this replaces took 30 s"
        );
    }

    #[test]
    fn a_corrupt_file_opens_as_corrupt_and_the_service_keeps_working_memory_only() {
        let dir = Scratch::new("sizes-corrupt");
        std::fs::write(
            dir.path().join(SIZES_FILE_NAME),
            b"not a redb database, just noise, definitely not one",
        )
        .expect("write");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let note = svc.failure_note().expect("the corrupt open is noted");
        assert!(
            note.to_lowercase().contains("corrupt"),
            "the note says why: {note}"
        );
        assert!(
            note.contains(&dir.path().join(SIZES_FILE_NAME).display().to_string()),
            "F10: the note names the file that failed, not a bare `sizes.redb`: {note}"
        );
        // And the cache works, from memory: a walk lands, a read answers.
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(5, 1, 0))]);
        assert_eq!(svc.resolve(&[&key("/a")])[0].map(|r| r.bytes), Some(5));
        svc.flush(); // must not block forever on a dead worker path
        assert_eq!(
            svc.durable_commits(),
            0,
            "a corrupt file is never retried: it is not a lock (§14)"
        );
    }

    #[test]
    fn a_second_handle_yields_busy_and_the_service_degrades() {
        let dir = Scratch::new("sizes-busy-svc");
        let holder = SizeStore::open(&dir.path().join(SIZES_FILE_NAME), &SizeOpenOpts::default())
            .expect("first handle");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let note = svc.failure_note().expect("busy is noted");
        assert!(note.contains("busy"), "the note says why: {note}");
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(1, 1, 0))]);
        assert!(has(&svc, "/a"), "memory-only, working");
        drop(svc);
        assert!(holder.stats().expect("holder still fine").rows == 0);
    }

    // F9: a *retryable* failure is retried by the next flush (§14's "retrying the open later is a
    // plain second open"), and the deletes queued while the store was unusable are what the retry
    // applies — losing them is §9.3's "re-materialises a wrong number at the next open".
    #[test]
    fn a_busy_store_is_retried_on_flush_and_keeps_the_deletes_it_queued() {
        let dir = Scratch::new("sizes-retry");
        {
            // A first session writes a row, durably.
            let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(&proof, vec![row("/a", rec(9, 5_000, 0))]);
            svc.flush();
            assert_eq!(svc.durable_removed_keys(), 0);
        }
        // Another handle holds the file: the next service cannot open, and its open failure is
        // retryable (a lock, not damage).
        let holder = SizeStore::open(&dir.path().join(SIZES_FILE_NAME), &SizeOpenOpts::default())
            .expect("second session's handle");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        assert!(
            svc.failure_note().expect("busy is noted").contains("busy"),
            "the open failure is noted"
        );
        // The invalidation runs with no file behind it.
        svc.note_ops(&[IndexOp::Pruned { path: abs("/a") }]);
        svc.flush();
        assert_eq!(
            svc.durable_removed_keys(),
            0,
            "nothing was written while the file was held"
        );
        // The other handle goes away; the next flush re-opens and applies what was queued.
        drop(holder);
        // `flush()` blocks on the worker's ack, so the retried open and its commit are finished
        // when it returns: the two deletes queued before there was a file to delete from.
        svc.flush();
        assert_eq!(
            svc.durable_removed_keys(),
            1,
            "the only row the chain delete could hit (`/a`; `/` was never walked) reached the              file on the retry"
        );
        drop(svc);
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key("/a")]).expect("read")[0],
            None,
            "the queued delete survived the unavailable window"
        );
    }

    // --------------------------------------------------------------------------------  durability

    // What a clean shutdown can prove: the rows reach the file and the next process reads them.
    // It is *not* a durability test — redb promotes a pending non-durable commit when the
    // `Database` drops (`redb5/src/db.rs:2195-2204`), so these rows would be visible even if the
    // policy were inverted. The policy is pinned by
    // `the_worker_commits_an_upsert_only_batch_lazy_and_a_remove_batch_durable` instead.
    #[test]
    fn a_clean_shutdown_leaves_the_rows_on_disk_for_the_next_process() {
        let dir = Scratch::new("sizes-shutdown");
        {
            let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(
                &proof,
                vec![row("/a", rec(41, 5_000, 0)), row("/a/b", rec(42, 5_000, 0))],
            );
            drop(svc); // the last reference: closes the queue, joins after the durable commit.
        }
        let store = reopen(dir.path());
        let got = store
            .reader()
            .read_many(&[&key("/a"), &key("/a/b")])
            .expect("read");
        assert_eq!(got[0], Some(rec(41, 5_000, 0)));
        assert_eq!(got[1], Some(rec(42, 5_000, 0)));
    }

    #[test]
    fn an_explicit_flush_lands_the_rows_before_the_service_ends() {
        // `flush()` promises "durable now" (§9.3: the exit path, a `Recalculate`), which the
        // reopen below cannot show on its own (a clean drop would have shown the rows anyway).
        // What this *can* show is that the flush committed `Immediate`: with the policy inverted
        // the counter assertion fails.
        let dir = Scratch::new("sizes-flush-survive");
        {
            let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(&proof, vec![row("/a", rec(77, 5_000, 0))]);
            svc.flush();
            assert_eq!(svc.durable_commits(), 1, "the flush committed `Immediate`");
            assert_eq!(
                svc.lazy_commits(),
                0,
                "and nothing slipped out lazily first"
            );
        } // dropped without any further writes: the flush alone must be enough.
        let store = reopen(dir.path());
        assert_eq!(
            store.reader().read_many(&[&key("/a")]).expect("read")[0].map(|r| r.bytes),
            Some(77)
        );
    }

    // §9.3's policy itself, observed where it is actually decided: the store's counters, mirrored
    // to the service after every commit. This is the test a swapped policy fails.
    #[test]
    fn the_worker_commits_an_upsert_only_batch_lazy_and_a_remove_batch_durable() {
        let dir = Scratch::new("sizes-policy");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(1, 5_000, 0))]);
        // The coalescing window expires: an upsert-only batch, so no fsync (§9.3).
        wait_until("the coalesced upsert batch committed", || {
            svc.lazy_commits() >= 1
        });
        assert_eq!(svc.durable_commits(), 0, "nothing durable has happened yet");
        // An invalidation queues removes: the next commit is the durable one.
        svc.note_ops(&[IndexOp::Created { path: abs("/a/x") }]);
        wait_until("the remove batch committed durably", || {
            svc.durable_commits() >= 1
        });
        assert_eq!(svc.lazy_commits(), 1, "and still exactly one lazy commit");
        assert_eq!(
            svc.durable_removed_keys(),
            1,
            "`/a` is the one row the chain delete hit (`/` has none)"
        );
    }

    #[test]
    fn an_idle_flush_promotes_a_lazy_batch_once_and_then_costs_nothing() {
        // The shell's save path calls `flush()` on its autosave tick (`apps/zenman/src/app.rs`),
        // so an idle queue must not pay an fsync per tick; a lazy batch that has never been
        // followed by a durable commit does, exactly once (review of step 3, item 5).
        let dir = Scratch::new("sizes-idle-flush");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        svc.flush();
        assert_eq!(
            svc.durable_commits(),
            0,
            "nothing queued and nothing owed: no transaction"
        );

        let proof = proof_for(&svc, "/");
        svc.record_walk(&proof, vec![row("/a", rec(9, 5_000, 0))]);
        wait_until("the coalesced upsert batch committed lazily", || {
            svc.lazy_commits() >= 1
        });
        assert_eq!(svc.durable_commits(), 0, "an upsert-only batch is lazy");

        svc.flush();
        assert_eq!(
            svc.durable_commits(),
            1,
            "the flush promoted the lazy batch"
        );

        let lazy = svc.lazy_commits();
        svc.flush();
        svc.flush();
        assert_eq!(
            svc.durable_commits(),
            1,
            "and the next ticks have nothing to promote"
        );
        assert_eq!(svc.lazy_commits(), lazy, "and invent no new lazy batch");
        drop(svc);
    }

    // --------------------------------------------------------------------------------  the tree view

    #[test]
    fn subtree_answers_pre_order_and_subtree_known_reads_the_flag() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        let proof = proof_for(&svc, "/");
        svc.record_walk(
            &proof,
            vec![
                row("/a", rec(1, 1, F_SUBTREE_KNOWN)),
                row("/a/b", rec(2, 1, F_SUBTREE_KNOWN)),
                row("/a/b/c", rec(3, 1, 0)),
                row("/a.txt", rec(4, 1, 0)),
            ],
        );
        let root = key("/a");
        let rows = svc.subtree(&root, 10);
        let names: Vec<String> = rows
            .iter()
            .map(|(k, _)| k.decode().expect("decodes").to_string())
            .collect();
        assert_eq!(names, ["/a", "/a/b", "/a/b/c"], "pre-order, no /a.txt");
        assert_eq!(svc.subtree(&root, 2).len(), 2, "capped");
        assert!(svc.subtree_known(&root));
        assert!(
            !svc.subtree_known(&key("/a/b/c")),
            "a row without the flag makes no promise about its children"
        );
    }

    #[test]
    fn a_memory_only_service_is_ready_and_never_writes() {
        let svc = SizeService::memory_only(&limits(|_| {}));
        assert!(svc.is_ready());
        assert!(svc.failure_note().is_none());
        svc.flush();
        assert!(svc.is_mirror_empty());
    }

    // --------------------------------------------------------------------------- the gone note

    // The OS says a directory is gone: `note_missing` drops its row, its subtree range and the
    // whole ancestor chain (§9.2's triple, the parent's total counted the dead bytes), and the
    // guard in front of it is what makes a *repeat* refusal cost reads only.
    #[test]
    fn note_missing_drops_the_row_the_subtree_and_the_ancestor_chain() {
        let dir = Scratch::new("sizes-note-missing");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/r");
        svc.record_walk(
            &proof,
            vec![
                row("/r", rec(300, 5_000, F_SUBTREE_KNOWN)),
                row("/r/gone", rec(200, 5_000, F_SUBTREE_KNOWN)),
                row("/r/gone/child", rec(100, 5_000, F_SUBTREE_KNOWN)),
            ],
        );
        svc.flush();
        svc.note_missing(&abs("/r/gone"));
        svc.flush();
        assert!(!has(&svc, "/r/gone"), "the subject is gone from the mirror");
        assert!(!has(&svc, "/r/gone/child"), "…its subtree…");
        assert!(
            !has(&svc, "/r"),
            "…and the ancestor whose total counted them"
        );
        drop(svc);
        let store = reopen(dir.path());
        assert!(
            store
                .reader()
                .read_subtree(&key("/r/gone"), 8)
                .expect("read")
                .is_empty(),
            "the file lost the whole subtree, not just the mirror"
        );
        assert_eq!(
            store.reader().read_many(&[&key("/r")]).expect("read")[0],
            None,
            "…and the ancestor row rode the same batch"
        );
    }

    #[test]
    fn a_repeated_missing_note_costs_reads_only() {
        let dir = Scratch::new("sizes-note-missing-twice");
        let svc = SizeService::persistent(dir.path(), &limits(|_| {}));
        wait_ready(&svc);
        let proof = proof_for(&svc, "/r");
        svc.record_walk(&proof, vec![row("/r/gone", rec(100, 5_000, 0))]);
        svc.flush();
        svc.note_missing(&abs("/r/gone"));
        svc.flush();
        let after = svc.durable_commits();
        assert!(
            after >= 1,
            "the first note wrote (the queued delete was owed)"
        );
        // The cache no longer knows the path: the repeat must not claim, queue, or commit.
        let seq = svc.proof(&key("/r/gone")).seq;
        svc.note_missing(&abs("/r/gone"));
        svc.flush();
        assert_eq!(svc.durable_commits(), after, "the repeat cost no commit");
        assert_eq!(
            svc.proof(&key("/r/gone")).seq,
            seq,
            "…and no claim against the mutation ring either"
        );
        drop(svc);
    }

    // ------------------------------------------------------------------- the startup vacuum (§13)

    // Opening the store runs the age prune before the compaction that may shrink the file it
    // just emptied: rows nobody re-walked inside `size_cache_max_age` leave the *file* at the
    // next open, and fresh rows are the control that says the scan aimed, not fired wide.
    #[test]
    fn opening_the_store_prunes_rows_past_the_age_limit() {
        let dir = Scratch::new("sizes-startup-prune");
        {
            // A first session with the age off: both rows land in the file, the 1970 clock
            // included — the pre-change state a real cache has been collecting.
            let svc = SizeService::persistent(dir.path(), &limits(|l| l.size_cache_max_age = None));
            wait_ready(&svc);
            let proof = proof_for(&svc, "/");
            svc.record_walk(
                &proof,
                vec![
                    row("/old", rec(11, 5_000, 0)),
                    row("/fresh", rec(22, now_epoch_secs(), 0)),
                ],
            );
            svc.flush();
        }
        // Reopen with a 60 s age: `/old` (1970) is doomed by the open itself, `/fresh` stays.
        let svc = SizeService::persistent(
            dir.path(),
            &limits(|l| l.size_cache_max_age = Some(Duration::from_secs(60))),
        );
        wait_ready(&svc);
        assert_eq!(
            svc.failure_note(),
            None,
            "the vacuum is not an open failure whatever it removes"
        );
        drop(svc); // joins the worker; the prune's commit was `Immediate` where it ran
        let store = reopen(dir.path());
        let got = store
            .reader()
            .read_many(&[&key("/old"), &key("/fresh")])
            .expect("read");
        assert_eq!(got[0], None, "the startup prune deleted the doomed row");
        assert_eq!(got[1].map(|r| r.bytes), Some(22), "and left the fresh row");
        assert_eq!(
            store.stats().expect("stats").rows,
            1,
            "the file itself lost the row (its count, not just its answers)"
        );
    }
}

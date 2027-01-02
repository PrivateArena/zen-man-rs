# Folder-size cache — design (rev 2.4)

Status: **shipped** (`4e74ffd..HEAD`, §20). Rev 2 answered the design review's twelve blockers (§19); every implementation phase was then reviewed against the code it had just written and its findings applied, so §19 (design-time) and §20 (build-time) together are the list of places where the shipped shape differs from the sketch. §17 lists what is deliberately not built.

## 1. Feature

1. Hold the right mouse button on a directory row for 1.5 s → the walk runs in the background, a progress ring tracks the cursor, and when it lands the row reads `12.4 MiB (318 files)`.
2. The number is remembered across restarts. A folder that has ever been walked shows its size with no disk read: the listing answers from the cache and never asks the disk for a directory's content size.
3. A quick right-click still opens the menu, and that menu gains one item — `Folder size` — the same verb as the hold, for the keyboard and for people who never find the gesture.
4. Properties for a directory uses the same cache: it shows the cached number instantly, or starts the walk and fills the row when it lands. `Recalculate` re-walks.
5. A recursive ("flat") listing shows the same cell for its directory rows, from the same cache. `MixedNoFolders` suppresses directory rows (`dirs.rs:877-880`), so it shows none, and `Grouped` is a shell-side render over the same `Mixed` rows (`app.rs:517`), so it needs nothing extra.
6. Nothing is preloaded. Opening a folder costs at most one batched cache read for that page's directory rows; it never walks a subtree and never writes a cache row — which is the legacy contract (`docs/contracts.md`, §*`/api/dir/size`*).
7. **Files need nothing.** A file row's size is `lstat().st_size` (`entry_row.rs:169` already prints it), which is free and exact. Only directories need a walk, so only directories are cached, and the gesture never arms on a file row (the `data-dir === "true"` gate in legacy, `app.js:93-164`).
8. Archive rows keep showing `--`. Archive listings are built in the shell (`app.rs:530`), not by `DirService`, and are out of scope (§17.2), so the `ar:` key space and the `ar:` invalidation rule of §9.1 are *built and tested in the store* but not populated by this step.

## 2. What "wrong" means (the correctness rule)

Legacy: a cached number may be wrong forever, because nothing ever invalidates a row (`api/db.go` has no `DELETE`; `api/ops.go` never names `folder_sizes`). Ours:

> **A cache row exists ⟹ this process performed no mutation of the bytes inside that directory since the walk that wrote the row, and no watcher event reported one.**

> Presence means "believed" **in every layer that paints a number** — the store, the mirror, and a pane's resolved page. `--` is always preferred to a stale number, so invalidation is allowed to be blunt (§9.3).

The third layer is the one a review had to catch: `Tab.sizes` (§10.2) is a *copy* of the truth, so a refresh pass has to re-ask the rows it already holds and delete the ones the engine no longer answers — `app.rs::resolve_tab_sizes`, `state.rs::loaded_dir_rows`, pinned by `tests/folder_size.rs::a_mutation_inside_a_directory_row_takes_its_number_back` and `…::a_re_measured_row_lands_its_new_number_instead_of_keeping_its_old_one`. A cache you must not trust is a cache that only ever adds.

What that does *not* cover, stated plainly (this is rev 1's §2/§9.4 correction):

1. A foreign process writing **inside** a directory (a new file, a deleted file, a rename) is seen only if that directory is watched, and three things limit that: the `watch` feature is **off by default** (`zenman-core/Cargo.toml:16`), `watch_start` watches `cfg.indexer.roots` rather than the browsed directories (`session.rs:2357-2367`), and the watcher deliberately drops `IN_MODIFY`/`IN_CLOSE_WRITE` (`index/watcher.rs:49-59`).
2. An in-place rewrite of a file (`>: >`, an editor's save-in-place, a growing log) is invisible even with the watcher on, because `IN_MODIFY` is filtered out on purpose.
3. The app's own data-directory writes (icon installs, the `.corrupt` config copy, config saves) are not reported as ops; §9.5 therefore refuses to cache rows under the session's data directory.

Defences against the hole, in order: `walked_at` is stored; `limits.size_cache_max_age` (default `None`, legacy behaviour) can turn an old row back into "unknown"; and `Folder size ▸ Recalculate` (Properties) plus the hold itself are the user's manual repair. A `DirChanged::Modified` from `IN_MODIFY`/`IN_CLOSE_WRITE` is a cheap, separate improvement recorded as future work (§17.5), not counted as protection here.

## 3. Decision D1 — storage: `redb`, in its own file

| | `redb` 5.0.1 | `rusqlite` (already used for the index) |
|---|---|---|
| point lookup | B-tree descent + fixed-width decode, no parse | prepared `SELECT`: descent + VM + row decode |
| 1 000-key batch, sibling keys | warm: sub-ms | ~2-3× the redb cost |
| prefix (subtree) scan | `Table::range`, keys in pre-order | `WHERE path >= ? AND path < ?`; no DFS order unless re-encoded |
| reader + writer | MVCC: readers never block the writer, the writer never blocks readers | one `Connection` behind a `Mutex`; a walk would starve the UI, so a second connection per job |
| parity contract | none (separate file) | the index file is pinned to `journal_mode = delete` (`contract.rs::d10_…`) and `docs/contracts.md` §*SQLite storage* |
| lifecycle | corrupt/locked ⇒ keep running with no numbers, file untouched | the index file holds FTS content, so a size table inside it cannot be dropped on a hiccup |
| analytics | full scan + bounded heap (§13) | SQL |

Both engines are fast enough **if the hot path is batched**; the deciding factors are the separate lifecycle for regenerable data, MVCC without a second connection, byte-ordered keys we control (§4), and per-key point cost. The cost numbers are Claude's (`/tmp/zen-mcp/chat/chat-1796550326305.md`), ±2×, not measurements from this repo; no decision below depends on the ratio.

Dependency facts, checked: `redb = "5"` is MIT OR Apache-2.0 (`deny.toml` allowlist has both), `rust-version = "1.90"` < workspace `1.95`, `edition = "2024"`. It is **not** dependency-free: it declares `libc` for linux/apple targets (`redb-5.0.1/Cargo.toml:159`) — already in `Cargo.lock` — plus optional `log`/`uuid` we do not enable. Its `unsafe` is crate-local and does not touch our `forbid(unsafe_code)`. `xtask deps` bans only UI crates in `zenman-core` (`main.rs:824-841`), so redb is allowed; §16 step 1 adds `redb` to `cross_target::PLATFORM_DEPS` (`cross_target.rs:26`) so the Windows rung actually covers it.

`folder_sizes` stays in the SQLite DDL, because `schema::verify` compares our table set against the Go golden database (`index/schema.rs:257-258`), and it stays unwritten; `contract_history.rs:465` keeps reading the golden's 31 rows.

## 4. Decision D2 — the key: NUL-separated components, root included, escapes applied

`DirToken` text (`fs:/a/b`, `ar:/x.zip||inner|member`) is the canonical identity, but a raw path string cannot be range-scanned for "all descendants of P": `/a/b` < `/a/b.txt` < `/a/b/c`, so a range is contiguous but interleaved with siblings, and the scan order is not the tree's order.

`SizeKey` encodes identity as `scheme` + `\0`-prefixed **components**:

```
/a/b                      -> b"fs:"  \0 "/"  \0 "a" \0 "b"
\\nas\sh\a                -> b"fs:"  \0 "\\\\nas\\sh" \0 "\\" \0 "a"
C:/a/b, D:/a              -> b"fs:"  \0 "C:" \0 "/" \0 "a" \0 "b"   |   b"fs:" \0 "D:" \0 "/" \0 "a"
zip:/x.zip member docs/x  -> b"ar:"  \0 "/x.zip" \0 "" \0 "docs" \0 "x"
same, inside nested inner.zip -> b"ar:" \0 "/x.zip" \0 "inner.zip" \0 "docs" \0 "x"
```

Rules, each of which is a unit test in step 1:

1. **Order is pre-order DFS.** `compare` is redb's `&[u8]` order (`Key::compare` for `&[u8]` is byte-lexicographic, and `str`/`[u8]` order is documented as bytes, `types.rs:824`), so `/a`, `/a/b`, `/a b`, `/a-b`, `/a.txt` sort in that order (measured, `store::sizes::a_child_sorts_directly_after_its_parent_before_name_prefixed_siblings`) because `\0` (0x00) is below every byte a filename may hold — and space (0x20) < `-` (0x2D) < `.` (0x2E), which is why the name-prefixed siblings come in that order and not the order rev 2 printed. One range scan over a subtree therefore returns rows in tree order, which is what the Size Tree renderer wants.
2. **The subtree of `K` is `[K+\0, K+\1)`** and "self or subtree" is `[K, K+\1)`. No non-descendant can fall inside it *provided a component never contains `\0`* — hence rule 4.
3. **The strict ancestors of a key are its `\0` cut-points**: `fs:\0/\0a\0b\0c` yields `fs:\0/`, `fs:\0/\0a`, `fs:\0/\0a\0b`. Invalidation needs no path parsing, no `parent()`, and no `is_ancestor_of`. `fs:` (scheme alone) is never written: the first component is the host root (`/`, `C:`, a UNC share), so no mutation invalidates "the whole world" row.
4. **Every component is escaped** with `%XX` (`token_escape`'s precedent, `path.rs:1246-1255`), applied to `%`, `\0`, and — for components that came from a split of a `relative` string — `/`. This matters because `clean_internal_path` (`archive/vfs.rs:49-54`) filters only `""` and `"."`, so a member named `a\0b` really can reach the encoder, and `ar:` is the store where a `\0` would otherwise make `a/b` and `a\0b` the same key.
5. **The host key comes from `AbsPath`, not from `FsPath` and not from `AbsPath::components_clean()`.** `components_clean()` drops `Component::Prefix` and `Component::RootDir` (`path.rs:610-615`), which would fold `C:/a`, `D:/a` and `\\nas\sh\a` into the same key — a wrong number that survives restarts, not a lost hit. **`SizeKey::host(&AbsPath)`** walks `as_path().components()` and keeps `Prefix`/`RootDir` as their own leading components; **`SizeKey::archive(&FsPath)`** takes the store host as one component, the `nested` field, then `FsPath::segment_iter()` split on `/`. (rev 2.1, F1: there was one `SizeKey::of(&FsPath)` for both, and its `fs:` arm went through `host_abs()` → `to_relative()`, which is `to_string_lossy` *and* `components_clean()` — so `of` and the byte-exact encoder produced **different keys for one directory**, and its error fallback manufactured the bare `fs:` key rule 3 forbids. `of` is deleted: a host directory has exactly one entry point, and an `ar:` entry point that returns `None` (and asserts in a debug build) for a `VfsKind::Fs` path.) A key built from a `relative` string is therefore split on `/`, not on the OS separator, which is also what makes a Unix-host `C:\a\b` (stored verbatim, `path.rs:1616-1660`) behave as one opaque component with no parent cut-point: the encode is *lossless for what the store holds*, so an archive-style Windows path cannot silently collide — and `fs:` vs `ar:` keep host and store keys apart regardless.
6. **Non-UTF-8 names.** On unix, components are encoded from `OsStr::as_bytes()`, so `/tmp/\xff` and `/tmp/\xfe` cannot collide the way `to_string_lossy()` (`path.rs:653-659`, `DirToken::of`) allows them to. **The guarantee lives at the `SizeKey::host` entry point, not on a `FsPath`** (rev 2.1, F1): `FsPath::relative` is a `String`, so a host path that has already been through it is lossy and cannot be recovered — which is why `SizeKey::archive` refuses an `Fs`-store path instead of keying it. On Windows the wide encoding is UTF-16 → UTF-8 lossless, and the drive-letter case (§17.3) stays a follow-up: a differently-cased spelling is a different key, which loses a hit and never returns a wrong number.
7. `SizeKey::decode(&[u8]) -> Option<FsPath>` exists, because the tree view needs a name to display. It is a display helper, **not** an inverse in two cases, both stated in its doc comment (rev 2.1): a host key with a non-UTF-8 component decodes to `FsPath` text carrying U+FFFD (so re-encoding it gives a different key), and a Windows-spelled host key on a unix host returns `None` (the joined text is not an absolute unix path). "The key is the identity" is safe because the *row* is keyed by the real bytes; only the display name can be unavailable.

## 5. Decision D3 — one table, one 32-byte record

```rust
// crates/zenman-core/src/store/sizes.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeRecord {
    pub bytes: u64,      // Σ lstat().st_size over non-directory entries (Go's rule, §15)
    pub files: u64,      // how many of those entries
    pub dirs: u32,       // descendant directories counted by the same walk (0 = leaf)
    pub walked_at: i64,  // Unix seconds: max-age policy, and "when" for a human
    pub flags: u16,
}
// redb::Value: fixed_width() == Some(32) — the 30 significant bytes plus a 2-byte reserved field,
// written zero, so the record can grow without a table bump.
const F_SUBTREE_KNOWN: u16 = 1;  // every directory child of this dir has a row
const F_PARTIAL: u16 = 2;        // a child could not be read: `bytes` is a lower bound (§8.6)
const F_FROM_CACHE: u16 = 4;     // assembled from cached children (pruned walk), not re-read
pub const SIZES: TableDefinition<&[u8], SizeRecord> = TableDefinition::new("sizes_v1");
```

`Value` needs `Debug` (supertrait, `types.rs:155`), `type SelfType<'a>`, `type AsBytes<'a>: AsRef<[u8]>`, `fixed_width`, `from_bytes`, `as_bytes`, and `type_name() -> TypeName` where `TypeName::new` allocates (fine at open time, not `const`).

One table, not several: extra tables are extra descents and there is one query shape that matters. Version by table name; a `TableError::TableTypeMismatch` / `TypeDefinitionChanged` at open ⇒ the service runs **memory-only with the file left alone** and logs a `StartupNote` (§14), never deletes on its own. A schema bump therefore costs walks, not data, and an old `sizes_v1` table is dropped by the manual reset verb.

`DirSizeStat` (`services/dirs.rs:424`) stays the public and golden-facing shape (`path`/`bytes`/`files_count`); `dirs` and `flags` never reach it, so `dir-size-*.json` is untouched.

## 6. Decision D4 — `F_SUBTREE_KNOWN` answers "is this subtree already measured?"

A Size Tree over `X` wants `X` and every directory inside it, from the cache alone. That is possible iff every child directory of `X` has a row, recursively — which the walk records rather than a scan guessing:

* a walk that read or pruned **every** child directory of a frame sets `F_SUBTREE_KNOWN` on it;
* `subtree_known(X)` reads that one flag: `true` ⇒ one prefix scan of `X` is a complete picture; `false` ⇒ the tree view walks the children that have no row, and §8.2 makes that cheap;
* invalidation deletes every strict ancestor of a subject outright (§9.2 rule 3), so there is no surviving ancestor whose flag could still be a promise — rev 2.1 deleted the "clear the flag on those that survive" clause and the loop that implemented it, because the set of survivors that clause protected is empty by construction (review A4: the loop was vacuous *and* quadratic). A row that is *not* an ancestor of any subject has, by that same fact, no child that the op touched, so its flag stays true.

A missing row under a `F_SUBTREE_KNOWN` parent means "created since the walk", never "measured as zero".

## 7. Decision D5 — two files, one owner, one writer thread, one lock

```
crates/zenman-core/src/store/sizes.rs     // the redb seam. The ONLY file in the workspace that names `redb`:
                                          // open (off-thread, repair-or-give-up), the table, the record codec,
                                          // read_many / read_subtree / write_batch / delete_prefix / largest / prune,
                                          // durability choice per batch, stats. No policy, no paths, no knowledge of AbsPath.
crates/zenman-core/src/services/sizes.rs  // SizeService: the mirror, the batch resolver, the invalidation math,
                                          // the mutation ring (§8.4), the durable queue and its worker thread,
                                          // max-age policy. Everything above it is a key and a record.
```

`SizeService` is owned by `Session::inner` beside `dirs`, `search`, `archives`, and **replaces** `DirInner::sizes`: `DirSizeStatKey` (`dirs.rs:553`), `DirService::cached_sizes` and `put_size` are deleted, `DirService::new` takes `Arc<SizeService>`, and `Session::cached_dir_sizes` keeps its name and signature and delegates, so `properties.rs` and the existing tests keep compiling.

```rust
pub struct SizeService { mem: Mutex<Memory>, work: Sender<SizeMsg>, ready: Arc<AtomicBool>, … }
struct Memory {
    mirror: BTreeMap<SizeKey, MirrorEntry>,  // the layer every read answers from
    lru: BTreeSet<(u64 /*tick*/, SizeKey)>,  // the eviction index, in step with `mirror` (A3)
    ring: BTreeMap<u64 /*seq*/, Vec<SizeKey>>, // keys claimed mutated, for §8.4's overflow policy
    ring_keys: BTreeMap<SizeKey, RingClaim>, // the same keys bytewise: seq + claim time, for the probe
    seq: u64,                                  // bumped inside the same lock that appends to the ring
    low_water: u64,                            // the oldest seq the ring can NO LONGER see
    bytes: usize,                              // mirror's rough footprint, for the cap
}
impl SizeService {
    pub fn persistent(data_dir: &Path, limits: &Limits) -> Arc<Self>;  // worker opens the file; not ready ⇒ no numbers
    pub fn memory_only(limits: &Limits) -> Arc<Self>;                   // StoreMode::Ephemeral, and every test's default
    // Everything below takes *keys*: a host directory is `SizeKey::host(&AbsPath)`, an archive store
    // is `SizeKey::archive(&FsPath)` (F1 — the callers all hold an `AbsPath`, none holds a lossless
    // `FsPath` for a host directory).
    pub fn resolve(&self, dirs: &[&SizeKey]) -> Vec<Option<SizeRecord>>; // THE read: mirror, else one store txn
    pub fn lookup(&self, dir: &SizeKey) -> Option<SizeRecord>;          // walk prune (§8.2, which needs the flags)
    pub fn lookup_many(&self, dirs: &[&SizeKey]) -> Vec<Option<SizeRecord>>; // §8.2's page of children, one txn
    pub fn subtree_known(&self, root: &SizeKey) -> bool;
    pub fn subtree(&self, root: &SizeKey, limit: usize) -> Vec<(SizeKey, SizeRecord)>;  // pre-order, capped
    pub fn record_walk(&self, proof: &WalkProof, rows: Vec<(SizeKey, SizeRecord)>);
    pub fn proof(&self, root: &SizeKey) -> WalkProof;
    pub fn claim_mutating(&self, dirs: &[&SizeKey]); // §8.4's pre-mutation marker: bump seq, append ring
    pub fn note_ops(&self, ops: &[IndexOp]);  // §9: sync in memory, queued on disk — and a claim (F2)
    pub fn add_denied(&self, key: &SizeKey);  // §9.5
    pub fn flush(&self);                       // durable, now: exit path, a Recalculate, tests
    pub fn mirror_len(&self) -> usize;         // the mirror, not the cache (`is_mirror_empty` too)
}
```

`resolve` returns `SizeRecord`s, not `FileSizes` (rev 2.1): the page read and §8.2's prune want the same batched answer and only the prune can use `flags`; a caller that wants the wire pair calls `SizeRecord::sizes()`, the same projection `DirSizeStat::sizes` is.

**One `Mutex<Memory>`, covering the mirror, the ring and `seq`.** Rev 1 had the ring and the mirror under different locks, so an `invalidate` could land between §8.4's filter and its insert and put a stale row into the layer the UI reads. One lock means the sequence *read seq → filter → insert* is atomic against invalidation, which is what makes §8.4 true. The lock is taken per batch (≤1024 rows), not per row.

Concurrency, against the verified redb 5.0.1 surface:

* `Database::begin_write()` **blocks** (`db.rs:1953-1965`); `try_begin_write()` yields `TransactionError::WouldBlock` (`:1966`). So writes belong to the worker only, and the UI thread never touches a write transaction. Reads are cheap snapshots (`begin_read`) and never block; **a read transaction never crosses a call boundary** — `resolve`/`subtree` decode into owned `SizeRecord`s and drop it, or their snapshot pins space against page reuse.
* The worker owns **`Database` itself** (`Mutex<Database>` inside the worker's state, not `Arc<Database>` in the service), because `compact(&mut self)` (`db.rs:1284`) and a quiescent read need `&mut`, and `CompactionError::TransactionInProgress` is returned if any read reference is live (`db.rs:1305-1307`). Readers therefore take their own `Arc<Database>` clone from a `Mutex<Option<Arc<Database>>>` handle the worker publishes once the open succeeds; compaction is attempted **only at the two quiescent points** where nothing else can hold a handle: right after open (before publishing) and right after `flush()` at shutdown (after the readers' handles are dropped, rev 1's "at a moment when no read transaction is open" was a race, not a policy).
* Batches: the worker coalesces whatever is queued (≤200 ms, ≤50 000 rows), opens **one** write transaction, applies removes before upserts, commits. Small batches mean a `begin_write` from a second source never waits long.
* Durability per commit: `Durability::None` for an upsert-only batch, `Durability::Immediate` for any batch containing a remove (§9.3). `set_durability` returns `Result<(), SetDurabilityError>`, refuses `None` only in the multi-process modes we do not use — and its error is propagated, not discarded (rev 2.1, F11): a batch whose lazy policy was refused is not committed and not counted as a lazy commit.
* The worker is joined on `SizeService::drop` after a final durable `flush()`; `Session` owns the service, so this is the lifetime question `JobRegistry` already answers.
* The mirror is bounded by `limits.size_cache_mirror_bytes`; `MirrorEntry { record: SizeRecord, charged: usize }`; LRU by a per-hit tick kept in a `(tick, key)` index, evicted by `pop_first` — O(log n) per victim. Rev 2 shipped `BoundedCache`'s *scan* (`min_by_key` over the mirror per victim), which measured 30-43 s for one 1024-row batch into the default 8 MiB cap and ran under the one lock (review A3): "the idea, not the type" meant the eviction must not be the type's O(n) either. Eviction means "unknown", never "wrong" — the row is still in the store.

## 8. Decision D6 — the walk: rewritten as frames, then prune, fan out, prove

**Rev 1 was wrong about the existing code.** `DirService::dir_size` (`dirs.rs:942-1013`) is a flat LIFO stack of *pending* directories with one `(bytes, files)` accumulator for the root: there is no per-directory total, no parent link, and no post-order moment at which a directory's total is final. The fan-out therefore needs the walk **rewritten** into a frame stack (the shape `walk_flat` already uses, `dirs.rs:849-895` + `Frame` at `:1214`), not extended.

```rust
struct SizeFrame { dir: AbsPath, bytes: u64, files: u64, dirs: u32,
                   children: Vec<DirEntryLike>, next: usize, partial: bool, known: bool }
```

1. **Post-order emit.** When a frame's children are exhausted its `(bytes, files, dirs, flags)` is final: it is reported through `record_walk` (batches of 1 024 rows) and added into its parent's frame. Rows travel in batches and the frame stack is the only other state, so **nothing is proportional to the number of directories**: legacy's `map[string]DirSizeInfo` over the whole tree (`api/dir.go:375`) is not copied. What the stack *does* hold is one `Vec<DirEntryLike>` and one `Option<SizeRecord>` per **open** frame — the walk's frontier, and the root's entry list stays alive until the root retires — so the bound is the depth plus the width of the open chain, ~64 B per entry (measured: 63.9 MB for a 1 M-entry root's deep copy, for the walk's whole life, and +144 MB of `child_rows` temporaries and retained `cached` rows when those entries are all child directories). For a 100 k-entry folder that is ~20 MB, transient; a pathological 1 M-child-directory root is ~200 MB. Bounded, not constant — the pre-rewrite walk `read_dir`ed a directory, dropped its list before descending, and so paid the widest single directory instead of the sum along the open chain. The shape that would buy the rest back is in §17.
2. **Prune on a cache hit — but only on a trustworthy row.** Before pushing a child directory, ask `lookup(child)` — or, for a whole page of children, `lookup_many(&[&SizeKey])`, which costs **one** read transaction instead of one per child (rev 2.1, F8: a cold 100 000-directory walk must not pay 100 000 `begin_read`s). A hit adds the cached `bytes`/`files`/`dirs` to the current chain and is **not** read from disk. A hit on a row carrying `F_PARTIAL` is **not** a prune (its total is a lower bound; rev 1 pruned on it, which would make one transient `EACCES` permanent): the child is re-read, and if it is still unreadable its row is rewritten with `F_PARTIAL`, and that flag propagates up into every ancestor of the current walk (§8.6), so the parent's total is honestly marked too.
3. **Ancestors above the root are not written.** Writing them would assert a total that omits the un-walked siblings — the one way to produce a confident wrong number. Legacy agrees (its accumulate loop breaks at `root`, `api/dir.go:402-404`). `record_walk(&WalkProof, Vec<(SizeKey, SizeRecord)>)` enforces it (rev 2.1): a row that is not at or under `proof.root` is **dropped**, not debug-asserted, so a walk that grows this bug loses rows instead of caching lies. Keys, not raw bytes, so the check is possible at all.
4. **Proof against a mid-walk mutation.** `WalkProof { seq: u64, root: SizeKey }` is captured from `Memory.seq` at walk start. `record_walk`, under the one lock, compares: equal ⇒ store; else filter the batch against the ring's keys since `proof.seq` (expanded to their ancestor chains) and drop any row that is an ancestor-or-self of one; and if `proof.seq < Memory.low_water` (the ring overflowed and can no longer say what moved) **discard the whole batch**. The missing half of rev 1: the ring is only useful if the mutation is *recorded* before it can happen, and ops are reported after the fact (`index/intent.rs` contract, and the paste job batches its `note_all` to the end of the job, `session.rs:1462-1482`). Hence §9.4's `claim_mutating` call **before** the filesystem change, from the same sites that later call `invalidate`.
5. Empty and unreadable directories get rows: `0/0` and `F_PARTIAL` for the unreadable, matching the golden database's `tree/empty-dir 0 0`, `tree/noread-dir 0 0`, `tree/noexec-dir 0 0`.
6. `F_SUBTREE_KNOWN` is set when every child directory of the frame was descended or pruned. A child that could not be read still gets a row (`0/0 + F_PARTIAL`), so "known" and "partial" are orthogonal and a later walk can prune on the *known* children without trusting the partial one.
7. `dir_size` (`dirs.rs:942`) keeps its exact signature and semantics, and it is the ONE walk: whether it prunes is a field, `DirSizeOpts { prune: bool }` (rev 2.3), default `true`, so `Default::default()` and every current caller keep the cached behaviour. It never looks up its own root — a re-walk always re-measures the root frame and re-`lstat`s the root's own files — and with `prune: true` it credits its children's clean rows (§8.2, which cannot change an answer, only the reads). With `false` it asks the cache nothing at all and re-measures the whole subtree, writing exactly the rows a cold walk writes (`F_FROM_CACHE` included). Both values exist because both questions get asked: `true` is the feature, `false` is **trust** — `Folder size ▸ Recalculate` (§2's manual repair, step 7) and `dir_size_matches_go` have to be able to re-measure a directory whose *children* have rows, and a pruning walk credits the very row the caller distrusts instead of reading it. The parity gate walks with `prune: false` from this revision, so `dir-size-*.json` compares a fresh disk measurement; `RecordingSink`'s progress assertions (`items` = visited, `bytes` = the root's running total) are untouched by either.

## 9. Decision D7 — invalidation

### 9.1 Where it hooks (rev 1's `tee` is withdrawn)

Rev 1 proposed installing `tee(index_sink, size_sink)` as the session intent. That would have **silently disabled the search-index drain**: `drain_index_queue` refuses to run unless the live intent *is* the queue (`session.rs:2275-2279`, `if !Arc::ptr_eq(&self.intent(), &queue) { take(); return }`), and `Session::set_intent` (`:2315`) replaces the whole sink, so every test that swaps the intent would also un-feed the size cache.

Instead: make the **`Session` methods the only funnel**. `Session::note_index` (`:640`) exists; add `Session::note_index_all(&[IndexOp])`; both forward to `self.intent().note*(..)` **and** to `sizes.note_ops(..)`; convert the ~10 sites that today call `sess.intent().note*(..)` (paste `:1462-1482`, paste_members `:1582-1586`, delete `:1654-1656`, rename `:1717`, mkdir/create `:1756/:1793`, chmod `:1828`, revert `:1933-1948`, extract `:3236`, watcher `:2484-2487`) to the Session methods. `Arc::ptr_eq(&self.intent(), &queue)` stays true in production, `set_intent` in tests keeps feeding the index, and the size path is fed regardless of whether a search database opened (rev 1's "a missing DB means `noop_intent`, so the tee is needed" was also mis-anchored: the choice is `session.rs:553-557`).

### 9.2 The rule, per variant — unconditional, both sides

Never probe "does a row exist" to decide the shape of a delete: a `to` without a row can contain children that have one (the merge case: `move_item` turns a directory-onto-directory into `merge_dir_into`, `ops/move.rs:188-196`, and `Session::paste` reports one op per top-level pair, `session.rs:1462-1480`), and a moved-away subtree leaves rows under a name that can be re-created and then pruned-on. For **every** op, and for `from` **and** `to`:

1. delete the subject key,
2. delete the whole `[subject+\0, subject+\1)` subtree range,
3. delete every strict ancestor (by `\0` cut).

Rev 2 added "… and clear `F_SUBTREE_KNOWN` on those that survive", and step 1 shipped a mirror scan implementing exactly that. Rev 2.1 deletes both the clause and the scan (review A4): after rule 3 there is **no surviving strict ancestor** of a subject — rule 3 deleted all of them — so the set the clause protects is empty by construction, and the loop cost a second quadratic pass over the mirror per call (measured 6-8 s for a 10 000-file paste, on the session thread, for nothing). A mirror row that is *not* an ancestor of a subject has, by the same fact, no child the op touched: its flag is still true.

`AttributesChanged` is **excluded**: mode bits are not in Σ `st_size` (§15), so a `chmod -R` over 10 000 files would wipe ancestor chains for nothing. `Refreshed` stays in (it means "re-stat this"). A subject inside an archive store invalidates the archive **file's** ancestors and the `ar:<host>` subtree, because the host file's bytes changed — the rule exists before the writer does (§1.8, §17.2).

### 9.3 Cost, and why a delete is durable and an insert is not

A 10 000-file paste is 10 000 ops sharing `depth` ancestors, so `note_ops(&[IndexOp])` decodes all keys, expands each to its ancestor chain, collects one `BTreeSet<SizeKey>`, sorts it, drops it from the mirror **synchronously** (that is the layer the UI reads, so the next frame already shows `--`), and queues the sorted vector for the durable deletes. 10 000 ops ⇒ ~depth deletes.

Losing an upsert costs a re-walk. Losing a delete re-materialises a wrong number at the next open. So a batch containing any remove commits `Durability::Immediate` — one `fsync`, next to the copy or delete that caused it. These are `fsync`s in `store/`, outside `durability_guard`'s reach (`source_guards.rs:359` scans `ops/` and `archive/`), which is correct, but the *per-entry* habit that guard exists to stop must not creep in: one fsync per **batch**, never per op. Rev 1 rejected "delete before the mutation"; that argument was about the fsync and is kept (§9.4 puts the *in-memory* marker before the mutation, which costs nothing).

### 9.4 The pre-mutation marker

`Session` calls `sizes.claim_mutating(&[dest_parents…, src_parents…])` before it touches the filesystem, from the same places that later invalidate: the paste job's destination parents and source parents (`session.rs:1442/1458`), delete's parents, rename's both, mkdir's parent, extract's dest, revert's parent, chmod skipped (§9.2). It bumps `seq` and appends to the ring under the one lock; it is memory-only, not durable, and costs a `Vec` push. It is what turns §8.4 from theatre into a real filter, because the walk's read of a directory now always happens either before the marker (and its row is dropped) or after it (and it sees the post-change bytes).

**An invalidation is also a claim** (rev 2.1, F2). `note_ops` bumps `seq` and appends its subject keys to the ring in the same critical section as the mirror deletes, because the op feeders are not all ours: the watcher path (`session.rs:2484-2490`) reports `Created`/`Pruned` for a foreign process with no `claim_mutating` in front of it, and without the bump a walk whose proof predates the op re-published the deleted row *and* cancelled its queued durable delete (`Pending::push` drops a remove a later upsert names) — a wrong number that survived restarts. The ring's bound is counted in **keys**, not slots, so a 10 000-op invalidation cannot inflate the probe cost, and §8.4's probe is a range descent over the key-ordered index (`row` is a lie iff a ring key lies in `[row, row+\1)`), never a scan of the ring.

### 9.5 Not cached at all, and the app's own writes

Two denials at open, because `AppPaths::data` and `probe_scratch` are the same directory in the binary and different ones under `--config`, a portable layout or a test: `probe_scratch`, and the parent of `config.json` — which is the directory that really holds `sizes.redb`, `zen-man.db`, `config.json` and `action.log`. `record_walk` refuses a key under either.

The writes those denials exist for report no `IndexOp`, and they must not: `Session::save_config`, `append_log`, `mark_log_reverted`, `install_icon` and `workspace_save` each call `Session::note_self_write`, which hands the service one `IndexOp::Refreshed` for the file it just rewrote — **sizes-only, never through `note_index`**, because feeding `config.json` and `action.log` to the user's search index is worse than a stale total in a directory the user owns. `check_config_file`'s `.corrupt` copy runs before a `Session` exists and cannot be reported; a recovery-path file appearing once in a directory the user is unlikely to be measuring is accepted (§17.7).

**Residual, accepted:** `sizes.redb` and `zen-man.db` grow inside the data directory, and nothing notes *those* writes (the worker would have to call back into the service it serves). A cached total for an **ancestor** of the data directory therefore counts the app's own files and ages when they grow. Bounded by the size of the undo log and the index, on a path the user rarely measures. Two ways to close it if it ever matters: have the walk skip a denied subtree's bytes and mark the frame `F_PARTIAL` (a stable, `du --exclude`-style answer), or give the worker a back-channel to note its own file (`Session::note_self_write` is already the sink).

A refusal is also a **cleanup** (rev 2.3): a row that already exists under a prefix that is refused *later* is deleted at the moment of the refusal — `add_denied` drops the prefix's rows from the mirror, claims the key so no store read revives them before the durable delete lands (F2's rule), and queues the subtree remove (`Immediate`, §9.3). Before this, such a row was pruned on forever: §8.2 asks nothing of a prune but "clean row", and a refused row can never be rewritten, so the parent kept promising a complete scan (§6) over a subtree the cache had stopped measuring — a refusal that keeps serving the old rows is half a refusal.

## 10. Decision D8 — the read path (nothing per frame, nothing per row)

Today: `dock_content.rs:220` builds a closure that calls `Session::cached_dir_sizes(&[one_path])` **once per directory row per frame**, and `DirService::cached_sizes` answers with a `Mutex` lock plus a linear `iter().find()` over the LRU map (`dirs.rs:912-925`), with `DirSizeStatKey::of` cloning a `String` per key. Replacement:

1. **Core, at page materialisation.** `DirService::page`/`read_page_flat` slice the row set before building entries (`dirs.rs:776-782`: `cursor::page(rows.as_slice(), …)` then `map(build_entry)`), so the page's directory keys are known there. One `sizes.resolve(&keys)` for the page (≤1 000 keys, `limits.dir_page_max`): one mirror lookup per key, and for misses one read transaction with the missing keys sorted so siblings share leaf pages. `build_entry` fills `FileEntry.files_count` from that batch, which *is* Go's behaviour of answering `files_count` only when a cache row exists. Core resolves the whole page because core has no notion of a viewport; the visible window is a UI concept (`virtual_list::show_list`'s `lo..hi`).
2. **The UI keeps its own page map, not a new `DirPage` field.** `ZenApp` calls `Session::dir_sizes(&[&AbsPath])` once per page materialisation for the **visible window plus a buffer** and stores `Tab.sizes: BTreeMap<AbsPath, FileSizes>`; the frame reads `tab.sizes.get(abs)`. Rev 1's `DirPage.sizes: Vec<Option<FileSizes>>` "aligned with entries" is unsafe: `DirPage` is built in four places (`app.rs:530` for archive listings, `entry.rs:738` `into_page`, `state.rs:464` `empty_page`, and `state.rs:671` `append_page` which extends `entries` and would silently keep the previous page's sizes), the struct derives `PartialEq` so an added field changes what "the same page" means to `jobs_ui`/`perf_frame.rs:106`, and a mis-alignment is a **wrong number**, not a crash. A separate map keyed by path cannot mis-align and is refreshed by construction.
3. `PaneModel::sizes` (`file_pane.rs:405`) and `SizeLookup` (`entry_row.rs:143`) keep their shape — a lookup the row calls with the entry — so `size_cell` and its tests are untouched; `dock_content.rs:220`'s per-frame engine call disappears, and the row indexes the page map by `order.entry_ix(ix)` (a `RowOrder` index is a *visual* row, `file_pane.rs:205`, not an entry index).
4. **A landing walk refreshes what is on screen.** `jobs_ui::route` no longer discards `EngineEvent::DirSizeReady`: it marks every tab that could be showing the walked path (`AppModel::mark_sizes_stale`), and `ZenApp::logic` runs `refresh_stale_sizes` *after* the event drain and *before* any painter, so the number lands in the frame the job finished in. A `DirChanged` marks the same set, because a pane whose listing merely **contains** the changed directory as a row has no reason to re-list itself, and the value it holds is the one that just became false (§10.7).
5. **Status bar.** `RowOrder::selected_items` (`file_pane.rs:297-323`) currently hard-codes `size: None` for directories with a comment saying it is not worth threading; with the tab's map it is one lookup, so a selection of known directories reports real bytes.
6. Invalidation is the mirror's job and it is synchronous, so `--` reappears on the next frame without waiting for a disk write.

### 10.7 A resolved page is a copy, and a copy has to be re-asked

`Tab.sizes` is a shell-side copy of cache rows, and §2's rule is about the *row*. A copy that only ever grows
therefore breaks the rule the moment the engine deletes: the row is `None`, the tab still holds `20 B`, and
the refresh pass cannot fix it because it never asks about a key it already has. That was the shipped
behaviour until a review ran it - a paste inside a directory that is a row of another tab left the old number
on screen indefinitely, and a `Recalculate` landed `5020 B` in the engine behind a `20 B` row. So a
**refresh** re-asks *every* loaded directory row (`Tab::loaded_dir_rows`) and rebuilds the map from the
answers, dropping what now answers `None`; a page landing keeps asking only what it lacks
(`unresolved_dir_rows`), which is the same call when the map is empty because a page swap cleared it.
Deletion is gated on `size_cache().is_ready()`, so a slow `redb` open blanks nothing.

Measured, not assumed: re-asking 10 000 keys costs 6.2 ms on a cold mirror and 3.1 ms warm
(`SizeReader::read_many` is one read transaction for the whole batch, not 10 000 - the question a review
asked before this was believed), and a 1 000-row page is under a millisecond. It is paid on a refresh, never
per frame.

## 11. Decision D9 — the gesture, the menu, Properties

### 11.1 The hold (rev 1's `secondary_pressed()` does not exist)

Checked against the pinned fork (`egui` rev `6d518fc`, `crates/egui/src/response.rs`): there is no `pressed`/`pressed_by`/`secondary_pressed`; `Flags::CLICKED` is set only on release, so "arm on press, fire at 1.5 s, swallow the later click" is still realisable, through `response.is_pointer_button_down_on()` (set from the press frame onwards, `response.rs:640-652`) **and** `ui.input(|i| i.pointer.button_down(PointerButton::Secondary))` — the response flag alone is button-agnostic.

* **Arm on a press, not on a click.** The pinned fork has no `Response::pressed`/`secondary_pressed`, so arming is `hit.response.is_pointer_button_down_on()` **and** a once-per-pane `ui.input(|i| i.pointer.button_down(PointerButton::Secondary))`; the response flag alone is button-agnostic (`response.rs:640-652`, true from the press frame). `file_pane::hold_sight` records a `HoldSight { key, rect, at, is_dir }` for **every** row the pointer is honestly on, because the *debt* below is owed by any press; only `is_dir` rows arm the timer.
* **A row key, not an index.** `row_id(slot, ix)` is positional, so a scroll mid-hold would hand the response to a different entry; the repo's rule for queued commands is "an id and not a strip index". `SizeHold`/`FolderSize` carry `Tab::row_key(entry)` — the listing-relative path (`state.rs:561`), *not* name+mtime as rev 2 said, which is why `a_row_that_slides_away_cancels_because_the_hold_is_keyed` pins a *scroll*, the case where a name is unchanged and an index is not — and the pane resolves it to an index each frame (`RowOrder::entry_ix_of_key`), ignoring the command if the row is gone. Two rows can share a relative path only in a flat listing where a name repeats across depths; the key space is the listing's own, and the resolution takes the first match.
* **A right-drag must not start a file drag.** `drag_started()` is button-agnostic, so today a tremor during a hold fires `RowEvent::DndGrab` (`file_pane.rs:895`). Gate it: `drag_started_by(PointerButton::Secondary) == false`, i.e. `drag_started_by(Primary)` (`response.rs:460`).
* Armed state lives on the **`Pane`**, not on `PaneModel`: `state::Pane::hold: Hold`, because `PaneModel` is rebuilt every frame (`dock_content.rs:225`) and cannot outlive one. `HoldArmed { key, tab, started }` carries the tab it armed in, so a tab switch cancels. The clock is `ui.input(|i| i.time)`, not an `Instant`: it is the seam the sibling `tick_group_hover` already runs on and the one kittest drives, so 1.5 s is six frames and no test sleeps.), disarmed by: the button up before the timer (then the menu opens as usual), the pointer leaving the row's rect by more than `HOLD_SLACK`, a page re-list, or a tab switch. Fired ⇒ `hold_consumed`, which makes the following `secondary_clicked` a no-op, mirroring legacy's `isHoldTriggered` menu suppression (`app.js:150-160`).
* While armed, `ctx.request_repaint_after(Hold::remaining(now))` keeps the animation honest without a busy poll (the same trick `jobs_ui::keep_polling` uses), and a disarmed pane asks for nothing: `hold_watch` is once per pane per frame, and the only per-row cost is one `row_key()` clone for the single row the pointer is on.
* The ring: a 40 px arc growing amber→green beside the cursor, painted in `ZenApp::ui`'s overlay pass beside the tab-group hover flyout (`show_size_ring`, fed by a `SizeRing` mailbox the pane fills when the hold arms and the painter clears each frame: position is a *last-sighted* fact, because the release frame reports no row under the pointer). Its measurements and its two colours are `Tokens` fields in both palettes (`hold_ring_diameter`, `hold_ring_stroke`, `hold_ring_start` `#ffcc00`, `hold_ring_done` `#30fb3d` — `app.js:320-341` — plus `hold_ring_track` and `hold_slack`), because the xtask guards reject a bare colour or a sub-`MIN_MEASUREMENT` literal outside `theme.rs`. `epaint` at this rev has no arc primitive, so the arc is a 96-segment polyline.

### 11.2 The verb

`Command::FolderSize` (label `Folder size`), added to `Command::ALL` and `keymap.rs` with **no default chord** (`Alt+Enter` → Properties already exists; the gesture is the discoverable path), in `menus::file_menu`/`folder_menu` under a `selection && ctx.on_dir` guard. `menus/mod.rs`'s cross-product label tables (`:1753-1850`) and `tests/menus.rs` gain the row; it is an addition, not a Go item, so `xtask parity` is unaffected and `docs/contracts.md` gets a `deviated (added verb)` ledger row.

`ZenApp::measure_size` → `Session::dir_size(path, origin)` (since the "fresh measurement on the gesture" change, this cached-shortcut route is the **automatic** path's — `tick_size_trees`' gate and `resolve_tab_sizes`; the hold and the `Folder size` rows go through `measure_size_fresh` / `measure_sizes_fresh`, §11.3's two-step repair, because a gesture that means "size of this *now*" must not be answered by a row that may be months old):

### 11.3 Properties

The shipped Properties (`properties.rs`) does three things rev 1 only sketched: a clean cached row answers `Receipt::Done` **in the frame the card opens**, with no walk at all (including from a previous run); `Size` reads `calculating…` (`CALCULATING`) while a walk runs and the number is **delivered by the event**, not polled — `warm_size` asks once and returns (`origin.is_some()` is the whole guard), so an open card costs the store nothing per frame; and `Recalculate` routes through the dialogs' existing `Answer` to `Session::dir_size_fresh` (`§8.7`'s `prune: false` walk after `note_ops`'s §9.2 delete), which re-opens the card at `calculating…` because `Dialogs::show` closes the slot for every answer. A failed or cancelled walk gives up back to `--` rather than parking on `calculating…`:

Manual repair now has a second door and a third: the hold gesture and every `Folder size` menu row answer through the same two steps — `ZenApp::measure_size_fresh` on one path, `measure_sizes_fresh` on a selection (one `Session::size_reset`, one fsync, then one `Session::dir_size_remeasure` trust walk per directory) — and the two steps are public on `Session` in their own right (`size_reset`, `dir_size_remeasure`) precisely so a multi-selection reset is not forty. The Size Tree's entry rescan (`take_rescan` → `measure_size_fresh`) and Properties' `Recalculate` (`dir_size_fresh`, the pair on one path) keep calling the same verbs; `dir_size_fresh`'s behaviour is unchanged.

## 12. Decision D10 — what the Size Tree will call (built and tested now; rendered by the Size Tree)

| Size Tree question | Call | Why it is cheap |
|---|---|---|
| Paint `X` and every directory inside it with sizes, no disk reads | `SizeService::subtree(X, limit)` → pre-order `Vec<(SizeKey, SizeRecord)>` | one `range` scan of a pre-order key space; `SizeKey::decode` gives the name |
| Is that picture complete, and which children still need a walk | `subtree_known(&root)` + `lookup_many(&[&child])` | one flag, then one batched read (F8) |
| Fill the gaps without re-reading what is known | `dir_size_cached`'s prune rule | §8.2 |
| "Biggest 200 cached folders" to start a cleanup | `SizeService::largest(n)`, `Session::size_largest` |

`Session::size_subtree(root, limit)` and `Session::size_largest(n)` facades land in this step with contract tests, because an API nobody has called is how you get a bad API. These calls are now actually made: the Size Tree (`docs/size-tree-design.md`) asks `size_subtree_known` as its "is the picture complete?" gate, sizes a tree tab with the one `dir_size` fan-out walk behind that gate, and resolves its rows through `dir_size_records` — the flag-carrying batch the tree's `~` lower bound needs (`docs/size-tree-design.md` §10), since `dir_sizes` projects the flags away. The tree widget and its interaction are built there; `Grouped`'s interaction stayed future work.

## 13. Decision D11 — analytics without SQL, and when to stop

`largest(n)` is a full range scan of the file, merged **by key** with the mirror (the mirror wins a shared key: it is the newer measurement), through a bounded heap capped at `n`, so a directory cannot appear twice in the answer; `prune_before(epoch)` is a full scan collecting keys to delete and then one batched remove. 500 k rows × 32-byte values plus the key pages is hundreds of ms cold on one thread, which is right for a user-triggered verb and wrong for anything automatic. A secondary index keyed by `(u64::MAX - bytes, key)` doubles write amplification and forces a read of the old size before every upsert; not worth it until the scan is measured to hurt.

Both are exposed on `Session` (`size_largest`, `size_prune_before`), which is where §7's thread rule becomes the caller's job: `largest` is a read scan, safe on a job's thread and not in a frame, and its doc says so; `prune_before` opens a **write** transaction and `begin_write` blocks, so `SizeService::prune_before` hands it to the worker (`SizeMsg::Prune { epoch, ack }`) and waits for the ack rather than freezing a paint. The worker commits first and then prunes, so a queued walk row cannot hide from the scan or be re-published behind the delete. Nothing in the shell calls either yet, and no `JobKind` wraps them: the constraint is carried by the worker routing and the doc comment until a verb needs one.

The age prune now has an automatic caller after all, and it is the one quiescent point that already existed: `Worker::open` runs `SizeStore::prune_before(now − limits.size_cache_max_age)` before the compaction of §14, so opening the store drops rows nobody has re-walked inside the age **and** then lets compaction shrink the file it just emptied — the cache's vacuum, on the worker thread, before the read handle exists, with no new timer, thread or idle-tick policy. `SizeService::note_missing` (§9's invalidation, called where `DirService` takes an `lstat` `NotFound` for a directory) is the event-driven half of this cleanup — the cache forgets a path the OS denies, once and then for free — and the age prune is the backstop for everything the events never named, including the rows that were dead before `note_missing` existed.

## 14. Decision D12 — failure, growth, startup

* **Never on the critical path.** `Session::open` does not open the redb file. `SizeService::persistent` spawns the worker, which opens it and publishes a read handle; until then every `resolve` returns `None`, which renders `--`, which is exactly today's behaviour. Startup cannot be slowed by this feature.
* **Open errors are survivable and the file is never deleted.** Named variants, from `redb::error::DatabaseError` (`error.rs:460-473`): `DatabaseAlreadyOpen` (a second instance; the single-instance guard makes it rare, `--no-daemon` plus a crash can do it) and `LockProtocolMismatch` both mean "another handle exists"; `RepairAborted` means our own budget fired; `UpgradeRequired`, `TransactionInProgress`, `Storage(StorageError::Corrupted(…))` mean the file. All map to `SizeStoreError::{Busy, Unavailable, Corrupt, Io}` and one behaviour: run memory-only, log `StartupNote::SizeCacheDisabled(reason)` on the existing notes channel, keep the file untouched. Only the explicit `Maintenance ▸ Reset size cache` verb (or a hand delete) removes it — rev 1 contradicted itself here (§19).
* **Repair is not free and is not automatic.** With neither two-phase commit nor quick-repair (both opt-in, `transactions.rs:1474/1493`) the allocator state is not loadable (`get_allocator_state_table` → `used_two_phase_commit`, `db.rs:1901-1907`), so **every** open walks the whole file to rebuild it (`db.rs:1823-1857`). That is off the UI thread by D12, but still bounded: `Builder::set_repair_callback` + `RepairSession::abort()` once `progress()` has been polled past `limits.size_cache_repair_budget_ms` returns `DatabaseError::RepairAborted` and we fall back to memory-only (`RepairSession` exposes only `abort`/`progress`, `db.rs:2270-2292`, so the budget is wall-clock in the callback, not a page count). Retrying the open later is a plain second `Database::open`, and rev 2.1 (F9) ships it: the worker remembers whether the failure was `SizeStoreError::is_retryable` (a lock, or our own budget — never damage) and a later `flush()` re-opens and applies what is still queued. A failed *batch* keeps its handle: re-opening a path this process still holds would only meet `DatabaseAlreadyOpen`, and the deletes are put back on the queue instead (bounded, deepest keys dropped first, so a chain keeps its ancestors).
* **Growth.** redb reuses free pages but never shrinks. Compaction (`CompactionMode::Balanced`) runs only at the two quiescent points of §7 (right after a successful open, before the read handle is published; and after the shutdown `flush()`), driven by `stats()` saying live bytes are under half the file. Both are optional and skip on `CompactionError::TransactionInProgress`. Opening the store is the cache's vacuum: §13's age prune runs first, and if it (or a life of lazy batches and deletes) drove live bytes under half the file, compaction follows on the same handle.
* **`StoreMode`.** `Full` ⇒ `sizes.redb` next to `zen-man.db`. `SessionPaths::sizes_db()` derives it from `database`'s parent, following `icons_dir()`'s precedent (`session.rs:331-341`) of not growing `SessionPaths::new`'s argument list, so `main.rs:567-572` gains one line and no `AppPaths` change. `Ephemeral`/`NoDb` ⇒ `memory_only`, nothing written.
* **Settings.** No `config.json` field in this step: `xtask contracts` guards that file's Go wire shape and `ZenConfig::limits()` reads `ConfigLimits` overrides; a size-cache knob would land in shell settings (`persist.rs`, the recents-ring precedent) when a Settings panel wants one. `Limits` gains `size_cache_mirror_bytes`, `size_cache_repair_budget_ms`, `size_cache_proof_ring`, `size_cache_max_age: Option<Duration>` with defaults, all reachable through `Limits::default()` only.
* **The Windows gate.** `xtask cross-target`'s hard rung checks a fixed list for `x86_64-pc-windows-msvc` (`cross_target.rs:24-26`); step 1 adds `redb` to it so the compile is actually checked. redb's default `ConcurrencyMode::ExclusiveWriter` whole-file lock is documented as working everywhere (`db.rs:2311-2317`).

## 15. Parity notes (what stays Go-exact)

| Rule | Kept how |
|---|---|
| `size` = Σ `lstat().st_size` of non-directory entries; directories contribute nothing but their contents | unchanged arithmetic, now under frames (§8.7) |
| symlinks are files at link size, never followed; hard links counted per name; hidden files counted; mounts crossed; uncapped | unchanged. Note `show_hidden` filters no listing (`ZenConfig::show_hidden` is not consulted by `DirService`) and `indexer.excludes` are indexer-only, so a total always includes hidden and "excluded" content, exactly as Go's walk does |
| unreadable dir ⇒ a `0/0` row, its contents missing from every ancestor | unchanged, now cached (`noread-dir`/`noexec-dir` in the golden database) **and** marked `F_PARTIAL`, and never pruned-on (§8.2) |
| `files_count` appears on a listing row only when a cache row exists | kept; the row comes from the redb cache instead of `folder_sizes` |
| a size walk warms descendants, so a later listing gains `files_count` | kept, and widened from root-only to every descendant (legacy did the widening; `docs/contracts.md:190`) |
| the walk never errors for a per-entry failure | kept (skip) |
| `journal_mode = delete`, one connection, the golden's 31 `folder_sizes` rows | untouched (D1) |

Two deliberate deviations get ledger rows: **the walk prunes on cached children** (legacy re-walks everything on every hold) and **rows are invalidated** (legacy never does; §*`/api/dir/size`* gains a "the port deletes them" sentence).

## 16. Steps

1. `store/sizes.rs`: `SizeKey` (encode/ancestors/subtree-range/decode; unit tests for the `/a`//`/a b`/`/a-b`/`/a.txt` order, `%`-escaped components, a NUL in an archive member name, `C:` vs `D:` vs UNC vs `\\?\C:`, a non-UTF-8 unix name, the outer-vs-nested archive pair, and — rev 2.1/F1 — that no entry point can produce two keys for one directory or a bare-scheme key), `SizeRecord` codec (+ `sizes()`), `open` (off-thread, repair budget, error mapping), `read_many`/`read_subtree`/`write_batch`/`delete_prefix`/`largest`/`prune_before` (the last three crate-internal: §7 forbids a write transaction on a caller's thread). Add `redb` to `cross_target::PLATFORM_DEPS`. Unit tests only.
2. `services/sizes.rs`: `SizeService` (memory-only first), `resolve`/`lookup_many`, `record_walk` with `WalkProof` + ring + `low_water`, `claim_mutating`, `note_ops`, the worker and its durability policy (and its retry, §14). Mirror tests need no filesystem; store tests use `scratch::create`.
3. Swap the owner: `DirService::new(.., Arc<SizeService>)`; delete `DirInner::sizes`, `DirSizeStatKey`, `cached_sizes`, `put_size`; page/`read_page_flat` resolve once and `build_entry` fills `files_count` from the batch; `Session::cached_dir_sizes` delegates; `Session::dir_sizes` (UI-facing, `&[&AbsPath]`) added. `dock_content.rs:220` and the per-frame closure die; `Tab.sizes` + `order.entry_ix` + `selected_items`' real bytes. `contract_dirs::dir_size_matches_go`, `contract.rs::d01/d12`, `tests/file_pane.rs`, `perf_frame.rs` pass **with no changed expectations** — that is this step's proof.
4. The walk rewrite (`SizeFrame`), then `dir_size_cached` with fan-out, prune, `F_PARTIAL` propagation, `F_SUBTREE_KNOWN`; `Session::dir_size` switched over. New contract test: walk a tree, assert a row for every descendant; re-walk with a counting `FsSource` and assert the pruned subtrees were not read; re-walk after chmod-ing a child unreadable and assert it is re-read.
5. Invalidation: `Session::note_index`/`note_index_all` funnel + the ~10 call-site conversions, §9.2's unconditional deletes, `claim_mutating` at the §9.4 sites. Tests: paste into a cached dir ⇒ ancestors gone from mirror and store; 10 k-file paste ⇒ ~depth deletes; merge-into-a-cached-dir ⇒ the merged-into subtree is gone; a move away ⇒ the old subtree's rows are gone; `chmod -R` ⇒ nothing invalidated; `Arc::ptr_eq` index drain still runs (existing index contracts must stay green).
6. Gesture: `SizeHold`/`FolderSize` with `RowKey`, the `drag_started_by(Primary)` gate, the ring, `Command::FolderSize` + menu row, `jobs_ui` consuming `DirSizeReady`, `Tab.pending_size`. kittest `tests/folder_size.rs` (arm, hold-to-fire, release-before-fires-then-menu, move-off cancels, cell fills, drag does not start) plus updated `tests/menus.rs`.
7. Properties: instant cached number, `calculating…`, `Recalculate`. Update `tests/archives.rs::properties`, `tests/dialogs.rs`.
8. Docs: this file's status, `docs/contracts.md` (two ledger rows, the two sentences, §*SQLite storage* pointing at `sizes.redb`), `PROJECT_OVERVIEW.md`'s Read Triggers (`Change cached directory sizes → services/sizes.rs, store/sizes.rs, contract_sizes.rs`) and the core scope file's module table.
9. `Session::size_subtree` + `size_largest` + `prune_before` with contract tests — the Size Tree's API surface, still no tree UI.

## 17. Not built here

1. The Size Tree view — **built** (`docs/size-tree-design.md`): the fifth `Recursive listing` entry, its rows from one plain listing per opened node, its numbers from §12's gate and the §8 fan-out walk. Archive members stay outside it — the mode is refused on an archive tab (`docs/size-tree-design.md` §17.4), for this section's §17.2 reason and because a per-node fold-out is a host-path call.
2. Archive-member sizes. `SizeKey` nests `ar:` and §9.2's rule exists, but archive listings bypass `DirService` (`app.rs:530`) and an archive's manifest may make a walk unnecessary at all. Rows for `ar:` are simply never written, so archive rows keep showing `--` (§1.8).
3. Windows path-case normalisation (§4.6).
4. A `Settings ▸ Sizes` panel (mirror bytes, max age, clear) — `persist.rs`-style shell settings, never `config.json`.
5. `DirChanged::Modified` from `IN_MODIFY`/`IN_CLOSE_WRITE`, which would close part of §2's hole for watched roots.
6. Cross-instance cache sharing (the file is exclusive-writer; a second instance runs on the mirror alone).
7. Compaction beyond the two quiescent points.
8. The near-constant-memory frame behind §8.1's bound: credit a frame's *file* bytes when the frame opens and keep only the child-**directory** names in it, so a wide root's full entry list is not alive for the walk's whole life (the same change would shrink `child_rows`, whose temporaries are the other +144 MB). What not doing it costs, measured: 63.9 MB for a 1 M-entry root's list, ~200 MB for a 1 M-child-directory root, ~20 MB for a realistic 100 k-entry folder — transient, on top of what the pre-rewrite walk already paid, and still under legacy's whole-tree map. The walk is correct at 100 k entries, which is what zenman lists; revisit when it isn't.

## 18. Measurement plan (cheap, before step 4 is called done)

`cargo test -p zenman-core --release` with a bench-shaped test over `tests/fixtures/tree`: (a) `resolve` of 1 000 sibling keys cold vs warm, (b) a 100 k-directory `write_batch`, (c) a `subtree` scan of a walked root, (d) the same walk with the cache warm to show the prune's saving. Recorded in the step report, not in the doc, so a future regression can be compared to something.

## 19. Review log

* **Claude (web)** — `/tmp/zen-mcp/chat/chat-1796550326305.md`: batching, the `\0` separator, "one writer thread, never write from the UI", durable deletes, batch caps. Its `(verify)` signatures were checked against `/tmp/redb5/redb-5.0.1/src`: the range argument type is `KeyRange` (not `RangeBounds`), `Table::retain_in(range, pred)` exists (`table.rs:216`), `set_durability` returns `Result`, `Durability::Immediate` is the default, two-phase commit and quick-repair are opt-in, the page cache default is 1 GiB (`db.rs:2389`, an eviction cap, not a reservation, so lowering it is advisable), `begin_write` blocks and `try_begin_write` returns `WouldBlock`, and there is no `Error::TransactionClosed`. Rejected from it: one transaction per walk, "delete-before-mutation ordering" for the fsync, a secondary index now.
* **Adversarial repo review (rev 1 → rev 2)** — twelve blockers, all applied: `tee()` would have broken the index drain (`session.rs:2275-2279`) → the `Session::note_index` funnel (§9.1); the proof could not see an unreported mutation → `claim_mutating` before the change (§9.4); two locks → one `Mutex<Memory>` plus a `low_water` overflow policy (§7, §8.4); the walk does not "already hold the ancestor chain" (it does not — flat stack, `dirs.rs:963`) → an explicit rewrite as frames (§8); `components_clean()` drops the Windows prefix and root (cross-volume collisions) → components from `FsPath`/`as_path().components()` with the root kept (§4.5); an archive member can contain `\0` → per-component escapes (§4.4); the `ar:` sketch dropped the nested field and mis-quoted the grammar → scheme + host + nested + member (§4); `DirPage.sizes` would mis-align in `append_page` and `PartialEq` → the UI-side `Tab.sizes` map (§10.2); the watcher does not see in-place writes and is off by default → §2 restated honestly; `secondary_pressed()` does not exist and row ids are positional → `is_pointer_button_down_on` + `button_down(Secondary)` + `RowKey` + the `drag_started_by` gate (§11.1); conditional invalidation misses merges and moved-away subtrees → unconditional subject+subtree+ancestors on both sides (§9.2); pruning on `F_PARTIAL` would make a transient `EACCES` permanent → prune only on clean rows, propagate the flag (§8.2). Corrections also taken: `Locked`/`clear_table`/`TypeError` are not redb names (`DatabaseAlreadyOpen`, `delete_table`, `TableTypeMismatch`/`TypeDefinitionChanged`); `compact(&mut self)` is unreachable through an `Arc`, so the worker owns the `Database` and compaction moves to the quiescent points (§7, §14); the record is 30 significant bytes, padded to 32 (§5); `AttributesChanged` does not change Σ `st_size` (§9.2); `noop_intent` is chosen at `session.rs:553-557`, not `~670`; non-UTF-8 names collide through `to_string_lossy` (§4.6); redb pulls `libc` on linux, already in the lock (§3); `redb` joins `cross_target::PLATFORM_DEPS` (§14).
* **Adversarial code review of step 1+2 (rev 2 → rev 2.1)** — four blockers and fifteen follow-ups, all applied. **F1**: one key per path — `SizeKey::of(&FsPath)` routed an `Fs`-store path through `host_abs()`/`to_relative()` (lossy text, `components_clean()`), so `/tmp/\xff` and `/tmp/\xfe` collided, `of` and the byte-exact encoder disagreed even for pure-ASCII paths (an invented `fs:\0/` ancestor), and `invalidate` used the lossy side, so a row a walk wrote was invisible to reads and unreachable by invalidation → `of` deleted, `SizeKey::host(&AbsPath)` and `SizeKey::archive(&FsPath)` (which refuses `VfsKind::Fs`) are the only entry points, the whole service speaks keys, and the bare-scheme key `of`'s error fallback manufactured is now unconstructible and refused by `add_denied`. **F2**: an invalidation is also a claim — `note_ops` bumps `seq` and names its subjects in the ring, because the watcher reports ops with no `claim_mutating` and a stale walk used to resurrect the deleted row *and* cancel its queued durable delete. **F3**: the LRU index replaces the per-victim mirror scan (measured 30-43 s per 1024-row batch under the one lock; now 17 ms for 40 000 rows). **F4**: the `F_SUBTREE_KNOWN` "clear it on survivors" pass is deleted, with §9.2 rule 3's clause and §6's bullet, as provably vacuous and a second quadratic (6-8 s for a 10 000-file paste; now ~14 ms). Two of the findings were **doc errors, corrected here**: §4 rule 1's worked order (`space` < `-` < `.`, so `/a b`, `/a-b`, `/a.txt`, not the printed order) and §4 rules 5-7's claim that the lossless guarantee lives on `FsPath` (it lives on the `SizeKey::host` entry point; `decode` is a display helper, not an inverse, for non-UTF-8 and Windows-spelled host keys). Also applied: `set_durability`'s error propagated and the counters documented as *policy applied, not fsync observed* (with the three reopen tests renamed to what they can prove, since redb promotes a pending non-durable commit on `Database::drop`, `db.rs:2195-2204`); `largest`/`prune_before`/`clear` crate-internal; the worker's range merge made linear and ranges counted in the batch cap; reads stop re-materialising a row an invalidation is deleting; `lookup_many`; queued deletes kept across an `Unavailable` store and retried on `flush`; real paths in `SizeStoreError`; `note_ops`/`mirror_len`/`is_mirror_empty` renames; `record_walk` takes keys and enforces §8.3; one `is_ancestor_or_self`.
* **Code review of step 3 (rev 2.1 → rev 2.2)**. Steps 4 and 5 are **swapped**: invalidation (now step 4)
  lands before the walk's descendant fan-out (now step 5), because a fan-out that is not yet invalidated
  is exactly the durable-forever-wrong-number that §2 forbids, and the root-only rows that step 3 already
  writes are few enough not to matter. Three things step 3 exposed, tracked here so the later step fixes
  the right file:
  1. `Session::dir_size`'s "already cached ⇒ `Receipt::Done`" answers through `cached_dir_sizes`, which
     reconstructs a `DirSizeStat` and therefore **loses `F_PARTIAL`** — so a lower-bound row stops the walk
     instead of re-reading. Step 4 (fan-out) must decide through `SizeService::lookup` and treat a partial
     row as not-done (§8.2's rule applies to the walk's *inputs* and to this shortcut alike).
  2. `size_cell`'s `(bytes: None, files: Some(_))` arm is reachable for the first time (the count comes from
     the engine's page, the bytes from `Tab.sizes`, and the two are resolved at different moments). It reads
     `-- (3 files)`; that is honest ("count known, bytes unknown") and stays, but a kittest case pins it so a
     future change cannot silently make it `0 B (3 files)`.
  3. The engine's page cache is not invalidated when a walk lands, so a cached page keeps answering
     `files_count: None` for a row whose size has just been measured; the bytes and the count therefore
     reach the row through `Tab.sizes` only. Step 4's invalidation evicts pages on the paths it already
     touches, which makes the common case self-correcting; the walk itself still does not evict, by design
     (a walk changed no directory contents).
  Fixed in the review pass: `Session::flush_sizes` on the autosave tick used to open a write transaction
  and `Immediate`-commit an **empty** batch (an fsync per tick, forever); `Worker::commit` now skips an
  empty batch unless a lazy batch is still un-promised (`BatchReport::durable` tells the worker when), so a
  flush pays at most one promotion per lazy batch — `an_idle_flush_promotes_a_lazy_batch_once_and_then_costs_nothing`.
* **Adversarial review of the two UI phases (rev 2.3 → rev 2.4)** — three blockers, all shipped fixes in `9d07ec4`: `Tab.sizes` was insert-only, so a tab painted a number the engine had already deleted and the refresh pass could not correct it (§10.7, with the re-resolve cost measured at 6.2 ms/3.1 ms for 10 000 keys); `SizeService::largest` merged the file and the mirror without key identity, returning mirrored rows twice; and the `Folder size` row the chip menu gained was refused by `dispatch_folder` with a warning toast - three tests pinned its label and none clicked it, which is the lesson. Five more: the click dead zone is now paid for file rows and the background band too, a fresh press no longer inherits the previous gesture's `consumed` flag, `SizeKey::host_abs` no longer claims a Windows key decodes on unix, and three tests that could not fail were renamed or rewritten. Its eight doc findings are the edits above; the two claims it was asked to check (`Session::open` hard-wiring `OsDirRead`, and `size_cell`'s text being absent from the accessibility tree - which also means `tests/file_pane.rs`'s `undefined` assertion has never asserted anything) are both true and recorded in §17.
* **Adversarial code review of the walk rewrite (rev 2.2 → rev 2.3)** — no blocker; six fixes, all
  applied. `DirSizeOpts` gained `prune: bool` (default `true`, so every existing caller is unchanged),
  because §8.7's cache-disabled form of the walk did not exist and its absence cost two real things: the
  parity gate's `dir-size-subdir`/`dir-size-many` cases were being compared against a total partly
  assembled from rows the first case's walk had just written, and `Folder size ▸ Recalculate` — §2's manual
  repair — could not re-measure a directory whose *children* have rows, because a clean child row is
  credited instead of read (§8.7 now says which caller uses which value, and `dir_size_matches_go` walks
  with `prune: false`); `add_denied` now *deletes* what it denies (§9.5: mirror drop + F2 claim + queued
  subtree remove, because a row written before the denial was pruned on forever and could never be
  rewritten); `SIZE_CASES` gained `want_partial`, so the parity branch follows the fixture's hostile modes
  instead of the row it is supposed to be checking, and the `Done` receipt's **value** is pinned to the
  golden rather than to its own shape; `add_denied`'s doc comment was retrieved from behind `is_denied`,
  where rustdoc had been rendering it onto the wrong function; and the walk gained the two test shapes
  nothing had — a frame that interleaves a pruned child, a missed child and files (`…_an_interleaved_frame_of_prunes_and_misses_walks_like_a_cold_one`,
  whose row-for-row equality with the cold walk is the alignment proof), a lone cached child in the head
  and in the tail slot (the cursor's off-by-one guard), and a refusal test with a non-denied sibling as a
  control (its `!subtree_known` assertion also passed for a walk that never set the flag at all) plus a
  depth-2 refusal to show `known` clears all the way to the root.
  Two sentences of documentation were **false** and are corrected: §8.1's "Constant memory" and the walk's
  "memory is proportional to the tree's *depth*" — the frame stack holds the open chain's entry lists, not a
  per-directory map, and the measurement is 63.9 MB for a 1 M-entry root's list plus +144 MB of `child_rows`
  temporaries when its children are all directories (§8.1 now quotes the bound, and §17.8 records the
  cheaper frame that would buy it back, unbuilt).

## 20. What shipped

Six commits, each gated by `cargo xtask ci` (and each reviewed against its own diff before the next):

| Commit | §16 step | What went in |
|---|---|---|
| `4e74ffd` | - | this document |
| `25c41e0` | 1-2 | `store/sizes.rs` (the `redb` seam, `SizeKey`, `SizeRecord`), `services/sizes.rs` (mirror, ring, worker), the four `Limits` fields, `redb` in the workspace and in `cross_target::PLATFORM_DEPS` |
| `1c1c2e6` | 3 | `SizeService` is the engine's only size cache; the page build resolves `files_count`; the pane reads `Tab.sizes`; the per-frame engine call is gone |
| `57f0366` | 5 | the `Session::note_index`/`note_index_all` funnel, `claim_mutating` before the change, `note_self_write` for the app's own writes, §9.5's denials |
| `633a6e5` | 4 | the `SizeFrame` walk, the descendant fan-out, the prune, `F_SUBTREE_KNOWN`/`F_PARTIAL`/`F_FROM_CACHE`, `DirSizeOpts::prune` |
| `e81b9e1` | 6 | the hold, `Command::FolderSize`, the menu row, the ring, egui's click-dead-zone debt |
| `ec420d8` | 7, 9 | Properties' `calculating…`/`Recalculate`, the §12 facades, `contract_sizes.rs` |
| `9d07ec4` | review | §10.7's re-ask, `largest`'s key merge, the chip menu's arm, the debt for a file row and the background band |

Deviations from §16, all reviewed:

1. **Steps 4 and 5 swapped** (see the rev-2.2 note above), so invalidation preceded the fan-out; a fan-out whose rows nothing deleted would have made legacy's permanent-wrong-number durable on purpose.
2. `dir_size` stayed one function taking `DirSizeOpts` instead of growing a `dir_size_cached` twin; `prune: false` (§8.7) is the knob that makes the cache-disabled walk exist.
3. The hold's state lives on `state::Pane` and its clock is egui's (`§11.1`), not `PaneModel` + `Instant`.
4. No `JobKind` wraps `largest`/`prune_before` (§13), because nothing in the shell asks for them yet.
5. The fan-out is measured, not asserted: 20 721 directories cold in 72 ms, the same tree warm in 73 µs over **one** `read_dir` (`tests/perf_size_walk.rs`, printing rather than timing-asserting).
6. Three of the review's probes found real defects that are now pinned by tests rather than prose: an insert-only `Tab.sizes` (§10.7), a `largest` that merged without key identity, and a `Folder size` row the dispatcher refused with a toast. The last one is why the chip-menu case in `tests/menus.rs` clicks the row instead of listing labels.
7. `docs/contracts.md` gained ledger rows 16-17 (the prune, the invalidation) and a paragraph under §*`/api/dir/size`*; §*SQLite storage* now says plainly that `folder_sizes` is created for schema parity and never written.

Still open, in order of likely need: archive-member sizes (§17.2, which needs an `ar:` write path, since only `DirService` records rows today), `DirChanged::Modified` from the watcher (§17.5, the one step that would shrink §2's external-write hole), and a Settings panel for the cache (§17.4). The Size Tree that opened this queue is built — `docs/size-tree-design.md`.

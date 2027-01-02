# Size Tree view mode — design (rev 2.2)

Status: **implemented**. All five §15 steps shipped; §16 carries the build-time corrections, the
rev-2.1 review log (three blockers and six follow-ups from an adversarial read of the shipped code)
and the rev-2.2 frame-cost round (the B1 and B5 findings, the keyboard-path fix F2, and the
doc/truthfulness round F5/F10/F11/F12), and where the shipped code differs from rev 1's prose the
sections say so in place. This is the first
zen-man-rs-exclusive feature with no Go counterpart at all (not a port, not a deviation from a port), so
`xtask parity` has nothing to compare it against and `docs/contracts.md` carries one
`deviated (added view)` ledger row (18) for the new `Recursive listing` dropdown entry. It stands on
`docs/size-cache-design.md` §12, which exists precisely for this: `size_subtree`, `size_subtree_known`,
the batched resolve, the fan-out walk, and the invalidation rules were all shipped before it was.

## 1. Feature

A fifth entry in the pane's `Recursive listing` dropdown: **Size Tree**. It turns the pane into a `tree`
/ Dolphin-Details-style hierarchy — one row per file and directory, indented under its parent, each with a
fold triangle — where **every directory row carries its recursive size** and siblings are ordered
**biggest first**.

The purpose is disk-space maintenance (WinDirStat / SpaceSniffer / DaisyDisk / `ncdu` in the same
sentence): open a folder, and within one frame the thing eating the disk is the top row; expand it, and the
thing inside it that eats the disk is the top row. The goal is not browsing, it is finding what to delete.

1. The pane shows the tab's folder as a root row, then its children, indented.
2. A directory row shows its recursive total (`12.4 GiB (318 files)`) exactly like the size cache renders it
   elsewhere, and a **bar** behind the number whose width is its share of the nearest measured ancestor.
3. Siblings sort by those bytes, descending: a 9 GB folder sits above a 200 MB one, and a 4 GB *file* sits
   between them. This is the whole feature.
4. A row with children has a triangle. Clicking it folds/unfolds that node's subtree. Nothing else about
   the row changes — clicking the row still selects it, double-clicking still opens it in the pane.
5. Numbers come from the size cache (`sizes.redb`, `docs/size-cache-design.md`), so a folder measured in a
   previous run is measured now with no disk read, and a folder measured here stays measured.
6. Deleting something inside the tree takes the number off every ancestor row (the cache's §9.2 rule) and
   the mode re-measures what it lost, so the picture is the disk's, not the picture the disk was.

Out of scope for this document, in §17.

## 2. What "correct" means here

The cache's rule (§2 of the size-cache design) is inherited wholesale: **a row painted is a row the engine
believes**, and a stale number is never painted. This mode adds one obligation of its own:

> A Size Tree tab that has no reason to doubt the cache shows numbers. A Size Tree tab whose numbers were
> just deleted gets them back without the user asking.

which means the mode *starts walks* on its own, unlike every other view mode. §8 owns the exact condition
and §8.4 owns the loop-proof. Nothing about the ordering may invent a size: a node with no row sorts last
and reads `--`, and its children's shares are taken against the nearest ancestor that does have a row.

Rev 1 phrased the delete half as "the number goes to `--` and then comes back", and that promise is
**false as shipped**, so it is withdrawn here rather than kept as decoration. Invalidation is
synchronous in the size-cache mirror, but a tab's copy of the numbers (`Tab::sizes`) is re-asked only
when the *coalesced* `DirChanged` arrives (50 ms, `limits::PROGRESS_THROTTLE`,
`services/dirs.rs:601`), and the §8.4 gate re-asks the moment `size_subtree_known` reads false off the
mirror — so on a small tree the fresh walk lands *inside* the coalescing window and the row goes
old-total → new-total without ever painting `--`. The blank window is real, just not observable at
fixture scale (it is observable in the latched case, pinned by
`zenman-ui/tests/size_tree.rs::a_delete_under_a_latched_tree_gets_the_numbers_back`). The guarantee is
therefore "a painted number is a believed number", not "you will see `--`". §8.5 says the same thing
from the walk's side.

## 3. Decision D1 — rows come from **per-node plain listings**, not from one recursive walk

Two candidate sources for the rows, both already implemented:

| | A: one `Mixed` recursive walk (`Grouped`'s source) | B: one plain listing per opened node (chosen) |
|---|---|---|
| rows for the whole tree | one walk, `Limits::flat_walk_cap` = 10 000 rows, hard page ceiling `MAX_PAGE_SIZE` = 1 000 | `read_dir` per node, each page ≤ 1 000 with a named "more" row |
| cost of opening one node | already paid by the shared walk | one `readdir`, i.e. **exactly what opening that folder in a tab costs today** |
| is the answer complete? | **no, and silently so**: a node's children may be in page 3 of 10 and the page loaded is 1 | yes, per node, and the one case where it is not (a node with > 1 000 children) is **visible** |
| does a fold triangle mean "has children" | only for loaded rows | yes, once listed; unknown before that (see D3) |
| page-cache reuse | a distinct `DirCacheKey` (re-walks the tree per appended page) | the same key `This folder` uses for that directory, engine-TTL-cached |
| engine work on a 20-deep expansion | one walk of the whole tree, re-walked per page append | 20 `readdir`s, each cached |

The decisive column is completeness. A tree whose node shows no triangle because its children were not in
the loaded page is a broken control, and a size-sorted view whose top-1 000 rows are an *alphabetical*
prefix of the tree is worse than useless for §1's purpose. B is also cheaper: the rows are read once per
visible node instead of once per page per whole-tree walk, and it costs nothing to switch into the mode,
because the root node's listing **is** the tab's existing page.

So: `FlatMode::SizeTree::to_core() == dirs::FlatMode::Off`, `is_flat() == false`, and the mode reads like a
sequence of ordinary folder listings — one per opened node — stitched into a tree by the shell.

## 4. Decision D2 — `FlatMode::SizeTree` is a *view* mode, not a *flat* mode

* `to_core()` → `dirs::FlatMode::Off` (§3), so the tab's own page is the root's children and shares the
  cache entry with `This folder`.
* `is_flat()` → `false`. The predicate means "the rows are recursive" everywhere it is used
  (`columns_of`, the rel-path column, `list_at`'s request); a Size Tree row is not recursive and carries no
  useful `rel_path` from the engine.
* `to_view()` → `ViewMode::List`, deliberately **not** `ViewMode::Flat`. `header.rs`'s session restore maps
  `ViewMode::Flat` back to `Mixed`, and a saved Size Tree tab must not come back as a whole-tree recursive
  walk. It comes back as a plain listing of the same folder: the same rows, no surprise IO. The mode itself
  is not restored (§17.1).
* `label()` → `"size tree"`, `rows()` gains `("Size Tree", "Sizes every folder, biggest first")`. The array
  length is part of the type (`[(Self, &str, &str); 4]`), so `nav_bar::flat_rows` and its overflow twin pick
  the fifth row up with no other change.

## 5. Decision D3 — identity: the node key is `Tab::row_key`, so the fold key is a directory's rel path

`Tab::row_key(entry)` is `rel_path` when there is one and `name` otherwise (`Tab::row_key`,
`state.rs`), and it is
already the currency of `Selection`, rename, the size hold, and drag (§10 of the size-cache design). The
tree keeps that fact true instead of adding a second key space:

1. A node's **key** is its listing-relative path in the *tab's* coordinates: root children key as their
   name (the engine leaves `rel_path` empty for a plain listing, so `row_key` already answers the name), a
   deeper row keys as `parent/…/name`. `Tab::row_fs`/`row_abs` therefore resolve a deep row to the right path
   with **no** new code, because they go through `join_rel(rel)` on the same `tab.path`.
2. When a node's children are fetched the engine's `FileEntry`s are rewritten in place:
   `rel_path = key_of_child`. That single rewrite buys `row_key`, `row_fs`, `row_abs`, `prune_selection`,
   `Folder size` on a deep row, and the row's tooltip, all unchanged.
3. A **fold** key is a directory node's key. `""` is the tab's root (the root row can fold itself away,
   which is the "collapse all" gesture). Fold state lives in `Tab::tree.collapsed`, not in
   `Tab::collapsed_groups`: that field's keys are `group_of()`'s one-level parent paths and the two modes
   mean different things by the same spelling.
4. `has_children(dir)` for a **fetched node** = "listed and non-empty", `true` when the node has never
   been listed. A triangle on an empty folder that reveals nothing after one click is honest; a folder
   that shows no triangle and cannot be opened by the tree is not. A never-listed directory answers
   `has_children` = `true` and `folded` = `true`: the unknown is *whether there is more to see*, not
   whether children are on screen now, and none are, so its triangle points `▶` until the click that
   fetches. The **root row is the exception**: it
   is the one node whose listing is always in hand (`Tab::entries` — §3's own economy), so it knows the
   answer either way and paints the triangle from `!entries.is_empty() || has_more` (`panels/size_tree.rs`,
   `root_row`). A triangle on a known-empty root would be the one version of this rule that is a lie,
   and that is why the shipped predicate is not rev 1's sentence applied uniformly.

## 6. Decision D4 — one `Tab::tree`, and every row the tab can *name* is a row the shell can *act on*

```rust
// crates/zenman-ui/src/state.rs
pub struct SizeTree {
    /// Every opened node's children, keyed by the node's key (never `""`: the root's children are
    /// `Tab::entries` and are not copied here).
    kids: BTreeMap<String, TreeKids>,
    /// Folded nodes, by directory key; `""` folds the root row's subtree.
    collapsed: BTreeSet<String>,
    /// The cached visual order (§7). Rebuilt when `dirty`, read by every painter.
    rows: Vec<TreeRow>,
    /// `true` when `rows` no longer describes the tree.
    dirty: bool,
    /// The last root walk ended without a row to show (§8.4's loop-proof).
    walk_failed: bool,
}
pub struct TreeKids {
    entries: Arc<Vec<FileEntry>>,  // rel_path already rewritten to tab coordinates (§5.2)
    total: usize,                  // the node's child count, from the page
    next: Option<Cursor>,          // the engine's next-page cursor, `None` when fully loaded
}
pub struct TreeRow {
    key: String, name: String, parent: usize /* index into rows? no: index into RowOrder's arena list */,
    depth: u32, is_dir: bool, folded: bool, has_children: bool, is_more: bool,
    bytes: Option<u64>,   // dir: the cached total; file: lstat size. None => `--`
    share: f32,           // bytes / nearest measured ancestor's bytes, 0.0 when either is unknown
    partial: bool,        // the dir total is a lower bound (F_PARTIAL)
}
```

Shipped shape, two deltas from the sketch (both argued where they live): the painted fields (`kids`,
`collapsed`, `rows`, plus the tree's own `sort`, §9) live behind one `Arc<TreeShared>` (§7), each node's
listing is an `Arc<TreeKids>` so an append copies one listing and not the map, and `TreeRow::parent` is
the parent's **key**, not an index — the row array is rebuilt wholesale on every stamp, so an index
would be a number that changes meaning under the frame that holds it.

The one rule the rest of the shell must keep is in the heading: **a row the tree shows is a row the tab can
name**. Everything that acts on a selection goes through `tab.entries.entries` today
(`ZenApp::selection_fs`, `ZenApp::selection_abs` and `ZenApp::single_selected_key` in `app.rs`,
`Tab::selected_names` and `Tab::prune_selection` in `state.rs`), so a deep tree row living outside `entries`
would be selectable but not deletable — the exact opposite of §1. The fix is one method and five call sites:

```rust
impl Tab {
    /// Every row the tab can name: the page's, then every opened node's children.
    pub fn all_rows(&self) -> impl Iterator<Item = &FileEntry>;
    /// The row a key names — the page first, then the node the key's parent prefix points at.
    pub fn row_by_key(&self, key: &str) -> Option<&FileEntry>;
}
```

`all_rows` chains `entries` with `tree.kids.values().flat_map(…)`; parents come before children, which is
the order a paste wants anyway. Commands that address a row by **listing index** (`PaneCommand::Open`,
`Context`, `BeginDrag`, `DropInto`, `CommitRename`) do not reach the tree's rows, so the tree emits the
**key-carrying** twin of each (`OpenKey { key }`, `ContextKey { key, at }`, …) and `run_command` resolves
them through `row_by_key` and then runs the same body the index form runs. `RowEvent::Select` keeps its
visual index: `Selection` is already keyed by `row_key` through `RowOrder::key_at`.

## 7. Decision D5 — the order is computed on a stamp, never per frame

`RowOrder::build` runs **every frame** — twice in `file_pane.rs` (`show` and `list`) and once in
the status-bar read in `app.rs` — and `group_index` gets away with allocating a String per header
because a page has at most 1 000 rows and few groups. A fully expanded tree of a real folder is
thousands of rows, and building it means: one size lookup and one `AbsPath` per directory row, a
sort per parent, and a DFS. That is refresh-time work, not paint-time work.

So the order is a **cached `Vec<TreeRow>` on the tab**, rebuilt by `ZenApp::tick_size_trees()` —
right after `refresh_stale_sizes`, which is the pass that already owns "the engine's answers changed" — and
invalidated by the writes that change it. Rev 2 counted **"six things"**, which was a count of the
*causes* and not of the code: what actually stamps is the list below, and a root re-list that drops
an opened node (`Tab::forget_gone_root_children`, §15 step 5's root half) is the *`kids` delete* row
of this table rather than a seventh cause — which is the distinction that let the root's re-list
through without a stamp at all:

| stamp | written by |
|---|---|
| the root's children were swapped | `Tab::set_page` (which also calls `forget_gone_root_children`) |
| the root's children grew | `Tab::append_page` |
| a node's listing arrived, grew, or **went away** | `SizeTree::note_kids` / `append_kids` / `forget_listed` / `forget_gone_children` / `forget_gone_root_children` |
| a fold moved | `SizeTree::set_folded` / `toggle` / `fold_all` / `unfold_all` |
| a number changed | `Tab::note_sizes_changed` (the one writer is `ZenApp::resolve_tab_sizes`) |
| the order changed | `SizeTree::set_sort` (the header click) and `Tab::resort` |
| the root, or the mode, changed | `SizeTree::reset`, from `Tab::navigate_to`, from `SetFlat`, and from the history buttons (`app.rs`'s `Back`/`Forward` arm and `jobs_ui`'s path-adoption site — §12) |

Painting then reads `tab.tree.rows` and allocates nothing, and the sharing model that makes that
true is **one `Arc<TreeShared>` handle cloned per frame** — `kids`, `collapsed`, `rows`, the tree's
own `sort` (§9) and, since rev 2.2, the **frame order** itself all live inside it, and *every*
mutation goes through `Arc::make_mut`, so a toggle or a `note_kids` copies the state once, at the
moment it changes, and never per frame. Rev 1 said "one `Arc<Vec<FileEntry>>` handle per node that
owns a visible row"; that shape was not built — counting the nodes that own a row is still
per-frame work of exactly the kind this section forbids — and the frame instead clones the one
handle (`SizeTree::shared`, `state.rs`).

The rev-2.1 review found the promise still leaking at one seam: `RowOrder::build` answered a Tree
tab by collecting its **own** `Vec<VisualRow>` — one ~32-byte `Node` slot per tree row, three times
a frame, ~1.9 MB of fresh allocation per frame on a 20 000-row expanded tree. The fix moved the
visual order onto the stamp with the rows it belongs to: `TreeShared::order` is a `Vec<u32>`
(`order[i]` is the `TreeRow` visual row `i` shows) written by `SizeTree::set_rows` beside `rows`,
and a Tree `RowOrder` is now literally one `Arc` clone plus a length — `len()` is
`tree.order.len()`, and `get`/`entry_at`/`key_at` borrow `shared.order[ix]` into `shared.rows[..]`
instead of a frame-local Vec. `Grouped` keeps its own `Vec<VisualRow>` (a header per run, bounded
by the page) and `Plain` never had one. The invariant is pinned by
`a_tree_frame_borrows_the_cached_order_and_builds_no_rows_vec` (`file_pane.rs`), which builds the
frame's `RowOrder` over a populated tree and asserts the `rows` Vec came out **empty** while
every accessor still answers — a test that can fail, unlike rev 2.1's `size_of` comparison — and
the whole frame by `perf_frame`'s `the_size_tree_meets_the_same_budget` case (§14).

One path does not ride the logic pass: `handle_keys` runs *before* `tick_size_trees`, so the
cursor helpers call `Tab::tree_rows_ready` (F2) to take the same rebuild **defensively** before
they read rows. The logic pass still owns the paint rebuild; the key path's call is a bool read on
every ordinary keypress and a rebuild only when the stamp says the tree moved — so a key pressed
in the pass after a synchronous page swap can no longer hand `Selection` a key of the page that is
gone (pinned by `a_key_after_a_synchronous_page_swap_selects_a_row_the_tab_has`).

Rebuild cost, stated so it can be checked: O(rows + Σ sort(n_children)). For 10 000 rows that is a few
hundred µs, paid when something changed, not 60 times a second. Frame cost, stated the same way:
one `Arc` clone and no allocation, for any row count.

## 8. Decision D6 — one root walk sizes the whole tree

The rows are cheap (§3); the *numbers* are the expensive part, and they must not be asked per node:

1. **`dir_size(tab_root)` once.** The fan-out walk (§8 of the size-cache design) writes a row for *every*
   descendant directory, so one measurement of the root sizes every folder in the pane, pruned on whatever
   the cache already believes. Measured there: 20 721 directories cold in 72 ms, warm in 73 µs over one
   `read_dir`.

   **What entering the mode starts, said plainly:** that one call is the size-cache design's §8 walk,
   *uncapped* — `DirSizeOpts::default()` leaves `walk_cap: None`, the walk crosses mounts and counts
   hidden files exactly as the engine's other walks do, and there is no row limit anywhere on the path.
   Entering a Size Tree on a folder therefore means one full recursive read of that folder the first
   time, and the only way to stop it is the generic `Command::CancelJob` — the mode adds no control of
   its own. That is deliberate for a disk-space tool: the question §1 asks is *what is this folder
   actually eating*, and a capped, mount-filtered or hidden-file-skipped total is a different number
   than the one asked. The cost is paid once per folder because the walk prunes on cached children —
   the second entry is the 73 µs, not the 72 ms.
2. **`size_subtree_known(root)` is the "is the picture complete?" gate** — §12's third table row of the
   size-cache design, called for the first time: `known && root row present` (call it `satisfied`) ⇒ ask
   nothing. Anything else ⇒ ask, behind §8.4's latch. The question is asked **only on the frames whose
   answer is used** (rev 2.2's B1): a mirror hit is cheap, but a miss falls through to a store read
   transaction (`SizeService::lookup` → `read_many`, never memoised) and the root has no row for the
   whole window its own walk is in flight — so asking every frame was a `begin_read` per frame per
   shown tree tab. The gate's shape (`asking` / latch / `!archive` / `is_ready`) decides first, the
   store answers second; pinned by `a_walk_in_flight_asks_the_store_nothing_per_frame`.
3. **`Tab::sizes` stays the only size map.** `Tab::dir_rows()` gains the tree's directory rows **and the
   tab's own folder** — the root row's number is `dir_rows()`'s first entry, and without it the root
   would read `--` forever and the gate of §8.4 would loop until the latch closed (a build-time finding,
   §16). So `resolve_tab_sizes`, its refresh rule (§10.7) and its measured cost line all apply to a
   tree unchanged, and the paint pass still reads a map instead of asking the engine.
4. **The loop-proof.** What shipped is `ZenApp::tick_size_trees` (`app.rs:771`), on the logic pass right
   after `refresh_stale_sizes` (which owns `resolve_tab_sizes`). The auto-ask runs only when: the tab
   is a Size Tree with a host path, the tab is not an archive store (§1.8 of the other design: an
   archive row's `row_abs` is the
   container; and archives are refused the mode at all, §17.4), the size cache is ready (a still-opening
   cache answers every question "no", and latching on that would spend the tab's one ask on startup),
   no job for that root is already in `Tab::pending_size`, and `tree.walk_failed` is not latched. When
   the tab's own walk finishes (its job leaves `pending_size`), the pass latches it with the walk's
   *verdict*: `finish_root_walk(satisfied)` — satisfied ⇒ not latched, so a later delete can ask again;
   unsatisfied ⇒ latched. `Refresh`, re-entering the mode, and `Folder size` on the root unlatch.
   And now the part rev 1 could not see, which is why the written gate `!(known && measured)` **cannot
   be the loop-proof on its own**: any unreadable directory in the tree clears `F_SUBTREE_KNOWN` forever
   (`prune_child`'s `known &= row.has_flag(F_SUBTREE_KNOWN)`, `services/dirs.rs:1596` — an unreadable
   child never gets the flag, and the doubt propagates to every ancestor), so `satisfied` can *never*
   become true in a real tree. A plain latch on that gate therefore does one of two things: re-open
   whenever the numbers go missing and **loop** (a job every frame, which is the failure §8.4 exists
   to stop), or stay closed and **never re-measure after the first delete** (which breaks §2's
   obligation). The shipped answer separates the two questions — the latch refuses *re-asking the same
   unanswered question*, and a separate, decidable event re-arms it.
5. **Self-healing is a deletion-triggered re-arm, not a latch release.** It lives in `resolve_tab_sizes`
   (`app.rs:659-741`): the refresh pass snapshots the keys the tab held, re-asks the engine, and
   re-arms the tree (`tab.tree.allow_remeasure()`) **only when the engine DELETED a number the tab was
   painting** — a key the map held that the batch no longer answers is the size cache's own report that
   something under the tree was deleted (§9.2's rule takes the subject and every ancestor row with it).
   An *arrival* never re-arms: a landing walk only ever adds keys, so the re-arm cannot fire on the
   pass its own re-armed walk triggers — one deletion, one walk, and the latch re-closes behind it.
   The re-armed walk is pruned: only the changed chain is re-read, siblings are credited from their
   rows. What the user sees is §2's corrected promise: the row may go old-total → new-total without
   ever painting `--`, because the mirror's invalidation is synchronous but the tab's re-ask waits on
   the coalesced `DirChanged` (50 ms) while the gate re-asks the moment `size_subtree_known` reads
   false — and on a small tree the fresh walk lands inside that window. The blank window is real; in
   the latched case (an unreadable directory, so `satisfied` unreachable) the test
   `a_delete_under_a_latched_tree_gets_the_numbers_back` (`tests/size_tree.rs`) watches it frame by
   frame and pins all three obligations: the number goes off the map, exactly one new walk starts, and
   it comes back without the user asking.

### 8.5 Deletion credits and fresh-on-entry rescan (rev 2.3)

Item 5's re-arm costs a prune walk per delete — fine for a stray delete, unacceptable for the
 cleanup workflow this mode exists for, where the user deletes one big row after another. Rev 2.3
 splits the two cases:

* **A delete issued from a Size Tree tab with known totals is credited, not invalidated.**
  `delete_req` (`app.rs`) fills `DeleteReq::size_credits` (dir totals from `Tab::sizes`, file
  `st_size` from the entry) and drops the subject keys from the tab's size map at click; the job
  routes through `Session::note_search_all` (search index only) plus
  `Session::dir_size_delta_removed` → `SizeService::note_removals_credited`
  (`services/sizes.rs`): under one lock, claim the subjects (F2), read every subject's totals
  *before* removing anything, subtract them (saturating) from each **strict-ancestor mirror row**
  that has one — keeping `F_SUBTREE_KNOWN`/`F_PARTIAL`, adding `F_FROM_CACHE`, stamping
  `walked_at = now` — and remove only the subject rows (dirs with their subtree range). Nesting
  subjects keep the outermost only, in any input order. A subject with no known total falls back
  to the §9.2 triple *after* all credits, per-key removes winning the merged batch. The rewrite
  and the deletes leave as one `SizeMsg::Credit` → one `write_batch` transaction (`Immediate`),
  never split. The gate stays shut: `walks()` does not move on a credited delete
  (`a_delete_under_a_measured_tree_gets_the_new_number_back`, `a_delta_delete_never_rearms_the_gate`).
* **The cache is trusted until the next *fresh* Size Tree entry.** Switching a tab into the mode
  (`SetFlat`) or duplicating a Size Tree tab marks `SizeTree::needs_rescan`; `tick_size_trees`
  consumes it with `measure_size_fresh` → `Session::size_reset` + `Session::dir_size_remeasure`
  (the two steps `dir_size_fresh` runs in sequence: forget root+subtree+ancestors, walk
  `prune: false`) — one full rescan per entry reseeds whatever external changes the credited
  cache never saw. No TTL, watcher stays off; staleness between entries is the accepted trade.
* **Everything else keeps the old shape**: plain-list/archive/other-mode deletes, quick-find
  `DeleteFound`, paste/rename/undo invalidation, and Properties' `Recalculate` all ride the §9.1
  funnel and item 5's re-arm exactly as before.
6. While a walk runs the rows show what is already known and `--` for the rest; the pane paints one notice
   line (`measuring sizes…`, `measuring_note`, `file_pane.rs:2087`) in the banner's style so a slow disk is
   explained rather than mysterious. No new progress widget: the job is tracked by `jobs_ui` like every
   other job.

## 9. Decision D7 — sorting is the shell's, by *effective* bytes, dirs and files together

`sort_by` (`zenman-core/src/services/sort.rs:60`) puts directories first and compares **base names**; that is
Go, and it stays untouched for every other mode. A Size Tree must not inherit it:

* the comparator is the tree's own, over `TreeRow.bytes`, and the order it describes lives on the tree:
  **`TreeShared::sort`**, defaulting to `Size` descending (`state.rs`). The tree deliberately never reads
  or writes `Tab::sort` — that field is what `list_at` sends to the engine, and an engine `Size` sort is
  one `lstat` per row for an order the shell recomputes on the stamp anyway (§3's rows are plain
  listings). So `SetFlat(SizeTree)` leaves `Tab::sort` alone (`app.rs:1290`, and `tree.reset()` starts
  the tree on its own biggest-first default): the listing the tab comes back to is still in the order
  the user left it;
* `SortColumn::Size` — the tree's default on entry, so the header arrow explains the order — sorts bytes
  descending, **directories and files in one queue**, unknown bytes treated as `0` so an unmeasured folder
  cannot outrank a measured one, ties by name ascending;
* `SortColumn::Name` / `Date` keep their familiar meaning over the same mixed queue, with directories first
  only under `Name`;
* `header_row`'s three sort buttons keep working: in a Size Tree tab `header_row` reads **the tree's**
  sort (and only there — every other mode reads `tab.sort`; the read is the `let sort = if …` at the
  top of `header_row`, `file_pane.rs`), a click in a Size
  Tree tab writes the tree's sort and stamps the rows dirty (`SizeTree::set_sort`), and no IO happens
  either way — the same "re-sort without a refetch" rule `Tab::resort` already implements.

## 10. Decision D8 — rendering: indent, triangle, bar

`RowColumns::TREE = RowColumns::new(3.0, 0.0, 1.6, 1.2)` — the rel-path column is **0** because indentation
says what it said, and `header_row` already skips painting that header when `columns.rel == 0.0`.

`entry_row::paint_tree_row(ui, hit, row: &TreeRow, cols, tokens)` shares the cell walk with
`paint_list_row` (extract the body into one private `paint_cells`; `paint_list_row` keeps its signature and
its callers, so `Grouped` and plain lists are untouched):

```
[◀─ depth × tokens.tree_indent ─▶][▶/▼][icon] name…………………… [ ▮▮▮▮▮▯▯▯ 12.4 GiB (318 files) ] [date]
                                 twisty        indent grows inside the name cell
```

* the triangle is the **only** control that folds, it owns `tokens.tree_twisty_width` px at the node's own indent
  level, and it is a real hit target — but **not a widget**: the shipped code deliberately does the
  opposite of rev 1's "`ui.interact`ed before the row's own click". The row owns the one `ui` response,
  and the fold is decoded by *position*: a press belongs to the triangle when it started inside
  `entry_row::twisty_rect(row, depth)` — the very rect `paint_twisty` painted the glyph into — **and**
  the row's `has_children` says a triangle was painted there at all (F3: the hit test asks the
  painter's question, so the `tree_twisty_width` strip of a file row or a listed-empty folder belongs
  to the *row*, not to a fold that folds nothing). A press in a marked slot answers
  `RowEvent::NodeToggle` and nothing else — no select, no open, no drag — and the toggle stays "pure
  view state, applied in `apply_events`, no command", which is the half of the group-header analogy
  that survived.
* the bar is painted **behind** the right-aligned size text across `share * cell.width()` of the size cell,
  in `tokens.tree_bar` over `tokens.tree_bar_bg`; a `partial` total gets the same `~`-prefixed text the
  properties card uses for a lower bound, so a `--`-free screen is never a lie.
* every measurement (`tree_indent`, `tree_twisty_width`, `tree_bar_*`) is a `Tokens` field in **both** palettes:
  the xtask source guards reject a bare colour or sub-`MIN_MEASUREMENT` literal outside `theme.rs`.
* the row's a11y node stays one-per-row, labelled with the name, as `paint_row` does today.

Keyboard: `Command::FoldNode` / `Command::UnfoldNode` on `ArrowLeft` / `ArrowRight`, unbound in Go (nothing in
this repo names either arrow today), and no-ops outside a Size Tree tab. Left folds the node or, when it is
folded, moves the cursor to its parent; Right unfolds or descends into the first child — the Dolphin pair,
because the mouse target is 16 px and the point of the mode is *many* folds.

## 11. Decision D9 — paging, per node, said out loud

`MAX_PAGE_SIZE` is a hard 1 000 (`limits.rs:22`) and `Limits::page_size` clamps any request into it, so both
the root's children and a node's children can be incomplete. The root's case is already Go's: `Tab::has_more`
and the `! Loading limited to N items…` banner with its two buttons stay exactly as they are and drive the
root's list. A **node's** case gets its own honest row: when the node whose listing this is has a `next`
cursor, the tree paints one non-selectable `… and N more items in <name>` row under its last loaded child
(the tail of `emit`, `panels/size_tree.rs`; the **root is excluded** — `(!parent.is_empty()) && kids.next.is_some()` —
because its truncation is Go's banner's job, and two controls for one folder would be two answers to one
question); clicking it fetches that node's next page (`Session::page_dir`, non-flat ⇒ `Receipt::Done`,
synchronous — the same call a tab change makes) and appends to `TreeKids` (`ZenApp::load_more_node`,
`app.rs:1045`). The row's count keeps the user told even before they click — `remaining` is computed on the
stamp and rides the row as data, and the label says `… and more in <name>` when the cursor promises more
but `total` cannot say how much. The row is **not a row** in every sense that matters: its key is the
node's key plus `MORE_KEY_SUFFIX = "\0more"` (`panels/size_tree.rs:473`) — a name no path validator can
produce, because `validate_single_name` (`path.rs:338`) refuses a `NUL`, so the join cannot collide with a
real entry — which is how `RowOrder::key_at`, `move_cursor`, and `entry_at` all answer "not a row" for it
and keep it out of the selection and the keyboard cursor. A node whose own children are the reason a hog
is hidden is a bug the mode must not have, which is why the row is a row and not a silent truncation.

One gap in that promise, said here so it is not rediscovered (rev 2.2's F11): `emit` writes a node's
`… and N more` row only **while descending into that node**, so a node whose *own* row vanished — an
orphan whose children §5's rule re-attached one level up — can never be finished from the tree: the
re-attached rows show its listing's loaded page, and the truncation the `next` cursor names has no row
of its own until the vanished parent's row comes back (a re-list that restores it, or loading the rest
through the node's own folder). The count is never *wrong*, just unspoken; a fix would have to hang a
more-row off the nearest surviving ancestor, which says "…and N more in <name>" under a row that is
not `<name>` — the label would lie about the indent to buy back the count. Left as a follow-up.

## 12. Interaction summary

| Input | Result |
|---|---|
| click a row | select it (as today; `Selection` is key-based) |
| double-click / `Enter` a directory row | open it as the pane's folder (as today; the tree resets and re-measures the new root) |
| click the triangle | fold/unfold that node; nothing else |
| `ArrowLeft` / `ArrowRight` | fold / unfold (or step to parent / first child). `ArrowLeft` on a **never-listed** directory steps to its parent and fetches nothing — such a node already paints `▶` (§5.4's "unknown" buys a triangle, not a subtree), so there is nothing to fold, and a fetch is `ArrowRight`'s job alone (`ZenApp::fold_cursor`) |
| `Ctrl+Del`, `C`, `X`, `V`, `F2`, right-click | work on deep rows: keys resolve through `row_by_key`, paths through `all_rows` (§6) |
| hold right-click 1.5 s on a directory row | the existing `Folder size` gesture, on a deep row too (the fresh route, `measure_size_fresh`, is keyed by `row_key`, which a deep row has) |
| a right-press released between egui's click window and the 1.5 s timer | the hold debt is paid as a menu — and in a Size Tree it answers the **key-carrying** `ContextKey`, resolved against the painted order, so a deep row gets its menu too (`file_pane.rs:1253`) |
| `Recursive listing ▸ *` | leave the mode: the tree's state is dropped with the mode (`SetFlat` clears it, as it clears `collapsed_groups` today) |
| `Refresh` | re-list the root, drop `kids`, keep `collapsed`, clear `walk_failed`, re-ask |

## 13. What each file gained

The design-time table, corrected to what shipped (the names below are the code's own):

| File | Change |
|---|---|
| `crates/zenman-ui/src/state.rs` | `FlatMode::SizeTree` + `to_core`/`to_view`/`label`/`rows`; `SizeTree`, `TreeShared`, `TreeKids`, `TreeRow`, `TreeSrc`; `Tab::tree`; `all_rows`, `row_by_key`, `Tab::forget_gone_root_children`; `dir_rows()` union **plus the tab's own folder**; `Tab::sizes_partial` (`state.rs:1089`, the `~` flag map, invariant `sizes_partial ⊆ sizes.keys()`, its one writer `resolve_tab_sizes`); the `dirty` stamps (the table in §7); `SizeTree::set_sort`/`toggle`/`set_folded`/`note_kids`/`append_kids`/`forget_listed`/`forget_gone_children`/`forget_gone_root_children`/`node_key_for`/`allow_remeasure`/`finish_root_walk`; `AppModel::mark_tree_stale` (`state.rs:3030`) / `take_tree_stale` (`state.rs:3035`) — the queue a `DirChanged` fills for opened nodes |
| `crates/zenman-ui/src/panels/size_tree.rs` | **new** — `build(&Tab) -> Vec<TreeRow>` (index children, sort each parent, DFS emit, shares), `refresh(&mut Tab)` (the stamp), `parent_of`, the `more_row`, unit tests |
| `crates/zenman-ui/src/panels/file_pane.rs` | `columns_of` + `RowColumns::TREE`, `RowOrder`'s third order kind (`OrderKind::Tree`, reading `TreeShared::order` since rev 2.2 — rev 2.1 shipped it as a per-frame `VisualRow::Node` Vec) and its `entry_at`/`key_at`/`entry_ix`/`selected_items` paths, `paint_row`'s node arm, the `…and N more` row, the `measuring sizes…` notice (`measuring_note`, `file_pane.rs:2092`), the key-addressed twins on both sides — `RowEvent::{NodeToggle, LoadMoreNode, ActivateKey, ContextKey, DndGrabKey}` and `PaneCommand::{FoldNode, LoadMoreNode, OpenKey, ContextKey, BeginDragKey, DropIntoKey, BeginRenameKey, CommitRenameKey}` — and the hold-debt release answering `ContextKey` for a deep row; also `row_event`'s visual-vs-listing index split (§16's Grouped defect) |
| `crates/zenman-ui/src/widgets/entry_row.rs` | private `paint_cells` extraction, `paint_tree_row`, the size cell, the triangle hit target, the share bar |
| `crates/zenman-ui/src/app.rs` | `tick_size_trees` (`app.rs:771`, the §8.4 gate), the deletion-triggered re-arm inside `resolve_tab_sizes` (`app.rs:659`), `open_node` (`app.rs:865`) / `refetch_node` (`app.rs:949`) / `node_request` (`app.rs:1087`) / `load_more_node` (`app.rs:1045`), `refresh_stale_tree_nodes` (`app.rs:1001`, the drained §15-step-5 queue), `fold_cursor` (`app.rs:5721`) with `cursor_to_row`/`move_cursor_to_key` behind it, the `selection_*` switch to `all_rows`, `SetFlat(SizeTree)` refusing archives and clearing the tree (it leaves `Tab::sort` alone — §9) |
| `crates/zenman-ui/src/jobs_ui.rs` | the `DirChanged` route calls `model.mark_tree_stale(&abs)` for host paths, beside the existing `mark_stale`/`mark_sizes_stale` |
| `crates/zenman-ui/src/panels/nav_bar.rs` | nothing (the `rows()` table drives it) |
| `crates/zenman-core/src/session.rs` | `dir_size_records(&[&AbsPath]) -> Vec<Option<SizeRecord>>` (`session.rs:1459`) — the flag-carrying batch §10's `~` needs; `dir_sizes` is now its `SizeRecord::sizes` projection, so the two cannot disagree about which row they came from. No `page_dir_node`: `page_dir` with a non-flat `ListDir` answers synchronously, which made the extra seam unnecessary |
| `crates/zenman-ui/src/theme.rs` | `tree_indent`, `tree_twisty_width` (the design called it `tree_twisty`), `tree_bar`, `tree_bar_bg`; no `tree_more_text` — the banner colours read |
| `docs/contracts.md` | one `deviated (added view)` row (18) |
| `PROJECT_OVERVIEW.md`, `PROJECT_OVERVIEW.crates-zenman-core.md` | Read Triggers row + the new file in the scope map |

## 14. Tests

What exists, named so a reader can run it:

* `crates/zenman-ui/tests/size_tree.rs` — the mode's own kittest suite (the `folder_size.rs` harness
  idiom for pumping a walk). It covers §14's rev-1 list and then some: entering lists the children
  under the root row biggest first (`entering_the_size_tree_lists_the_children_under_a_root_row`); a
  directory with no cached size reads `--` **and** starts exactly one root walk, number landing without
  a re-list (`entering_the_mode_starts_exactly_one_root_walk_and_the_number_lands_without_a_relist`);
  triangles fold and unfold without moving the selection and a second fold costs the engine nothing
  (`a_second_fold_of_one_node_costs_the_engine_nothing` — the counted-`FsSource` no-re-`read_dir` case);
  the truncated node's `…and N more` row (`a_truncated_node_offers_its_rest_and_the_row_goes_when_it_is_loaded`);
  `ArrowLeft`/`ArrowRight` fold, unfold, descend, and answer nothing in a plain tab
  (`arrows_fold_unfold_descend_and_answer_nothing_in_a_plain_tab`, `the_arrow_cursor_steps_onto_rows_that_were_off_screen`);
  deep rows menu, copy, rename, and hold-measure (`right_clicking_a_deep_row_menus_that_row`,
  `a_deep_selection_copies_the_deep_path`, `a_hold_on_a_deep_folder_measures_that_folder`);
  the unreadable-directory `~` lower bound (`a_directory_the_engine_cannot_read_shows_a_tilde_and_a_lower_bound_total`);
  the loop-proof (`a_walk_that_cannot_finish_asks_once_and_a_refresh_asks_again`); archive refusal
  (`an_archive_tab_is_refused_the_mode_and_says_why` — §17.4, where rev 1 expected rows with `--`);
  and §15 step 5's whole promise — a deep delete takes its row out without a refold, an emptied node
  loses its triangle because the re-read said so, a paste into an open node lands its row, a change in
  a node nobody opened starts no listing. §2's corrected promise is pinned twice:
  `a_delete_under_a_latched_tree_gets_the_numbers_back` (the latched case, where the blank window is
  observable frame by frame) and `a_delete_under_a_measured_tree_gets_the_new_number_back`. The
  rev-2.2 round adds its own two: `a_walk_in_flight_asks_the_store_nothing_per_frame` (§8.2's B1 —
  ten logic passes with a root walk outstanding must open **zero** `sizes.redb` read transactions,
  counted through `SizeService::store_read_txns` on a session that actually opened the store) and
  `a_key_after_a_synchronous_page_swap_selects_a_row_the_tab_has` (F2 — the key path may not select
  a row the swapped-away page owned).
* `crates/zenman-ui/tests/file_pane.rs` — the Grouped-select case
  (`grouped_click_and_shift_range_select_the_rows_you_clicked`), which is §16's visual-vs-listing index
  defect pinned where it bit: a click and a shift-range in `Grouped` select the rows you clicked, not
  the rows a header count away from them.
* `crates/zenman-ui/src/panels/size_tree.rs` unit tests: `parent_of`, the sibling comparator's
  unknown-last and tie rules, share inheritance across an unmeasured parent, a child whose parent row
  was truncated out of the page (the orphan rule, §16), DFS order equality against a hand-written
  expectation, the more-row's trigger and key, and the root row's known-empty triangle answer (§5.4).
* `crates/zenman-ui/src/state.rs` unit tests: the mode table (`a_flat_mode_maps_to_the_engine_mode_that_walks_the_same_way`
  pins `SizeTree.to_core() == Off` and `to_view() == List`, §3/§4's two decisions) and the node-naming
  question `mark_tree_stale` asks (`a_change_deep_in_the_tree_names_the_node_whose_listing_it_touched`,
  `a_change_the_tree_has_no_node_for_names_no_node`); `a_tree_frame_borrows_the_cached_order_and_builds_no_rows_vec`
  in `file_pane.rs` pins §7's sharing invariant — it builds the frame's `RowOrder` over a populated
  tree and asserts the frame's own `rows` Vec is **empty** while `get`/`key_at` still answer through
  `TreeShared::order` (rev 2.2 replaced the falsifiable-by-construction
  `a_tree_frame_copies_a_slot_and_not_a_row_of_strings`, which compared two `size_of` constants).
* `crates/zenman-ui/tests/perf_frame.rs::the_size_tree_meets_the_same_budget` — rev 2.2's frame-cost
  gate: a wide **and** deep synthetic tree (the 10 000-row page plus opened nodes, ~33 000 visual
  rows), the mode entered, the root walk settled, and the median frame budgeted exactly like the
  listing and the grid cases. Measured on this checkout, same box, `run_ok` frames: **~405 µs**
  median before the B5 fix (three `Vec<VisualRow>` builds per frame) and **~337 µs** after (one
  `Arc` clone), the row count asserted ≥ 20 000 so the case cannot vacuously pass on an empty tree.
* `crates/zenman-core/tests/contract_sizes.rs::the_record_batch_keeps_the_flags_the_size_batch_projects_away`
  — `dir_size_records` keeps `F_PARTIAL`/`F_SUBTREE_KNOWN`, which is §10's `~` and §8.2's question
  (§16's last finding).
* `cargo xtask ci` green, including `perf_frame` — which since rev 2.2 actually contains the Size
  Tree case its name was credited with guarding the tree's frame cost by — and the
  `snapshots` artefact gate. No size-tree snapshot was added: the renderer would have needed a walked
  fixture in the picture, which is a new harness shape for one PNG.

Not tested, honestly: the `measuring sizes…` notice line's **height reservation** — the suite asserts
the label appears and disappears (`a_live_walk_paints_the_measuring_line_and_an_answered_one_does_not`),
not that the rows below it keep their rects while it does.

## 15. Steps

1. §13's `state.rs` changes + `panels/size_tree.rs` with its unit tests: the mode, the types, the order
   builder, the stamps. `cargo check -p zenman-ui --tests` and the new unit tests green; nothing renders yet.
2. The paint path: `RowColumns::TREE`, `RowOrder`'s node kind, `paint_cells`/`paint_tree_row`, indent,
   triangle + its hit target, the bar. A row list you can fold with the mouse, sizes still `--`.
3. The numbers: `dir_rows()` union (including the tab's own folder, §16), `tick_size_trees` — the gate
   and the latch in one pass, rev 1's `ensure_size_tree` half folded into it — the `measuring sizes…`
   notice, the tree's own sort default, `Refresh`/navigate resets.
4. The commands: `all_rows`/`row_by_key`, the key-carrying `PaneCommand`s, `selection_*`, delete/copy/rename
   on deep rows, the `…and N more` row, the arrow chords.
5. Tests (§14), then docs: this file's status, `docs/contracts.md`, both `PROJECT_OVERVIEW` files, and a
   line in `docs/size-cache-design.md` §17.1 saying the Size Tree is built and lives here now. Step 5's
   re-read is the one piece of the loop that is not a first read with a different name: a re-read
   *drops the opened children the fresh listing no longer names* (`SizeTree::forget_gone_children`,
   §16's orphan note) and prunes the selection against what landed — a vanished folder keeps its row
   under a truncation, and must not keep it after a deletion. Rev 2.1 found the two places the rule
   did not reach — the tab's **own** folder, which is a listing and not a `kids` key
   (`Tab::forget_gone_root_children`), and a tab that is not the shown one
   (`ZenApp::refresh_stale_tree_nodes` now visits every tab) — and both are in §16.

## 16. Review log

* Rev 1 — written from the Grouped-mode map (`RowOrder::build`, `group_index`, `columns_of`) and the shipped
  size-cache API surface (`size_subtree`, `size_subtree_known`, `dir_sizes`, `dir_size`, `Tab.sizes`). The
  two decisions most likely to be argued are D1 (per-node listings instead of the shared recursive walk —
  argued on completeness and on the alphabetical-prefix problem, §3) and D5 (a cached order rather than a
  per-frame one, argued on the codebase's own "nothing per frame" rule, §7).
* Rev 2 — implemented in §15's five steps. The build-time findings, each corrected in the section that
  owns it:
  * **`limit: 0` is not "the default".** `Limits::page_size` clamps any request into
    `[MIN_PAGE_SIZE, MAX_PAGE_SIZE]` (`limits.rs:274`, and `MIN_PAGE_SIZE = 1`), so a node opened with a
    `0` limit gets **one row**, not 200 — `node_request` passes the tab's own configured limit for
    exactly this reason.
  * **The tab's own folder was missing from `Tab::dir_rows()`.** The first cut unioned the page's and the
    opened nodes' directory rows and nothing else, so the root row could never resolve its own total:
    `measured` stayed false forever and the §8.4 gate would have re-asked until the latch closed — a
    walk-loop on every tree tab. The tab's host path is now `dir_rows()`'s first entry (`state.rs:1427`).
  * **The first triangle click on a never-listed node cannot be a literal toggle.** Such a node is
    painted `▶` and has no listing behind it (§5.4's "unknown" is not an answer to "is it folded"),
    so `toggle` would have *folded* a
    node with nothing to hide and the user's first click on every folder would have done nothing.
    `apply_events` asks `needs_children` instead and sends `FoldNode { expand: true }` — fetch first,
    fold second, children on screen next frame (`file_pane.rs:1963`).
  * **The orphan-attach rule, and the one case it must not cover.** A node whose parent row vanished
    from the painted order is attached to the **nearest surviving ancestor row** — right for a
    truncated page (the grandchildren are still on disk and still the point of the mode), and wrong
    for a deletion, which is why a *re*-read calls `SizeTree::forget_gone_children` (`state.rs:824`)
    to drop the opened children a complete re-read no longer names (`ZenApp::refetch_node`,
    `app.rs:949`). Without that the tree would keep painting a folder the disk no longer has, and
    §14's `an_emptied_node_loses_its_triangle_because_the_re_read_said_so` could not pass.
  * **A pre-existing `Grouped`-mode `Select` index defect, found by this feature and fixed.**
    `RowEvent::Select` carried the **listing** index while `apply_events` resolves selection through
    the **visual** `RowOrder::key_at` — the same number only in a plain list, so in `Grouped` every row
    below a header selected the row a header-count away from it (or a header, which answers no key and
    selected nothing). The tree rows already passed the visual index through `node_row_event`, which
    is what made the split visible. `Select` now carries the visual index; `Activate`/`Context`/
    `DndGrab` keep the listing index because `PaneCommand::Open{ix}` and friends address the page.
    Pinned by `tests/file_pane.rs::grouped_click_and_shift_range_select_the_rows_you_clicked`.
  * **`partial` needed `SizeRecord`, not `FileSizes`.** `dir_sizes` answers the `(bytes, files)` pair —
    the projection throws `F_PARTIAL` away, and §10's `~` is that flag — so the tree reads
    `Session::dir_size_records` (`session.rs:1459`) and `dir_sizes` is now its `SizeRecord::sizes`
    projection; `resolve_tab_sizes` fills `Tab::sizes_partial` from the same batch as `Tab::sizes`,
    which is what makes `sizes_partial ⊆ sizes.keys()` a structural fact instead of a maintenance rule.
    Pinned by `contract_sizes::the_record_batch_keeps_the_flags_the_size_batch_projects_away`.
  * **§2's "`--` then back" was unfalsifiable at fixture scale, and wrong.** The re-ask waits on the
    coalesced `DirChanged` while the gate re-asks off the mirror, so the fresh walk usually lands
    before the blank could be seen; the promise was rewritten (§2, §8.5) and the mechanism that
    actually survives an unreadable directory — the deletion-triggered re-arm, §8.4/§8.5 — replaced the
    latch release rev 1 assumed. `!(known && measured)` cannot be the loop-proof: any unreadable
    directory clears `F_SUBTREE_KNOWN` forever (`services/dirs.rs:1596`), so `satisfied` is unreachable
    in a real tree and a plain latch either loops or never re-measures.
  * **§7's sharing model changed shape** (one `Arc<TreeShared>` cloned per frame, not one `Arc` per
    row-owning node): counting the nodes that own rows is per-frame work of the kind §7 forbids, and
    the one-handle model copies state only at mutation time (`Arc::make_mut`). Pinned by
    `a_tree_frame_copies_a_slot_and_not_a_row_of_strings` (superseded in rev 2.2 — the rev-2.2
    round found the test as unfalsifiable as the claim it supposedly pinned; see below).
* **Adversarial code review of the shipped feature (rev 2 → rev 2.1)** — three correctness blockers
  and six follow-ups, all applied. The three blockers are the same mistake wearing three hats: the
  re-fetch rule of §15 step 5 was written for a **node**, and every path that re-reads something
  *other than a node* skipped it.
  * **B2 — the root's own re-list never got the "forget the children the listing lost" rule.**
    `kids` cannot hold `""` (§6), so `forget_gone_children("")` returns at once and a root re-list
    that dropped an **opened** folder left its children re-attached one level up — rows for files
    whose parent is gone, which `row_by_key` still resolved and `row_abs` still named.
    `Tab::forget_gone_root_children` is the same rule over `Tab::entries`, gated on the page being
    complete (`!has_more`, the `next == None` rule again), called from both doors a fresh root page
    comes through: `Tab::set_page` and `jobs_ui`'s `DirPageReady` swap. Pinned by
    `deleting_an_open_folder_takes_its_opened_children_off_the_tree`.
  * **B3 — Back / Forward changed the tab's folder without resetting the tree.** §12's reset lives in
    `Tab::navigate_to`, and the history buttons assign `tab.path` themselves. The stale keys are
    *spelled for the folder the tab left*, and §15 step 5's root rule can only drop the ones the new
    page proves are gone — a folder that exists in both roots keeps the wrong children. The reset
    now sits at every `tab.path` assignment outside `navigate_to` (three in the crate, all named).
    Pinned by `back_returns_the_folder_and_not_its_tree`.
  * **B4 — `tree_stale` was drained for the shown tab only.** `take_tree_stale` empties the queue for
    the whole app, and the pass then asked one tab per pane, so anything a background tab was
    showing kept its rows for a file the engine had already deleted. The pass now visits **every tab
    of every pane** (re-queueing the leftovers was rejected: a directory nobody has open would never
    leave the queue); the scan is a path compare and a map lookup per tab, and the IO is still one
    `readdir` per matching *opened node*, never per tab. Pinned by
    `a_change_under_a_background_size_tree_tab_still_gets_its_row_back`.
  * **F1 — `jobs_ui`'s page swap replaced `tab.entries` without stamping the tree.** Masked today
    only because the same branch sets `sizes_stale` and `resolve_tab_sizes` stamps at its end — which
    is a gate away, not a guarantee. It now stamps, and calls B2's root rule, like `set_page`.
  * **F3 — a 16 px dead strip at the indent of every childless row.** The hit test asked the twisty
    *rect*; `paint_twisty` asks `has_children`. They disagreed on every file row and every
    listed-empty folder, where the press was swallowed as a fold of a node that cannot fold. The
    test now asks the painter's question. Pinned by
    `a_press_in_an_unpainted_twisty_slot_selects_its_row`.
  * **F4 — `Selection::fold_right_click_key`'s doc said the opposite of its `bool`.** The behaviour
    was already `fold_right_click`'s (checked, and pinned by
    `the_keyed_right_click_follows_the_index_forms_rule_and_always_reports_applied`); the comment
    promised a `false` for a key that names nothing, which the method has no way to compute and does
    not return. Rewritten to say what the code does and why it differs from the index form.
  * **F8 — a negative `st_size` read two ways for one file.** `row_size` answered `None` (`--`) and
    `size_cell` answered `0`; the workspace's rule is `.max(0)` (properties, the archive readers, the
    clipboard), so the tree and the status bar now follow the listing. Pinned by
    `a_negative_wire_size_is_a_zero_byte_file_and_not_an_unknown`.
  * **F9 — `tree_size_cell`'s `files_count` half was only ever tested with `entry: None`** in
    `tests/size_tree.rs`, so neither the count nor the `-- (n files)` arm (`size-cache` §19 rev-2.2
    item 2) was pinned on the tree's own rows. `the_tree_size_cell_prints_the_file_count_the_entry_carries`.
  * **F7 — two tests poisoned their own fixture when they failed.** `fixture_base()` is persistent by
    design, so a `chmod 000` left behind by a failing run made the *next* run die in
    `create_dir_all` with a panic blaming the fixture builder. `common::FixtureMode` claims the mode
    (sweeping what an earlier run left) and gives it back on `Drop`, panic included; every `000` in
    this suite goes through it now.
* **Frame-cost review of the shipped feature (rev 2.1 → rev 2.2)** — two cost findings (B1, B5) and
  one keyboard-path correctness gap (F2) fixed, plus the doc/truthfulness round (F5, F10, F11,
  F12). Where the finding is a cost, the evidence is a number, said here so it stays checkable.
  * **B1 — the gate asked the store a question every frame.** `tick_size_trees` computed
    `size_subtree_known(root)` unconditionally, before the branches that consume it, and on a miss
    that question is a store read transaction (`SizeService::lookup` falls through to
    `reader.read_many`; a miss is never memoised) — so for the whole window a root walk is in
    flight (the root has no row until the fan-out's end), and for a latched tab whose root never
    gets one, it was one `begin_read` per logic pass per shown tree tab. The store question now
    comes *after* the cheap flags, on exactly the frames whose answer it uses (the branch-by-branch
    ordering argument sits in the pass's own comment; the `finish_root_walk(satisfied)`
    transition, the `is_ready` gate and the archive guard are unchanged). Measured: **10 store
    transactions over 10 frames** with a walk in flight before, **0** after. Pinned by
    `a_walk_in_flight_asks_the_store_nothing_per_frame`, which counts
    `SizeService::store_read_txns` — an *existing* counter, un-gated from `#[cfg(test)]` rather
    than a new one added for the test — over a session that opened a real `sizes.redb` (the
    regular `common::session` is memory-only, where the fall-through cannot happen and the
    assertion would be vacuous).
  * **B5 — the tree frame allocated three Vecs per frame against §7's "allocates nothing".**
    `RowOrder::build` collected one ~32-byte `VisualRow::Node` slot per cached tree row, three
    times a frame (twice in `file_pane.rs`, `show` and `list`, and once in the status-bar read in
    `app.rs`) — ~1.9 MB per frame on a 20 000-row expanded tree. The visual order now lives on the
    stamp as `TreeShared::order` (a `Vec<u32>` written by `SizeTree::set_rows` beside the `rows` it
    indexes; `VisualRow::Node` is gone), and a Tree `RowOrder` is one `Arc` clone: `len()` is
    `order.len()`, `get`/`entry_at`/`key_at` borrow `order[ix]` into `rows[..]`. `Grouped` and
    `Plain` are untouched. Measured on `perf_frame`'s new `the_size_tree_meets_the_same_budget`
    (33 337 rows, wide and deep): median **~405 µs before → ~337 µs after** on this box, two runs
    each side — a real delta, not noise, and still a fifth of the budget either way. The
    structural claim is pinned by `a_tree_frame_borrows_the_cached_order_and_builds_no_rows_vec`
    (a counting `GlobalAlloc` was the other shape considered; a global allocator is one per test
    binary and these tests share it across threads, so the count would be every other test's
    allocations — noise, not a gate).
  * **F2 — the keyboard path could read rows a page swap had just made stale.** `handle_keys` runs
    before `tick_size_trees`, so `move_cursor`/`fold_cursor`/`move_cursor_to_key` read the cached
    order one command behind after a *synchronous* `Refresh`/`Open` page swap, and `key_at` could
    hand `Selection` a key the page no longer had — a wrong row for Copy/Delete, which the paint
    reconciles but the selection never does. All three now funnel through `Tab::tree_rows_ready`,
    the same stamp-owned rebuild: free on an ordinary keypress, one rebuild when the page moved
    (§7). Pinned by `a_key_after_a_synchronous_page_swap_selects_a_row_the_tab_has` — before the
    fix `ArrowDown` selected `alpha`, a key of the page that was gone.
  * **F5 / F10 / F11 / F12 — the doc round.** §10 said the triangle "is `ui.interact`ed before the
    row's own click"; the shipped code deliberately does the opposite (position-decoded against
    `twisty_rect`, gated on `has_children` — F3's point), and §10 now describes the shipped rule.
    The rotted file:line citations were re-verified and corrected or replaced by function names
    (F10); §11 now says out loud that a node whose own row vanished can never be finished from the
    tree — its `… and N more` row is emitted only while descending into it (F11, left unfixed: a
    more-row hung on the nearest surviving ancestor would misname the folder it counts, which is a
    worse lie than the missing count); §8 now says plainly that entering the mode starts an
    *uncapped* recursive walk (`DirSizeOpts::default()` leaves `walk_cap: None`; mounts crossed,
    hidden files counted, cancelable only through the generic `Command::CancelJob`) — deliberate
    for a disk-space tool, and paid once per folder because the walk prunes on cached children —
    checked, not asserted: no caller between `tick_size_trees` and the engine bounds it (F12).

## 17. Not built here

1. **Session restore of the mode.** `TabSession.view` is the only wire spelling, `ViewMode::Flat` restores as
   `Mixed`, and adding a fifth spelling to `config.json` is a Go-wire question this feature does not need to
   settle (§4's `to_view() → List` is the deliberate safe degradation). A follow-up can put a per-tab mode in
   `TabSession` (`group_id` is the precedent for a port-only optional field) or in `persist.rs`.
2. Fold state is not persisted either, and is dropped when the mode is left (matching `collapsed_groups`).
3. No "hide anything smaller than X", no percentage-of-total filter, no treemap. Those are analysis tools on
   top of the same rows; the row list and the cache are the feature.
4. **Archives are refused on entry.** `SetFlat(SizeTree)` on an archive tab is refused with a toast
   (`app.rs:1290`), not rendered with `--` as rev 1 planned, for two reasons that compound:
   `size-cache` §17.2 means nothing ever writes an `ar:` row, so every directory row would read `--`
   forever, *and* the per-node fetch of §3's D1 is `Session::page_dir`, a host-path call
   (`require_local`), so a fold-out inside an archive could only fail. A mode that can show no number
   and open no folder is not a mode. Two follow-ups a future step will want, said here so they are not
   rediscovered: a Size Tree **snapshot** (no `28-size-tree.png` exists; §14 says why), and the scans
   that still read `Tab::entries` only — `extract_here`'s source list (`app.rs:3840`), the new-file /
   new-folder prompt's collision set (`shown_names`, `app.rs:4148`), and the action editor's row probe
   (`action_rows`, `dialogs/action_editor.rs:1380`). None of them is a bug today: extract is
   archive-only and the mode is refused in archives (the item's own first half); the prompt's
   collision set only has to name the tab's folder's children, and those are exactly the page (§5.4's
   root-row economy); the one that will want the tree is the action editor's probe — a selected deep
   row that is not on the page gets no verdict row — and giving it one means going through
   `Tab::all_rows`, not a page scan.
5. No `size_largest()`-driven "biggest folders anywhere" view, although the API for it is already shipped.
6. Symlinked and mount-crossing trees are walked by the engine's rules, unchanged; the mode adds no policy.

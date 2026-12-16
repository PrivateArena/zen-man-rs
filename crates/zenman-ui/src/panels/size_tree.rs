//! The Size Tree order builder (`docs/size-tree-design.md` §5-§9, §11).
//!
//! One question lives here: *in what order does a Size Tree tab paint its rows?* The answer is a
//! `Vec<TreeRow>` cached on [`Tab::tree`] and rebuilt on a stamp, never per frame (§7) — the pane's
//! own `RowOrder::build` runs every frame, and a fully expanded tree is thousands of rows, so the
//! sorts, the size lookups and the path joins belong to the stamp, not to the paint.
//!
//! The shape of a build, in the order the code does it:
//!
//! 1. **collect** — the children of every node, from the tab's page (the root's listing, §3's
//!    decision D1) and from [`SizeTree::kids`] (one plain listing per opened node);
//! 2. **resolve** — each row's bytes, *once*: a directory reads [`Tab::sizes`] at its own absolute
//!    path, a file reads `entry.size`. Doing it here and not inside a comparator is the difference
//!    between `O(children)` joins per node and `O(children log children)` of them, and the reason a
//!    sort whose comparator calls [`Tab::row_abs`] is the trap of this file (§7's cost note);
//! 3. **sort** — per parent, by the tree's own comparator (§9): `Size` is bytes descending with
//!    unknown bytes as `0`, `Name` is directories-then-name, `Date` is mtime;
//! 4. **emit** — a depth-first walk from the root row, skipping a folded node's children (§5.3) and
//!    descending into a directory that is listed-and-non-empty or never-listed (§5.4), each row
//!    carrying its share of the nearest *measured* ancestor (§D8), and one `… and N more items in
//!    <name>` row under a node whose listing the engine truncated (§11).
//!
//! What this file does *not* do: it never asks the engine for anything, never touches the
//! filesystem (the crate's IO guard, `lib.rs`), and never reaches into `zenman-core`'s services —
//! the numbers are already in [`Tab::sizes`] because a logic pass put them there (§8.3, and Step 3
//! owns that pass).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use zenman_core::entry::FileEntry;
use zenman_core::metrics::GO_ZERO_TIME_UNIX;
use zenman_core::path::AbsPath;
use zenman_core::store::config::SortColumn;

use crate::state::{SizeTree, Tab, TreeRow, TreeSrc, tree_child_key};

/// The parent half of the key grammar: the node key `key` hangs under it, `""` for a root child.
///
/// [`tree_child_key`] is the join and this is the split; a row keyed by any third spelling has no
/// parent here, which is how a drift between the two shows up as a missing row rather than as a file
/// painted in the wrong folder.
#[must_use]
pub fn parent_of(key: &str) -> &str {
    match key.rfind('/') {
        Some(ix) => &key[..ix],
        None => "",
    }
}

/// Rebuild the cached order if the stamp says it is stale, and clear the stamp (§7).
///
/// Step 2's `tick_size_trees` calls this from the logic pass, right after `refresh_stale_sizes`;
/// nothing in the paint path may, which is what keeps a frame's cost a borrow. The one other
/// caller is `Tab::tree_rows_ready` (rev 2.2's F2), which is also on the logic side of the seam:
/// `handle_keys` runs before `tick_size_trees`, so the cursor helpers take the rebuild defensively
/// before they read rows — a bool read on an up-to-date stamp, one rebuild when the page moved.
/// The caller decides *which* tabs are Size Tree tabs — [`build`] answers the question it is
/// asked, whatever the mode.
pub fn refresh(tab: &mut Tab) {
    if !tab.tree.take_dirty() {
        return;
    }
    tab.tree.set_rows(build(tab));
}

/// The whole visual order of `tab`: the synthetic root row, then every row the folds leave visible.
#[must_use]
pub fn build(tab: &Tab) -> Vec<TreeRow> {
    let listed = collect(tab);
    let shown = shown_rows(&listed);
    let mut children = reparent(listed, &shown);
    for list in children.values_mut() {
        sort_children(tab, list);
    }
    let mut rows = Vec::new();
    let root = root_row(tab, &tab.tree);
    let root_name = root.name.clone();
    // The denominator every depth-1 share is measured against (§D8). `None` until the root is
    // measured, which is what makes an unmeasured subtree read `0.0` instead of inventing a total.
    let denom = root.bytes;
    let folded_root = root.folded;
    rows.push(root);
    if !folded_root {
        emit(&tab.tree, &children, &mut rows, &root_name, "", 1, denom);
    }
    rows
}

/// One node's children, with their bytes resolved once (§9), keyed by the node whose *listing* they
/// came from — the display parent, except for the orphans [`reparent`] moves.
struct Child<'a> {
    /// The child's key in tab coordinates (§5.1).
    key: String,
    /// The key of the node whose listing holds `entry` — what `TreeRow::parent` answers.
    owner: String,
    /// Index of `entry` inside that listing, so the row can carry a [`TreeSrc`] handle.
    ix: usize,
    entry: &'a FileEntry,
    /// The row's bytes, resolved now: a directory's cached total, a file's `lstat` size.
    bytes: Option<u64>,
    /// `true` when that total is a lower bound (`F_PARTIAL`, §10's `~`).
    partial: bool,
}

impl Child<'_> {
    /// The row this child becomes, at `depth`, over the byte count its share divides by (§D8: the
    /// nearest *measured* ancestor, inherited down a chain of unmeasured ones).
    fn row(&self, tree: &SizeTree, depth: u32, denom: Option<u64>) -> TreeRow {
        let src = if self.owner.is_empty() {
            TreeSrc::Page(self.ix)
        } else {
            TreeSrc::Kids(self.ix)
        };
        TreeRow {
            key: self.key.clone(),
            name: self.entry.name.clone(),
            parent: self.owner.clone(),
            src,
            depth,
            is_root: false,
            is_dir: self.entry.is_dir,
            // Closed = the user folded it, **or** its children were never listed: either way nothing
            // sits under the row, and the triangle must say so (§10's arrow describes the screen).
            // §5.4's "unknown" answer buys a *triangle*, not an open node. A file keeps the fold
            // alone: it has no listing, and treating that as `folded` would call a file closed.
            folded: tree.is_folded(&self.key)
                || (self.entry.is_dir && tree.kids(&self.key).is_none()),
            // §5.4, through [`SizeTree::has_children`]: listed-and-non-empty, or unknown.
            has_children: tree.has_children(&self.key, self.entry.is_dir),
            // The `… and N more` row of §11, emitted by [`emit`] for the *node* whose listing is
            // truncated; a child row never is one.
            is_more: false,
            bytes: self.bytes,
            share: share(self.bytes, denom),
            // Read off [`Tab::sizes_partial`], which `resolve_tab_sizes` fills from the same engine
            // batch as [`Tab::sizes`] — the flag the `FileSizes` projection loses (§12/D10).
            partial: self.partial,
        }
    }
}

/// `bytes` over the nearest measured ancestor's bytes: `0.0` when either side is missing or the
/// ancestor measured nothing (a `0`-byte parent divides into `inf`/`NaN` and the bar gets a width no
/// cell can hold), clamped at `1.0` for the case a partial parent total is smaller than one of its
/// own children.
#[must_use]
fn share(bytes: Option<u64>, denom: Option<u64>) -> f32 {
    let (Some(bytes), Some(denom)) = (bytes, denom) else {
        return 0.0;
    };
    if denom == 0 {
        return 0.0;
    }
    let ratio = bytes as f64 / denom as f64;
    if ratio >= 1.0 { 1.0 } else { ratio as f32 }
}

/// The synthetic depth-0 row for the tab's own folder (§5's root row): the fold-all target, the 100%
/// anchor every other share is measured against, and the only row with no backing entry.
fn root_row(tab: &Tab, tree: &SizeTree) -> TreeRow {
    // The root's listing *is* the page, so unlike a deeper node the tree never has to guess whether
    // it has children; §5.4's `true`-when-unlisted rule would hang a triangle on an empty folder
    // whose emptiness this tab already knows.
    let has_children = !tab.entries.entries.is_empty() || tab.has_more;
    TreeRow {
        key: String::new(),
        name: tab
            .path
            .last_segment()
            // The filesystem root has no last segment, and a root row with no name is a row that
            // says nothing; `go_back`'s title uses the same fallback.
            .unwrap_or("/")
            .to_string(),
        parent: String::new(),
        src: TreeSrc::Root,
        depth: 0,
        is_root: true,
        is_dir: true,
        folded: tree.is_folded(""),
        has_children,
        is_more: false,
        bytes: root_size(tab).0,
        // The anchor: 100% of itself, measured or not — a bar behind a `--` root would be the lie §2
        // forbids, and the painter keys the bar off `bytes` anyway.
        share: 1.0,
        partial: root_size(tab).1,
    }
}

/// The tab's own folder as the size cache knows it, if it does (§8.1: one walk of the root writes a
/// row for every descendant, the root's included), as `(bytes, partial)`.
fn root_size(tab: &Tab) -> (Option<u64>, bool) {
    let Some(abs) = tab.path.host_abs() else {
        return (None, false);
    };
    (
        tab.sizes.get(&abs).map(|sizes| sizes.bytes),
        tab.sizes_partial.contains(&abs),
    )
}

/// Step 1: the children of every node that has been listed, keyed by the listing they came from.
fn collect(tab: &Tab) -> BTreeMap<String, Vec<Child<'_>>> {
    let mut listed: BTreeMap<String, Vec<Child<'_>>> = BTreeMap::new();
    let root = listed.entry(String::new()).or_default();
    root.extend(
        tab.entries
            .entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| child(tab, "", ix, entry)),
    );
    for (key, kids) in &tab.tree.shared().kids {
        // §6: `kids` never holds the root's children. A `""` key would be a caller putting the page
        // somewhere else, and merging it into the root's own list is the honest reading of a state
        // that cannot otherwise be drawn.
        let list = listed.entry(key.clone()).or_default();
        let owner = key.as_str();
        list.extend(
            kids.entries
                .iter()
                .enumerate()
                .map(|(ix, entry)| child(tab, owner, ix, entry)),
        );
    }
    listed
}

/// One listing row, with its key and its bytes resolved now (§9) rather than in a comparator.
fn child<'a>(tab: &Tab, owner: &str, ix: usize, entry: &'a FileEntry) -> Child<'a> {
    // Asked once: the pair is the row's number *and* its flag, and a second lookup per row would
    // be a join the builder promised not to make (§7's cost note).
    let (bytes, partial) = row_size(tab, owner, entry);
    Child {
        // Keyed by the *listing* it came from and the entry's name, not by `Tab::row_key`: a node's
        // children carry a rewritten `rel_path` (§5.2) only because [`SizeTree::note_kids`] rewrote
        // it, and the builder must not depend on a caller having done that.
        key: tree_child_key(owner, &entry.name),
        owner: owner.to_string(),
        ix,
        entry,
        bytes,
        partial,
    }
}

/// A row's bytes, asked once: a file's is on the entry, a directory's is the cache's recursive total
/// at the row's own absolute path (§9). For a **directory**, *absence* is the answer that paints
/// `--` — never `0`, which is a claim about the disk (§2). For a **file** there is no absence to
/// paint: the entry's `st_size` is the number, and a negative one is the wire's "no size", which
/// every consumer in this workspace — [`crate::widgets::entry_row::size_cell`] first of them —
/// reads as `0` and not as unknown. The tree follows that rule; the two must not diverge.
fn row_size(tab: &Tab, owner: &str, entry: &FileEntry) -> (Option<u64>, bool) {
    let Some(abs) = row_abs(tab, owner, entry) else {
        // A row the tab cannot name has no number: no path, no cache key, no `~` either.
        return (None, false);
    };
    if !entry.is_dir {
        // One rule with `size_cell` (`widgets/entry_row.rs`): a negative `size` — plan F20's
        // `mode:"unknown"` row — is the wire's "no size", and the whole workspace clamps it to a
        // `0`-byte file rather than calling it unknown. Two readings of one file is the divergence
        // this note used to argue for, and the row and the listing cell disagreed. A file's bytes
        // are its own `lstat`, so no walk and no partial total is involved (§1.7).
        let bytes = u64::try_from(entry.size.max(0)).unwrap_or(u64::MAX);
        return (Some(bytes), false);
    }
    (
        tab.sizes.get(&abs).map(|sizes| sizes.bytes),
        // §10's `~`: the flag lives in [`Tab::sizes_partial`] because [`Tab::sizes`]'s `FileSizes`
        // has no field for it, and it is the same batch's answer, so the two cannot disagree.
        tab.sizes_partial.contains(&abs),
    )
}

/// The row's own absolute path, which is the cache key its number is filed under (§9).
///
/// A root child resolves through [`Tab::row_abs`] like any page row. A node's child is resolved
/// through its *key*, which is its `rel_path` in tab coordinates (§5.2) whether or not the fetch
/// site rewrote it: going through `Tab::row_abs` there would resolve an un-rewritten child against
/// the tab's own folder and hand back the number of the root's same-named entry — a wrong size, not
/// a missing one.
fn row_abs(tab: &Tab, owner: &str, entry: &FileEntry) -> Option<AbsPath> {
    if owner.is_empty() {
        return tab.row_abs(entry);
    }
    let rel = tree_child_key(owner, &entry.name);
    tab.path.join_rel(&rel).ok()?.host_abs()
}

/// Every key the tree has a row for: the root row, plus every child any listing names.
///
/// Not "reachable from the root", which is the tempting reading and the wrong one: the children of
/// an orphaned node *are* rows (that is what [`reparent`] decides), and so are their directory
/// children, which is why a node two levels below a vanished row still keeps its own subtree
/// instead of being flattened onto the root.
fn shown_rows(listed: &BTreeMap<String, Vec<Child<'_>>>) -> BTreeSet<String> {
    let mut shown: BTreeSet<String> = [String::new()].into_iter().collect();
    for list in listed.values() {
        for kid in list {
            shown.insert(kid.key.clone());
        }
    }
    shown
}

/// Turn "keyed by the listing they came from" into "keyed by the row they are shown under", which
/// differs only for the orphans.
///
/// An **orphan** is a node in [`SizeTree::kids`] whose own row is gone — the root page was
/// re-listed, or re-paged, in a way that left the node off the loaded rows, and the node's children
/// are still here. The rule chosen is *attach to the nearest ancestor that is still a row*, and the
/// drop branch is written but cannot fire: every key's ancestor chain ends at `""`, which is always
/// a row because [`root_row`] emits it. Attaching rather than dropping is §11's argument — a node
/// whose children are the reason a hog is hidden is a bug the mode must not have — and the moved
/// rows keep their own keys and their true [`TreeRow::parent`], so their size, their tooltip and
/// every command still name the real path. Only the indent is optimistic, and it repairs itself the
/// moment the parent's row comes back.
fn reparent<'a>(
    listed: BTreeMap<String, Vec<Child<'a>>>,
    shown: &BTreeSet<String>,
) -> BTreeMap<String, Vec<Child<'a>>> {
    let mut children: BTreeMap<String, Vec<Child<'_>>> = BTreeMap::new();
    for (owner, list) in listed {
        let dest = if shown.contains(&owner) {
            owner
        } else {
            match nearest_shown_ancestor(&owner, shown) {
                Some(ancestor) => ancestor,
                // Unreachable while the root row exists; kept because silently *dropping* a node's
                // children is the failure this function exists to avoid, and a future root-less
                // state must not inherit it by accident.
                None => continue,
            }
        };
        children.entry(dest).or_default().extend(list);
    }
    children
}

/// The nearest ancestor of `key` that is a row the tree shows, `None` if there is none.
fn nearest_shown_ancestor(key: &str, shown: &BTreeSet<String>) -> Option<String> {
    let mut ancestor = parent_of(key);
    loop {
        if shown.contains(ancestor) {
            return Some(ancestor.to_string());
        }
        if ancestor.is_empty() {
            return None;
        }
        ancestor = parent_of(ancestor);
    }
}

/// §9's comparator, over the tree's own effective bytes.
///
/// Three rules the shared `sort_by` cannot serve: directories and files are **one queue** under
/// `Size` (a 4 GB file belongs between a 9 GB folder and a 200 MB one), an unmeasured folder counts
/// as `0` so it cannot outrank a measured one, and the tie-breaks make the order total so two builds
/// of the same rows agree — a cached order is only trustworthy if it is reproducible (§7).
fn sort_children(tab: &Tab, list: &mut [Child<'_>]) {
    // §9/D7: the tree's own sort, from [`TreeShared::sort`] and **not** from `Tab::sort`. The
    // engine's spec is the listing's order (dirs first, name, and a `Size` arm the shell would have
    // to stat rows to answer); the header's arrow in this mode reads the same field this builder
    // reads, so the two cannot disagree.
    let sort = tab.tree.sort();
    let descending = sort.descending;
    list.sort_by(|a, b| match sort.column {
        // The direction belongs to the *column*; the name tie-break stays ascending either way, so
        // two builds of the same rows agree however the arrow points (§9's "ties by name").
        SortColumn::Size => {
            ordering(descending, bytes_of(a).cmp(&bytes_of(b))).then_with(|| name_cmp(a, b))
        }
        // Dirs-first is the *name* column's familiar meaning (§9), and it survives the reversal the
        // way `sort_by` keeps it: the class compare sits outside the direction.
        SortColumn::Name => a
            .entry
            .is_dir
            .cmp(&b.entry.is_dir)
            .reverse()
            .then_with(|| ordering(descending, name_cmp(a, b))),
        SortColumn::Date => {
            ordering(descending, mtime_of(a).cmp(&mtime_of(b))).then_with(|| name_cmp(a, b))
        }
        // The header offers no Mode or Ext button in this mode and a tree row has no mode cell to
        // rank; name order is what `sort_by`'s own `default` arm answers, so the two agree.
        SortColumn::Mode | SortColumn::Ext => name_cmp(a, b),
    });
}

/// §9's "unknown bytes are `0`": an unmeasured folder cannot outrank a measured one.
#[must_use]
fn bytes_of(c: &Child<'_>) -> u64 {
    c.bytes.unwrap_or(0)
}

/// Go's zero time for a row with no mtime at all (plan F20), which is what `sort_by` ranks too.
#[must_use]
fn mtime_of(c: &Child<'_>) -> i64 {
    c.entry.mtime_secs().unwrap_or(GO_ZERO_TIME_UNIX)
}

/// Apply a direction to an ascending compare.
#[must_use]
fn ordering(descending: bool, ord: Ordering) -> Ordering {
    if descending { ord.reverse() } else { ord }
}

/// The name compare: case-folded like `sort_by`'s (`dir-sortcase-asc`), then the raw name, then the
/// key. No allocation, because this runs `O(n log n)` times per node and `sort_name()` would build a
/// lowercase `String` each time (§7's whole point).
#[must_use]
fn name_cmp(a: &Child<'_>, b: &Child<'_>) -> Ordering {
    fold_cmp(&a.entry.name, &b.entry.name)
        .then_with(|| a.entry.name.cmp(&b.entry.name))
        // Two rows of one parent tie on name only when an orphan was attached under a node holding
        // the same name; the key is the last differentiator, so the order stays reproducible.
        .then_with(|| a.key.cmp(&b.key))
}

/// A case-folded string compare that builds neither lowercase string.
#[must_use]
fn fold_cmp(a: &str, b: &str) -> Ordering {
    let fa = a.chars().flat_map(char::to_lowercase);
    let fb = b.chars().flat_map(char::to_lowercase);
    fa.cmp(fb)
}

/// Step 4: the depth-first emit. `rows` grows in the exact order the pane paints, and the caller has
/// already sorted each `children[key]` list.
///
/// `denom` is the nearest measured ancestor's bytes (§D8): a row that has a number becomes the
/// denominator for its own children, and one that has not inherits the one above it, so a chain of
/// unmeasured folders cannot cost the first measured one its bar.
fn emit(
    tree: &SizeTree,
    children: &BTreeMap<String, Vec<Child<'_>>>,
    rows: &mut Vec<TreeRow>,
    parent_name: &str,
    parent: &str,
    depth: u32,
    denom: Option<u64>,
) {
    let Some(list) = children.get(parent) else {
        return;
    };
    for child in list {
        let row = child.row(tree, depth, denom);
        // A folded node keeps its own row and loses its subtree (§5.3), and a never-listed directory
        // has no entry in `children` to descend into either way — its `folded` is why the triangle
        // points right until the click that fetches (§5.4).
        let descend = row.is_dir && !row.folded && row.has_children;
        let child_denom = row.bytes.or(denom);
        rows.push(row);
        if descend {
            // The name the node's own `… and N more` row will quote (§11's `<name>`).
            let name = child.entry.name.clone();
            emit(
                tree,
                children,
                rows,
                &name,
                &child.key,
                depth + 1,
                child_denom,
            );
        }
    }
    // §11/D9: the node whose listing this is has more children than the page loaded, so say so in
    // its own row rather than truncating silently. The **root** is excluded on purpose — its own
    // truncation is Go's paging banner, which stays exactly where it is, and a second control for
    // one folder would be two answers to one question.
    if let Some(kids) = (!parent.is_empty()).then(|| tree.kids(parent)).flatten()
        && kids.next.is_some()
    {
        let remaining = kids.total.saturating_sub(kids.entries.len());
        rows.push(more_row(parent, parent_name, remaining, depth));
    }
}

/// The key of a node's `… and N more` row: the node's key, plus a segment no name can be
/// (`validate_single_name` refuses a `NUL`, so the join cannot collide with a real row).
const MORE_KEY_SUFFIX: &str = "\0more";

/// One non-selectable `… and N more items in <name>` row (§11), hung under the node whose listing
/// it truncates, at that node's children's level.
///
/// The count is **data on the row** and not a string the painter builds: `bytes` is the field a
/// more row has no use for (it is not a size, and the painter skips the bar and the size cell for
/// it), so the number rides there and the row keeps the one-shape `TreeRow` the scroller indexes.
/// The label is built here, on the stamp, where a `String` costs nothing per frame (§7).
fn more_row(parent: &str, parent_name: &str, remaining: usize, depth: u32) -> TreeRow {
    TreeRow {
        key: tree_child_key(parent, MORE_KEY_SUFFIX),
        name: if remaining == 0 {
            // `next` said there is more and `total` cannot say how much: say the first, never a
            // `0 more` that reads as nothing left to load.
            format!("\u{2026} and more in {parent_name}")
        } else if remaining == 1 {
            format!("\u{2026} and 1 more item in {parent_name}")
        } else {
            format!("\u{2026} and {remaining} more items in {parent_name}")
        },
        // The node it belongs to, so the click knows what to fetch and the indent knows how deep.
        parent: parent.to_string(),
        // No entry backs it, exactly like the root row: `RowOrder::entry_at`/`key_at`/`entry_ix`
        // all answer `None` for it, which is what keeps it out of the selection and out of the
        // keyboard cursor (whose `move_cursor` skips a row with no key).
        src: TreeSrc::Root,
        depth,
        is_root: false,
        is_dir: false,
        folded: false,
        has_children: false,
        is_more: true,
        // The count of rows still on disk, which is what the label quotes. Not a size: `bytes` is
        // the field this row has no other use for, and the painter keys the bar off `is_more`.
        bytes: u64::try_from(remaining).ok(),
        share: 0.0,
        partial: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use zenman_core::entry::{DirPage, FileEntry};
    use zenman_core::metrics::FileSizes;
    use zenman_core::path::FsPath;
    use zenman_core::store::config::{SortColumn, SortSpec};

    use super::{TreeRow, build, parent_of, refresh, share};
    use crate::state::{FlatMode, Tab, TabId, TreeKids, TreeSrc, empty_page, tree_child_key};

    /// A row of a plain listing: `rel_path` empty, which is what the engine leaves it as (§5.1).
    fn entry(name: &str, is_dir: bool, size: i64) -> FileEntry {
        FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size,
            mod_time: None,
            mode: String::new(),
            rel_path: String::new(),
            depth: 0,
            files_count: None,
        }
    }

    /// The tab's own page, filled with `entries` in the order given.
    fn set_page(tab: &mut Tab, entries: Vec<FileEntry>) {
        tab.entries = Arc::new(DirPage {
            entries,
            ..empty_page(tab.path.clone())
        });
        tab.total = tab.entries.entries.len();
    }

    /// A Size Tree tab on `/data/tree` with `entries` as its root listing, sorted biggest-first.
    fn tree_tab(entries: Vec<FileEntry>) -> Tab {
        let mut tab = Tab::new(
            TabId(1),
            FsPath::fs("/data/tree").expect("a fixture path parses"),
            "tree",
        );
        tab.flat = FlatMode::SizeTree;
        tab.sort = SortSpec {
            column: SortColumn::Size,
            descending: true,
        };
        set_page(&mut tab, entries);
        tab
    }

    /// The number `Session` would have written for the tab-relative path `rel` (`""` is the tab's
    /// own folder, which `join_rel` refuses to name).
    fn measure(tab: &mut Tab, rel: &str, bytes: u64) {
        let abs = if rel.is_empty() {
            tab.path
                .host_abs()
                .expect("a host tab has an absolute path")
        } else {
            let path = tab.path.join_rel(rel).expect("a fixture path joins");
            path.host_abs().expect("a host tab has an absolute path")
        };
        tab.sizes.insert(
            abs,
            FileSizes {
                bytes,
                files: Some(1),
            },
        );
        tab.note_sizes_changed();
    }

    /// Open `key` as a node and give it `children`, through [`SizeTree::note_kids`] so the
    /// `rel_path` rewrite under test is the one the shell really does.
    fn open(tab: &mut Tab, key: &str, children: Vec<FileEntry>) {
        let total = children.len();
        tab.tree.note_kids(
            key.to_string(),
            TreeKids::new(Arc::new(children), total, None),
        );
    }

    /// `(depth, key)` of every row, which is the whole shape of the order.
    fn shape(rows: &[TreeRow]) -> Vec<(u32, &str)> {
        rows.iter()
            .map(|row| (row.depth, row.key.as_str()))
            .collect()
    }

    /// The names, in order, for the tests that only care about one sibling queue.
    fn names(rows: &[TreeRow]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    /// `true` when `rows` holds a row of this exact `(depth, key)` shape.
    fn has(rows: &[TreeRow], depth: u32, key: &str) -> bool {
        shape(rows).contains(&(depth, key))
    }

    #[test]
    fn the_key_grammar_joins_and_splits_in_one_place() {
        // §5.1: the root's children key as their name, a deeper row as `parent/…/name`.
        assert_eq!(tree_child_key("", "a.txt"), "a.txt");
        assert_eq!(tree_child_key("big", "a.txt"), "big/a.txt");
        assert_eq!(tree_child_key("big/deep", "a.txt"), "big/deep/a.txt");
        assert_eq!(parent_of("a.txt"), "");
        assert_eq!(parent_of("big/a.txt"), "big");
        assert_eq!(parent_of("big/deep/a.txt"), "big/deep");
        // The round trip `Tab::row_by_key` depends on: split the join and get the join back.
        for (parent, name) in [
            ("", "a.txt"),
            ("big", "a.txt"),
            ("big/deep", "a.txt"),
            ("big", "weird name"),
        ] {
            let key = tree_child_key(parent, name);
            assert_eq!(parent_of(&key), parent, "{key} does not split back");
            let tail = key.rsplit('/').next().unwrap_or(&key);
            assert_eq!(tail, name, "{key} loses its name");
        }
    }

    #[test]
    fn an_unmeasured_folder_sorts_after_a_measured_one_and_ties_break_on_name() {
        // §9: unknown bytes are `0`, so an unmeasured folder cannot outrank a measured one, and two
        // rows with the same number have a defined order (§7's cached order must be reproducible).
        let mut tab = tree_tab(vec![
            entry("unknown-dir", true, 0),
            entry("mid", false, 500),
            entry("zero-dir", true, 0),
            entry("big", false, 4000),
        ]);
        measure(&mut tab, "zero-dir", 0);
        let rows = build(&tab);
        assert_eq!(
            names(&rows),
            vec!["tree", "big", "mid", "unknown-dir", "zero-dir"],
            "4000, 500, then the two zeros in name order: a folder with no number is last, not first"
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.key == "unknown-dir")
                .expect("row")
                .bytes,
            None,
            "and it still reads `--`, because 0 was only the sort key"
        );
    }

    #[test]
    fn a_negative_wire_size_is_a_zero_byte_file_and_not_an_unknown() {
        // F8. A `mode:"unknown"` row arrives with a negative `st_size` (plan F20), and the question
        // is what **one** file reads as. It used to read two ways: `size_cell` clamped it to `0 B`
        // and the tree's own row resolved it to `--`, because this file treated the negative as
        // "no number". One rule now, and it is the workspace's: the negative is a 0-byte file.
        let tab = tree_tab(vec![entry("ghost", false, -1)]);
        let rows = build(&tab);
        let row = rows
            .iter()
            .find(|row| row.key == "ghost")
            .expect("ghost is a row");
        assert_eq!(
            row.bytes,
            Some(0),
            "the row carries a number, and it is the clamped one — not `None`, which would be a claim \
             of ignorance the engine never made"
        );
        assert_eq!(
            crate::widgets::entry_row::tree_size_cell(row, Some(&tab.entries.entries[0])),
            crate::widgets::entry_row::size_cell(&tab.entries.entries[0], None),
            "the tree's cell and the listing's say the same words for the same row"
        );
        assert_eq!(
            crate::widgets::entry_row::tree_size_cell(row, Some(&tab.entries.entries[0])),
            "0 B",
            "and the words are a zero-byte file's"
        );
    }

    #[test]
    fn the_root_row_leads_and_is_the_hundred_percent_anchor() {
        // §5's step 5: the fold-all gesture and the bar's denominator both need a row for the tab's
        // own folder, and it has no backing entry to derive one from.
        let mut tab = tree_tab(vec![entry("a.txt", false, 10)]);
        measure(&mut tab, "", 100);
        let rows = build(&tab);
        let root = &rows[0];
        assert!(root.is_root && root.depth == 0 && root.key.is_empty());
        assert_eq!(root.bytes, Some(100));
        assert_eq!(root.share, 1.0);
        assert_eq!(root.src, TreeSrc::Root, "no entry backs it (§6)");
        assert_eq!(
            rows[1].src,
            TreeSrc::Page(0),
            "a root child is the page's row"
        );
        assert_eq!(rows[1].share, 0.1, "a 10-byte file in a 100-byte folder");
    }

    #[test]
    fn an_empty_folder_has_no_triangle_and_a_never_listed_one_does() {
        // §5.4's two halves. The root is the one node whose listing the tab always has, so its
        // triangle answers the real question instead of the unknown-default.
        let mut tab = tree_tab(vec![entry("empty", true, 0), entry("quiet", true, 0)]);
        open(&mut tab, "empty", vec![]);
        let rows = build(&tab);
        let at = |name: &str| {
            rows.iter()
                .find(|row| row.name == name)
                .unwrap_or_else(|| panic!("{name} is not a row"))
        };
        assert!(
            !at("empty").has_children,
            "listed and empty is an answer: no triangle"
        );
        assert!(
            at("quiet").has_children,
            "never listed is not an answer: triangle, and the click fetches"
        );
        assert!(at("tree").has_children, "the page has rows");
        let mut bare = tree_tab(Vec::new());
        assert!(
            !build(&bare)[0].has_children,
            "an empty folder is not foldable, so it gets no triangle"
        );
        bare.has_more = true;
        assert!(
            build(&bare)[0].has_children,
            "…but a page limited to N rows still has rows the tab has not shown"
        );
    }

    #[test]
    fn share_inherits_the_nearest_measured_ancestor_down_an_unmeasured_chain() {
        // §D8: `top` is measured, `mid` is not, `leaf` is — so `leaf`'s bar is its share of `top`,
        // not `0.0` for want of a parent number, and `mid` itself honestly reads `0.0`.
        let mut tab = tree_tab(vec![entry("top", true, 0)]);
        measure(&mut tab, "top", 1000);
        open(&mut tab, "top", vec![entry("mid", true, 0)]);
        open(&mut tab, "top/mid", vec![entry("leaf", true, 0)]);
        measure(&mut tab, "top/mid/leaf", 250);
        let rows = build(&tab);
        let at = |key: &str| -> &TreeRow {
            rows.iter()
                .find(|row| row.key == key)
                .unwrap_or_else(|| panic!("{key} is not a row"))
        };
        assert_eq!(
            at("top").share,
            0.0,
            "the root is unmeasured, so even a 1000-byte node has no bar yet (§D8: 0.0 when \
             either side is unknown)"
        );
        assert_eq!(at("top/mid").share, 0.0, "no number, no bar");
        assert_eq!(
            at("top/mid/leaf").share,
            0.25,
            "250 over the nearest measured ancestor, 1000"
        );
        assert_eq!(
            at("top/mid/leaf").depth,
            3,
            "and it is still indented under mid"
        );
        // Once `mid` gets its own number the denominator is *it*, not the root (§D8's "nearest").
        measure(&mut tab, "top/mid", 500);
        let rows = build(&tab);
        let leaf = rows
            .iter()
            .find(|row| row.key == "top/mid/leaf")
            .expect("leaf is still a row");
        assert_eq!(leaf.share, 0.5, "250 over 500, not over the root's 1000");
    }

    #[test]
    fn share_is_zero_when_either_side_is_unknown_and_never_a_division_by_zero() {
        assert_eq!(share(None, Some(10)), 0.0);
        assert_eq!(share(Some(10), None), 0.0);
        assert_eq!(share(Some(10), Some(0)), 0.0);
        assert!(!share(Some(10), Some(0)).is_nan(), "a NaN width is a bug");
        assert_eq!(
            share(Some(30), Some(10)),
            1.0,
            "a child bigger than its partial parent fills the bar, it does not overflow the cell"
        );
    }

    #[test]
    fn the_order_is_the_hand_written_depth_first_walk() {
        // The regression this file exists for: the order, spelled out. Sizes biggest-first, a node's
        // children under it, an unopened directory as a leaf with a triangle.
        let mut tab = tree_tab(vec![
            entry("logs", true, 0),
            entry("notes.md", false, 20),
            entry("cache", true, 0),
        ]);
        measure(&mut tab, "logs", 900);
        measure(&mut tab, "cache", 100);
        measure(&mut tab, "", 1000);
        open(
            &mut tab,
            "logs",
            vec![entry("today.log", false, 600), entry("old", true, 0)],
        );
        measure(&mut tab, "logs/old", 300);
        let rows = build(&tab);
        assert_eq!(
            shape(&rows),
            vec![
                (0, ""),
                (1, "logs"),
                (2, "logs/today.log"),
                (2, "logs/old"),
                (1, "cache"),
                (1, "notes.md"),
            ],
            "root, then logs (900) with its two children, then cache (100), then notes.md (20)"
        );
        let old = rows
            .iter()
            .find(|row| row.key == "logs/old")
            .expect("old is a row");
        assert!(
            old.has_children && old.folded,
            "never listed (§5.4): a triangle, and nothing under it yet, so the arrow reads closed"
        );
        assert_eq!(old.src, TreeSrc::Kids(1), "the handle into logs' listing");
        assert_eq!(old.parent, "logs");
        assert_eq!(rows[1].share, 0.9, "logs is 900 of the root's 1000");
        assert!(
            (rows[2].share - 2.0 / 3.0).abs() < 1e-6,
            "today.log is 600 of logs' 900, not of the root's 1000"
        );
        assert!(
            (rows[3].share - 1.0 / 3.0).abs() < 1e-6,
            "and old is measured, so its share is against logs too"
        );
    }

    #[test]
    fn a_folded_node_keeps_its_row_and_loses_its_subtree() {
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        open(
            &mut tab,
            "logs",
            vec![entry("today.log", false, 600), entry("old", true, 0)],
        );
        open(&mut tab, "logs/old", vec![entry("2024.log", false, 1)]);
        assert!(has(&build(&tab), 3, "logs/old/2024.log"));
        tab.tree.toggle("logs");
        assert_eq!(
            shape(&build(&tab)),
            vec![(0, ""), (1, "logs")],
            "the triangle folds the subtree and nothing else about the row (§1)"
        );
        let row = &build(&tab)[1];
        assert!(
            row.folded && row.has_children,
            "and it still says it has children"
        );
        tab.tree.toggle("logs");
        assert!(
            has(&build(&tab), 3, "logs/old/2024.log"),
            "and unfolding gives the subtree back"
        );
    }

    #[test]
    fn a_node_whose_parent_row_vanished_is_attached_to_the_nearest_row_that_survived() {
        // The orphan rule (§5's step 2): `gone` was opened, then the root page was re-listed without
        // it. Its children are still the biggest things in the folder, so hiding them (§11's
        // argument) is the failure; what gives is the indent, not the key.
        let mut tab = tree_tab(vec![entry("keeper", false, 10)]);
        open(
            &mut tab,
            "gone",
            vec![entry("hog.bin", false, 900), entry("deep", true, 0)],
        );
        let rows = build(&tab);
        assert_eq!(
            names(&rows),
            vec!["tree", "hog.bin", "keeper", "deep"],
            "the orphans join the surviving root children in size order"
        );
        let hog = rows
            .iter()
            .find(|row| row.name == "hog.bin")
            .expect("hog.bin is a row");
        assert_eq!(
            hog.depth, 1,
            "shown one level up: the optimistic indent, and the only lie"
        );
        assert_eq!(
            hog.key, "gone/hog.bin",
            "but the key still says where it lives"
        );
        assert_eq!(hog.parent, "gone", "and so does the listing it came from");
        assert_eq!(
            hog.src,
            TreeSrc::Kids(0),
            "resolved in gone's listing, not the page's"
        );
        // A node two levels below the vanished row is *not* flattened with it: `gone/deep` is a row
        // of the attached listing, so its own children hang under it at depth 2.
        open(&mut tab, "gone/deep", vec![entry("deeper.bin", false, 5)]);
        let rows = build(&tab);
        assert_eq!(
            shape(&rows),
            vec![
                (0, ""),
                (1, "gone/hog.bin"),
                (1, "keeper"),
                (1, "gone/deep"),
                (2, "gone/deep/deeper.bin"),
            ],
            "an orphan's own children stay under the orphan"
        );
    }

    #[test]
    fn a_deep_row_resolves_to_its_entry_and_the_page_wins_a_tie() {
        // §6's rule: a row the tree shows is a row the tab can name.
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        open(
            &mut tab,
            "logs",
            vec![entry("today.log", false, 600), entry("old", true, 0)],
        );
        open(&mut tab, "logs/old", vec![entry("2024.log", false, 1)]);
        // §5.2: the rewrite `note_kids` did is what makes the resolution work unchanged.
        let kid = tab
            .row_by_key("logs/today.log")
            .expect("a deep row resolves by its key");
        assert_eq!(kid.name, "today.log");
        assert_eq!(kid.rel_path, "logs/today.log", "rel_path is the key (§5.2)");
        assert_eq!(
            tab.row_abs(kid).map(|p| p.to_string()),
            Some("/data/tree/logs/today.log".into()),
            "so a deep row's absolute path is the real one, which is what a delete needs"
        );
        assert!(tab.row_by_key("logs/gone.log").is_none(), "no key, no row");
        assert!(
            tab.row_by_key("logs/old/2024.log")
                .is_some_and(|e| e.size == 1),
            "two levels deep"
        );
        let keys: Vec<&str> = tab.all_rows().map(Tab::row_key).collect();
        assert_eq!(
            keys,
            vec!["logs", "logs/today.log", "logs/old", "logs/old/2024.log"],
            "the page first, then the nodes in key order — parents before their children (§6)"
        );
    }

    #[test]
    fn the_size_batch_covers_the_opened_nodes_and_asks_once_per_path() {
        // §8.3: the tree's numbers come from the one root walk, and that walk is asked for through
        // `dir_rows` — so the opened nodes' directory rows have to be in that list, in a
        // deterministic order and once each (`resolve_tab_sizes` zips keys to answers).
        let mut tab = tree_tab(vec![entry("logs", true, 0), entry("cache", true, 0)]);
        open(
            &mut tab,
            "logs",
            vec![entry("old", true, 0), entry("a.txt", false, 1)],
        );
        let strs: Vec<String> = tab
            .loaded_dir_rows()
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(
            strs,
            vec![
                "/data/tree",
                "/data/tree/logs",
                "/data/tree/cache",
                "/data/tree/logs/old",
            ],
            "the tab's own folder first — §5's root row is a row that needs a number, and §8.4's \
             gate asks \"is the root measured\" of this very map — then the page in listing order, \
             then the opened nodes in key order"
        );
        let mut deduped = strs.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(
            deduped.len(),
            strs.len(),
            "no path twice: a duplicate would make the zip answer the wrong row"
        );
        // And the union is the *mode's*: a tab that is not a tree asks about its page alone.
        tab.flat = FlatMode::Off;
        let plain: Vec<String> = tab
            .loaded_dir_rows()
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(
            plain,
            vec!["/data/tree/logs", "/data/tree/cache"],
            "leaving the mode must not keep asking about a tree the pane no longer shows"
        );
    }

    #[test]
    fn navigating_resets_the_tree_and_a_duplicate_starts_with_a_fresh_one() {
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        open(&mut tab, "logs", vec![entry("today.log", false, 1)]);
        tab.tree.toggle("logs");
        assert_eq!(build(&tab).len(), 2, "folded: the root row and logs itself");
        tab.navigate_to(
            FsPath::fs("/data/other").expect("a fixture path parses"),
            "other",
        );
        assert!(
            tab.tree.shared().kids.is_empty(),
            "the keys were the old folder's (§12)"
        );
        assert!(tab.tree.shared().collapsed.is_empty(), "so were the folds");
        assert!(
            tab.tree.is_dirty(),
            "and nothing is cached about the new one"
        );
        let copy = tab.duplicate(TabId(2));
        assert_eq!(copy.flat, FlatMode::SizeTree, "the view travels");
        assert!(
            copy.tree.shared().kids.is_empty() && copy.tree.shared().rows.is_empty(),
            "the tree does not: a duplicate inherits no folds and no already-listed kids (§6)"
        );
    }

    #[test]
    fn every_stamp_asks_for_a_rebuild_and_take_dirty_answers_once() {
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        assert!(tab.tree.take_dirty(), "a fresh tree has never been built");
        tab.tree.set_rows(build(&tab));
        assert!(!tab.tree.take_dirty(), "an up-to-date order is not rebuilt");
        for stamp in 0..6u8 {
            match stamp {
                0 => tab.set_page(tab.entries.clone()),
                1 => tab.append_page(tab.entries.clone()),
                2 => tab
                    .tree
                    .note_kids("logs".into(), TreeKids::new(Arc::new(Vec::new()), 0, None)),
                3 => tab.tree.toggle("logs"),
                4 => tab.note_sizes_changed(),
                _ => tab.resort(tab.sort),
            }
            assert!(
                tab.tree.take_dirty(),
                "stamp {stamp} must ask for a rebuild"
            );
            assert!(!tab.tree.is_dirty(), "and only once");
        }
    }

    #[test]
    fn fold_all_folds_everything_but_the_root_and_unfold_all_undoes_it() {
        let mut tab = tree_tab(vec![entry("logs", true, 0), entry("cache", true, 0)]);
        open(&mut tab, "logs", vec![entry("old", true, 0)]);
        open(&mut tab, "logs/old", vec![entry("2024.log", false, 1)]);
        refresh(&mut tab);
        assert!(
            has(&tab.tree.shared().rows, 3, "logs/old/2024.log"),
            "refresh built it"
        );
        tab.tree.fold_all();
        refresh(&mut tab);
        assert_eq!(
            shape(&tab.tree.shared().rows),
            vec![(0, ""), (1, "cache"), (1, "logs")],
            "every directory folded, the pane's own folder left showing"
        );
        tab.tree.unfold_all();
        refresh(&mut tab);
        assert!(
            tab.tree.shared().collapsed.is_empty(),
            "and back to nothing folded"
        );
        assert!(has(&tab.tree.shared().rows, 3, "logs/old/2024.log"));
    }

    #[test]
    fn refresh_rebuilds_once_per_stamp_and_the_painter_reads_the_cache() {
        // §7's contract in one test: the order is data on the tab, and a second `refresh` with no
        // stamp in between is a no-op — the frame cost of the mode must stay a borrow.
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        refresh(&mut tab);
        let first = tab.tree.shared().rows.clone();
        refresh(&mut tab);
        assert_eq!(tab.tree.shared().rows, first, "no stamp, no rebuild");
        open(&mut tab, "logs", vec![entry("today.log", false, 1)]);
        refresh(&mut tab);
        assert_ne!(
            tab.tree.shared().rows,
            first,
            "a node opened is a new order"
        );
        assert!(has(&tab.tree.shared().rows, 2, "logs/today.log"));
    }

    #[test]
    fn a_frame_handle_sees_the_order_it_painted_and_no_later_mutation() {
        // §7's safety, which is the whole reason the shared state is an `Arc` and not a plain
        // field: `RowOrder` holds the handle for a frame, the tab then mutates (a fold, a page, a
        // node opened), and the frame must still be looking at the rows it is drawing — not at a
        // half-written order, and not at a `Vec` that moved.
        let mut tab = tree_tab(vec![entry("logs", true, 0), entry("cache", true, 0)]);
        refresh(&mut tab);
        let frame = Arc::clone(tab.tree.shared());
        let painted = frame.rows.clone();
        // Every mutation the mode has, while that handle is alive.
        tab.tree.toggle("logs");
        open(&mut tab, "cache", vec![entry("deep.bin", false, 9)]);
        tab.set_page(tab.entries.clone());
        tab.note_sizes_changed();
        assert_eq!(
            frame.rows, painted,
            "the borrowed order did not move under the frame that cloned it"
        );
        assert_eq!(
            frame.kids.len(),
            0,
            "and neither did the opened nodes it resolved rows through"
        );
        // The *stamp* is what the mutations left behind; the new order arrives with the rebuild.
        assert!(tab.tree.is_dirty(), "and the rebuild was asked for");
        refresh(&mut tab);
        let now = tab.tree.shared();
        assert_ne!(now.rows, painted, "the tab's order is a new build");
        assert!(
            now.rows
                .iter()
                .any(|row| row.key == "cache/deep.bin" && row.depth == 2),
            "the opened node's child is a row now"
        );
        assert!(
            now.rows
                .iter()
                .find(|row| row.key == "logs")
                .is_some_and(|row| row.folded),
            "and the fold landed"
        );
    }

    #[test]
    fn two_tabs_do_not_share_a_fold_because_a_clone_copies_then_diverges() {
        // `Arc` sharing is an optimisation, not a channel: `Tab::clone` (and the duplicate's fresh
        // tree aside), a page swap, a sort — none of them may let one tab's fold reach another's.
        let mut a = tree_tab(vec![entry("logs", true, 0)]);
        refresh(&mut a);
        let mut b = a.clone();
        a.tree.toggle("logs");
        assert!(
            b.tree.shared().collapsed.is_empty(),
            "the clone kept its own folds"
        );
        assert!(a.tree.is_folded("logs"), "and the original kept its own");
        // And the shared handle a frame took from `b` is untouched by `a`'s fold, which is the same
        // claim from the painter's side.
        let frame = Arc::clone(b.tree.shared());
        b.tree.toggle("logs");
        assert!(
            frame.collapsed.is_empty(),
            "a frame never sees a fold it did not ask for"
        );
    }

    #[test]
    fn an_append_rewrites_one_node_and_leaves_the_others_handle_alone() {
        // `append_kids` clones the *node* it appends to, not every node: two `Arc` handles, one
        // before and one after, must disagree about exactly the node that was appended to.
        let mut tab = tree_tab(vec![entry("a", true, 0), entry("b", true, 0)]);
        open(&mut tab, "a", vec![entry("a1", false, 1)]);
        open(&mut tab, "b", vec![entry("b1", false, 1)]);
        let before = Arc::clone(tab.tree.shared());
        tab.tree.append_kids("a", &[entry("a2", false, 2)], None, 2);
        assert_eq!(
            before
                .kids
                .get("a")
                .map(|kids| kids.entries.len())
                .unwrap_or_default(),
            1,
            "the handle taken before the append still sees one child"
        );
        assert_eq!(
            tab.tree
                .shared()
                .kids
                .get("a")
                .map(|kids| kids.entries.len())
                .unwrap_or_default(),
            2,
            "the tab sees the appended page"
        );
        assert!(
            Arc::ptr_eq(
                before.kids.get("b").expect("b is open"),
                tab.tree.shared().kids.get("b").expect("b is still open")
            ),
            "and `b`'s listing was never copied at all — the append touched one node"
        );
    }

    #[test]
    fn a_truncated_node_emits_one_more_row_and_a_full_node_does_not() {
        // §11/D9. A node whose page ran out gets one row that says so, at its children's level,
        // owned by the node; a node that came back whole gets nothing.
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        let kids = TreeKids::new(
            Arc::new(vec![entry("a.txt", false, 1), entry("b.txt", false, 2)]),
            5,
            Some(zenman_core::cursor::Cursor(2)),
        );
        tab.tree.note_kids("logs".into(), kids);
        let rows = build(&tab);
        let more = rows
            .iter()
            .find(|row| row.is_more)
            .expect("the truncated node says so");
        assert_eq!(more.parent, "logs", "the node whose listing it truncates");
        assert_eq!(more.depth, 2, "at its children's level, not its own");
        assert_eq!(more.name, "\u{2026} and 3 more items in logs");
        assert_eq!(
            more.bytes,
            Some(3),
            "the count rides the row the painter reads"
        );
        assert!(!more.is_dir && !more.has_children, "no triangle, no folder");
        assert_eq!(
            rows.iter().filter(|row| row.is_more).count(),
            1,
            "one row per truncated node, after its loaded children"
        );
        assert_eq!(
            shape(&rows),
            vec![
                (0, ""),
                (1, "logs"),
                (2, "logs/b.txt"),
                (2, "logs/a.txt"),
                (2, "logs/\u{0}more"),
            ],
            "the more row is last, below the children it stands for"
        );
        // Fully loaded: no row.
        let mut full = tree_tab(vec![entry("logs", true, 0)]);
        full.tree.note_kids(
            "logs".into(),
            TreeKids::new(Arc::new(vec![entry("a.txt", false, 1)]), 1, None),
        );
        assert!(
            !build(&full).iter().any(|row| row.is_more),
            "a node the engine finished has nothing to say"
        );
    }

    #[test]
    fn a_folded_truncated_node_hides_its_more_row_and_the_root_never_gets_one() {
        // §11 twice over: the row belongs to an *open* node (a folded one shows no children, so it
        // shows no "more" either), and the root's own truncation is Go's paging banner, never a
        // second control for one folder.
        let mut tab = tree_tab(vec![entry("logs", true, 0)]);
        tab.tree.note_kids(
            "logs".into(),
            TreeKids::new(
                Arc::new(vec![entry("a.txt", false, 1)]),
                9,
                Some(zenman_core::cursor::Cursor(1)),
            ),
        );
        assert!(build(&tab).iter().any(|row| row.is_more));
        tab.tree.toggle("logs");
        assert!(
            !build(&tab).iter().any(|row| row.is_more),
            "folded: the row went with the children"
        );
        // The root, truncated: `has_more` is the banner's business.
        let mut root = tree_tab(vec![entry("a.txt", false, 1)]);
        root.has_more = true;
        assert!(
            !build(&root).iter().any(|row| row.is_more),
            "the root keeps the banner (§11), so it gets no more row"
        );
    }

    #[test]
    fn a_lower_bound_total_rides_the_row_it_belongs_to() {
        // §10's `~`, as the builder sees it: the flag lives in `Tab::sizes_partial` beside the number,
        // and only the row whose *own* path is in that set is painted partial — a lower bound on
        // `logs` must not mark `cache`, and must not mark a file, whose bytes are its own `lstat`.
        let mut tab = tree_tab(vec![
            entry("logs", true, 0),
            entry("cache", true, 0),
            entry("a.txt", false, 7),
        ]);
        measure(&mut tab, "logs", 100);
        measure(&mut tab, "cache", 200);
        let partial = tab
            .path
            .join_rel("logs")
            .expect("a fixture path joins")
            .host_abs()
            .expect("a host tab");
        tab.sizes_partial.insert(partial);
        let rows = build(&tab);
        let at = |key: &str| {
            rows.iter()
                .find(|row| row.key == key)
                .unwrap_or_else(|| panic!("{key} is not a row"))
        };
        assert!(at("logs").partial, "the row whose number is a lower bound");
        assert!(!at("cache").partial, "its sibling is not");
        assert!(!at("a.txt").partial, "and a file never is (§1.7)");
        assert!(
            !rows[0].partial,
            "nor the root row, whose own path is not in the set"
        );
        // The root row reads its own flag, the same lookup the children get.
        measure(&mut tab, "", 400);
        let root_partial = tab.path.host_abs().expect("a host tab");
        tab.sizes_partial.insert(root_partial);
        assert!(
            build(&tab)[0].partial,
            "§5's root row is a row like any other"
        );
    }

    #[test]
    fn the_tree_sorts_by_its_own_spec_and_not_by_the_tabs() {
        // §9/D7: `Tab::sort` is the *listing's* order and the engine's request; the tree's order is
        // the one in `TreeShared`. Entering the mode therefore has to bring its own default —
        // biggest first — and a header click moves the rows without moving the tab's spec.
        let mut tab = tree_tab(vec![entry("big", false, 4000), entry("mid", false, 500)]);
        assert_eq!(
            tab.tree.sort(),
            SortSpec {
                column: SortColumn::Size,
                descending: true,
            },
            "the mode's default order, without anyone setting it"
        );
        tab.sort = SortSpec {
            column: SortColumn::Name,
            descending: false,
        };
        assert_eq!(
            names(&build(&tab)),
            vec!["tree", "big", "mid"],
            "the listing's own sort is not read by the builder (§9)"
        );
        // A header click: same column flips the direction, a new column starts ascending.
        tab.tree.set_sort(SortColumn::Size);
        assert!(
            !tab.tree.sort().descending,
            "the second click on the column already in play reverses it, as the listing's does"
        );
        assert_eq!(
            names(&build(&tab)),
            vec!["tree", "mid", "big"],
            "and the rows follow the arrow"
        );
        tab.tree.set_sort(SortColumn::Name);
        assert_eq!(
            tab.tree.sort(),
            SortSpec {
                column: SortColumn::Name,
                descending: false,
            },
            "a fresh column starts ascending (Go's rule, `api/dir.go:121-124`)"
        );
        assert!(
            tab.tree.take_dirty(),
            "and a sort is §7's *sort* stamp: the order changed, nothing was fetched"
        );
    }
}

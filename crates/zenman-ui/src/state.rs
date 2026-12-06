//! UI state ownership (plan §4.3 + §5.7 `state.rs` row).
//!
//! Two deliberate departures from the plan text, both forced by what step 4 actually shipped:
//!
//! * `PaneSlot` / `LayoutMode` / `ViewMode` / `GroupColor` are **re-exported from
//!   `zenman_core::store::config`**, not redefined here. They are persisted values (the Go
//!   `config.json` migrates into them), so a second enum would be a second truth; the plan's
//!   `FlatMode` and `Quad` live nowhere in that table because Go never had them, and inventing a
//!   wire spelling here would break byte-compat. `ViewMode::Flat` is the plan's `FlatMode::Mixed`
//!   (core added it in step 4 with that reasoning); the quad grid is *shell* state, not config —
//!   see [`AppModel::layout`]'s field doc for how the two relate.
//! * `AppModel::tab_index` is a method, not a stored field: nothing in steps 7-8 mutates tabs
//!   during a frame, and a stale index is exactly the bug a stored mirror invites. Step 9+ can
//!   promote it to a cached field if a profile says it must.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use zenman_core::entry::DirPage;
use zenman_core::error::CoreError;
use zenman_core::metrics::FileSizes;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::session::Origin;
use zenman_core::store::config::SortSpec;

use serde::{Deserialize, Serialize};

use crate::widgets::virtual_list::ScrollState;
use crate::widgets::virtual_list::SelKind;

pub use zenman_core::store::config::{GroupColor, LayoutMode, PaneSlot, ViewMode};

/// A tab's identity for the life of the session. `newtype over u64`, allocated by
/// [`AppModel::next_tab_id`]; the plan's `TabId` is the same idea (it is *not* an `Origin` — a tab
/// outlives every job it started).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(pub u64);

/// The listing's flat (recursive) view mode.
///
/// **Plan correction.** §5.8 calls this `FlatMode` and §5.7's `state.rs` row lists it among the
/// `zenman_core::store::config` re-exports; the config enum is `ViewMode` and its `Flat` variant is
/// the *persisted* "is this tab a flat listing" answer (`docs/contracts.md` deviation ledger row 4:
/// Go stored `viewMode: "flat"`). The four-way answer Go kept in `tab.flatViewMode` was never in its
/// config at all, so it has no wire spelling and belongs to the shell. `ViewMode::Flat` therefore
/// stays the persisted value and this is the live one; [`FlatMode::from_view`] maps between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlatMode {
    /// An ordinary directory listing.
    #[default]
    Off,
    /// Every descendant, directories among them (Go's `mixed`).
    Mixed,
    /// Every descendant, files only (Go's `mixed_no_folders`).
    MixedNoFolders,
    /// Every descendant, files only, grouped under their directory (Go's `grouped`).
    Grouped,
}

impl FlatMode {
    /// The persisted spelling of this mode (`Flat` is "some flat mode", whichever the tab chose).
    #[must_use]
    pub const fn to_view(self) -> ViewMode {
        match self {
            Self::Off => ViewMode::List,
            Self::Mixed | Self::MixedNoFolders | Self::Grouped => ViewMode::Flat,
        }
    }

    /// The live mode a persisted value restores. The stored enum cannot tell the three flat modes
    /// apart, so a migrated session comes back in Go's own default, `mixed`.
    #[must_use]
    pub const fn from_view(view: ViewMode) -> Self {
        match view {
            ViewMode::Flat => Self::Mixed,
            ViewMode::List | ViewMode::Grid => Self::Off,
        }
    }

    /// `true` when the listing is recursive, i.e. when rows carry a `rel_path`.
    #[must_use]
    pub const fn is_flat(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// The navigation bar's recursive-listing rows: `(mode, label, tooltip)`, in Go's own words
    /// (`main.js`'s flat-view dropdown: *mixed*, *mixed_no_folders*, *grouped*) with the mode Go's
    /// plain listing had and its dropdown could not go back to.
    #[must_use]
    pub const fn rows() -> [(Self, &'static str, &'static str); 4] {
        [
            (
                Self::Off,
                "This folder",
                "List only the files and folders of this directory",
            ),
            (
                Self::Mixed,
                "Mixed",
                "List every entry under this directory, folders among them",
            ),
            (
                Self::MixedNoFolders,
                "No folders",
                "List every file under this directory, without the folder rows",
            ),
            (
                Self::Grouped,
                "Grouped",
                "The recursive listing, grouped by its own folder",
            ),
        ]
    }

    /// The mode's own word, for a tooltip that has to say what is current.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "this folder",
            Self::Mixed => "mixed",
            Self::MixedNoFolders => "no folders",
            Self::Grouped => "grouped",
        }
    }

    /// The **engine's** spelling of this mode — the value that goes into
    /// [`ListDir::flat`](zenman_core::services::dirs::ListDir::flat), and into
    /// [`DirCacheKey`](zenman_core::services::dirs::DirCacheKey) with it.
    ///
    /// `Grouped` maps to core's `Mixed`, not to its `Grouped`: Go asked for the two with *the same
    /// request* (`navigation.js:92-97`, where `mixed` and `grouped` both produce `flat=true`), the
    /// walk is identical, and the grouping is a shell-side render over `rel_path` — which is what
    /// [`crate::panels::file_pane::RowOrder`] does with it. Sharing the mode therefore shares the
    /// cache entry, which is the parity answer: two panes, one walk. (Core's own `Grouped` arm
    /// behaves the same way; the shell simply never needs to name it.)
    #[must_use]
    pub const fn to_core(self) -> zenman_core::services::dirs::FlatMode {
        match self {
            Self::Off => zenman_core::services::dirs::FlatMode::Off,
            Self::Mixed | Self::Grouped => zenman_core::services::dirs::FlatMode::Mixed,
            Self::MixedNoFolders => zenman_core::services::dirs::FlatMode::MixedNoFolders,
        }
    }
}

/// A tab's selection (plan §4.3 `sel` + `anchor`, §5.8's `PaneModel::sel`).
///
/// Keyed by the row's *listing-relative path* rather than by index, so a page swap or a reload
/// cannot move the selection (plan F21 — Go re-sorted and re-assigned indexes and lost it).
///
/// `origin` is the anchor a shift-range extends from, and it is stored as a **key, not an index**:
/// that is the "origin-preserving" half of plan §7 row 8. Go kept `anchorPath` (a path) for exactly
/// this reason; an index anchor would point at a different file after a reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// The selected row keys.
    keys: BTreeSet<String>,
    /// The row a range extends from, by key.
    origin: Option<String>,
}

impl Selection {
    /// An empty selection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The selected keys, in sort order (a `BTreeSet`).
    #[must_use]
    pub fn keys(&self) -> &BTreeSet<String> {
        &self.keys
    }

    /// The range anchor, if one was ever set.
    #[must_use]
    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    /// `true` when `key` is selected.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    /// The number of selected rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// `true` when nothing is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Forget the selection but keep the anchor (Go's `Esc` cleared the marks, not the anchor).
    pub fn clear(&mut self) {
        self.keys.clear();
    }

    /// Forget everything.
    pub fn reset(&mut self) {
        self.keys.clear();
        self.origin = None;
    }

    /// The anchor's index in the visual order, if it is still part of it.
    ///
    /// A linear scan: it runs on a shift-click, not per frame, and the order is a closure because
    /// the *pane* is what knows how a visual row maps to a row key (plan §5.8).
    #[must_use]
    pub fn origin_index<'a>(
        &self,
        len: usize,
        key_at: impl Fn(usize) -> Option<&'a str>,
    ) -> Option<usize> {
        let origin = self.origin.as_deref()?;
        (0..len).find(|ix| key_at(*ix) == Some(origin))
    }

    /// Apply one click (`Single`/`Add`/`Range`/`RangeAdd`, plan §5.8's `SelKind`).
    ///
    /// The semantics are Go's `handleItemClick` (`file-list.js:475-516`) with one fix: a range
    /// whose anchor has vanished becomes a plain selection instead of silently toggling, and the
    /// anchor always points at a real row.
    pub fn apply<'a>(
        &mut self,
        kind: SelKind,
        ix: usize,
        len: usize,
        key_at: impl Fn(usize) -> Option<&'a str>,
    ) {
        let Some(key) = key_at(ix).map(str::to_string) else {
            return;
        };
        match kind {
            SelKind::Single => {
                self.keys.clear();
                self.keys.insert(key.clone());
                self.origin = Some(key);
            }
            SelKind::Add | SelKind::Drop => {
                if !self.keys.remove(&key) {
                    self.keys.insert(key.clone());
                }
                self.origin = Some(key);
            }
            SelKind::Range | SelKind::RangeAdd => {
                let from = self.origin_index(len, &key_at);
                let Some(from) = from else {
                    self.keys.clear();
                    self.keys.insert(key.clone());
                    self.origin = Some(key);
                    return;
                };
                if kind == SelKind::Range {
                    self.keys.clear();
                }
                let (lo, hi) = if from <= ix { (from, ix) } else { (ix, from) };
                for index in lo..=hi {
                    if let Some(row) = key_at(index) {
                        self.keys.insert(row.to_string());
                    }
                }
                // Go leaves `anchorPath` where it was, and so does the port: repeated shift-clicks
                // extend from the same origin.
            }
        }
    }

    /// Fold a right-click on the row `ix` into the selection.
    ///
    /// The rule is Go's `handlePaneContextMenu` (`file-list.js:19-27`), which called `selectPath`
    /// **only when the row was not already selected**: a row inside the current selection leaves it
    /// untouched, so the multi-selection a ctrl-click ladder built is what the menu acts on. A row
    /// outside it becomes the whole selection — the menu has to have *some* subject, and the pointer
    /// has just named it. Either way the row ends up selected, which is why the same call serves the
    /// two-finger-open and the left-click-then-menu workflows.
    ///
    /// Returns `false` when `ix` is not a row of the order, which changes nothing.
    pub fn fold_right_click<'a>(
        &mut self,
        ix: usize,
        key_at: impl Fn(usize) -> Option<&'a str>,
    ) -> bool {
        let Some(key) = key_at(ix) else {
            return false;
        };
        if self.keys.contains(key) {
            // Already in: the set and the range anchor both stay exactly where the last click left them.
            return true;
        }
        self.keys.clear();
        self.keys.insert(key.to_string());
        self.origin = Some(key.to_string());
        true
    }

    /// Select one key, by name, and make it the range anchor.
    ///
    /// The index-taking [`Self::apply`] is the right seam for a click, because the row the pointer
    /// landed on *is* its index in the visual order. A reveal names a key instead — the row may be
    /// inside a folded group, where the order has no index for it at all.
    pub fn select_key(&mut self, key: &str) {
        self.keys.clear();
        self.keys.insert(key.to_string());
        self.origin = Some(key.to_string());
    }

    /// Select every row of the visual order (Go's `selectAll`, `file-list.js:679-691`).
    pub fn select_all<'a>(&mut self, len: usize, key_at: impl Fn(usize) -> Option<&'a str>) {
        for index in 0..len {
            if let Some(key) = key_at(index) {
                self.keys.insert(key.to_string());
            }
        }
        if self.origin.is_none() {
            self.origin = key_at(0).map(str::to_string);
        }
    }

    /// Select nothing, keeping the anchor.
    pub fn select_none(&mut self) {
        self.keys.clear();
    }

    /// Forget rows that are no longer in the listing (plan F21's second half, after a reload).
    /// Adopt the keys of a reloaded listing that still exist (plan F21's second half).
    pub fn retain<'a>(&mut self, len: usize, key_at: impl Fn(usize) -> Option<&'a str>) {
        let alive: BTreeSet<String> = (0..len)
            .filter_map(|ix| key_at(ix).map(str::to_string))
            .collect();
        self.keys.retain(|key| alive.contains(key));
        if self
            .origin
            .as_ref()
            .is_some_and(|origin| !alive.contains(origin))
        {
            self.origin = None;
        }
    }
}

/// One tab: a directory, a selection, a pending-job set (plan §4.3's field list).
#[derive(Clone, Debug)]
pub struct Tab {
    /// Identity.
    pub id: TabId,
    /// The listed directory, in store coordinates (plan §4.2: an archive member is a `FsPath` too).
    pub path: FsPath,
    /// Display title (the basename, or the store label; step 8 owns its exact wording).
    pub title: String,
    /// Back/forward stack, no depth cap (Go parity: `history.go` grew without bound).
    pub history: Vec<FsPath>,
    /// Cursor into `history`; `history.len()` means "not in history" until the first navigation.
    pub hist_ix: usize,
    /// The selection — keyed by row key, never by index, so a reload cannot lose it
    /// (plan F21's first half), and carrying the range anchor (its *origin*).
    pub sel: Selection,
    /// Per-directory selection memory (plan §4.3: the reason a tab that went away and came back
    /// still remembers what was picked).
    pub sel_by_path: BTreeMap<String, Selection>,
    /// List or grid.
    pub view: ViewMode,
    /// The flat (recursive) listing mode of this tab (plan §5.8's `flat`).
    pub flat: FlatMode,
    /// The column order the rows are shown in. A header click changes this *and re-sorts the loaded
    /// rows*, which is the plan's "without a refetch" rule.
    pub sort: SortSpec,
    /// The flat listing's collapsed groups, by directory key (Go's `collapsedFileGroups`).
    pub collapsed_groups: BTreeSet<String>,
    /// The scroller's state (plan §5.8's `scroll: &mut ScrollState`).
    pub scroll: ScrollState,
    /// The current page; shared, never cloned per frame (plan §4.3 rule 1).
    pub entries: Arc<DirPage>,
    /// The directory rows this tab has resolved from the engine's size cache, keyed by the row's
    /// **absolute path** (`docs/size-cache-design.md` §10.2).
    ///
    /// A map and not a `Vec` aligned to the page, because alignment *is* the failure mode: a page
    /// is built in four places and `append_page` extends `entries` in place, so a parallel vector
    /// silently keeps the previous page's answers next to the new rows — a wrong number, not a
    /// crash. Keyed by path, a row that moved still gets its own size.
    ///
    /// **Absent means unknown**, never zero: the shell inserts a row only when the engine had one,
    /// so a key that is not here renders `--` (`entry_row::UNKNOWN_SIZE`). That is why a re-list
    /// clears what it re-resolves rather than keeping the old numbers — an entry left over from
    /// before a `DirChanged` is a number for bytes that are gone.
    ///
    /// It is a *cache of the engine's answer* and nothing more, which is why the refresh pass
    /// ([`ZenApp::resolve_tab_sizes`](crate::app::ZenApp::resolve_tab_sizes)) re-reads every row it
    /// holds rather than only the ones it lacks: §2's "presence means believed" has to hold in this
    /// layer too, or the UI paints a total the engine threw away (§10.4, review finding 1).
    pub sizes: BTreeMap<AbsPath, FileSizes>,
    /// `true` when the tab's rows must be re-read from the size cache before they are painted
    /// (§10.4): set when a page lands and when a walk finishes, cleared by the resolve pass in
    /// `ZenApp::resolve_tab_sizes`. A frame never asks the engine on behalf of one row.
    pub sizes_stale: bool,
    /// The size walks this tab asked for and has not heard back about, by job (§11.2).
    ///
    /// Two jobs, not one: `Folder size` on a multi-selection starts one walk per directory, and a
    /// hold on a **child** of a running walk is deliberately allowed to overlap (§11.2's last
    /// bullet — the two walks prune on each other's rows, worst case duplicate work on one subtree).
    /// What it does refuse is the *same* directory twice: the row is the key, so a second hold on a
    /// directory already being measured adds nothing and is dropped.
    ///
    /// Keyed by job because that is what the terminal event names: `JobFinished` carries the id, and
    /// only the id distinguishes "this walk is over" from "some other walk on the same tab is
    /// over". Cleared there (`jobs_ui::route`), so a failed walk cannot wedge the door shut.
    pub pending_size: BTreeMap<zenman_core::jobs::JobId, AbsPath>,
    /// Row count of the whole listing (the page's own `total_count`, mirrored for cheap reads).
    pub total: usize,
    /// Next-page cursor, `None` when everything is loaded.
    pub has_more: bool,
    /// The tab group this tab belongs to, if any. The **identity**, never the colour: what a group is
    /// called, what it is painted and whether it is folded all live in [`Pane::groups`], so re-colouring
    /// a group is one field write and not a re-key of every member (design §2).
    pub group: Option<GroupId>,
    /// A `load-more` page is in flight.
    pub loading_more: bool,
    /// The page size this tab asked for (the banner quotes it; the shell sets it from
    /// `Limits::dir_page_default`).
    pub page_size: usize,
    /// The listing's error, shown *in this tab only* (plan §5.6: Go showed the last error
    /// globally). `Arc` because `CoreError` is not `Clone` (plan §9.2 step-3 fact) and the event
    /// hands out `Arc<CoreError>` — the plan's `Option<CoreError>` cannot be filled from one.
    pub error: Option<Arc<CoreError>>,
    /// Jobs asked of this tab, by origin — the correlation record (plan §4.3's correlation rule).
    pub pending: BTreeSet<Origin>,
    /// The row a drag started on this frame, `None` when nothing is being dragged. Step 9's
    /// `DockContent::resolve_drag` reads it to build the payload; the pane records it from
    /// `RowEvent::DndGrab` (plan §5.8's `DndGrab{ix}`).
    pub drag_row: Option<usize>,
    /// The row <kbd>F2</kbd> put into rename, by **row key** (never an index: a reload must not
    /// move the editor onto another file — the same reason [`Tab::sel`] is keyed). Step 10a's
    /// `Command::Rename` sets it; the in-cell editor of step 10c is the consumer that must clear it
    /// (commit) or reset it to `None` (cancel).
    pub rename_target: Option<String>,
    /// The live in-cell rename editor for `rename_target` (step 10c). `None` until the row it names
    /// has been painted, because the editor is *the row's* — it has no rect before the row does.
    pub rename_editor: Option<RenameEditor>,
}

impl Tab {
    /// A tab on `path` with an empty page (step 8 fills it via `page_dir` + `DirPageReady`).
    #[must_use]
    pub fn new(id: TabId, path: FsPath, title: impl Into<String>) -> Self {
        let title = title.into();
        let empty = Arc::new(empty_page(path.clone()));
        Self {
            id,
            path: path.clone(),
            title,
            // The trail *includes* the path the tab starts on, so `hist_ix` always addresses the
            // current entry (step 13b: that is what makes `go_forward` able to return anything).
            history: vec![path],
            hist_ix: 0,
            sel: Selection::new(),
            sel_by_path: BTreeMap::new(),
            view: ViewMode::default(),
            flat: FlatMode::default(),
            sort: SortSpec::DEFAULT_SORT,
            collapsed_groups: BTreeSet::new(),
            scroll: ScrollState::default(),
            entries: empty,
            sizes: BTreeMap::new(),
            sizes_stale: false,
            pending_size: BTreeMap::new(),
            total: 0,
            has_more: false,
            group: None,
            loading_more: false,
            page_size: DEFAULT_PAGE_SIZE,
            drag_row: None,
            rename_target: None,
            rename_editor: None,
            error: None,
            pending: BTreeSet::new(),
        }
    }

    /// A copy of this tab under a new id — Go's `duplicateTab` (`tabs.js:365-367`). The *view* travels
    /// (`view`, `flat`, `sort`, colour) because duplicating a red grid tab is how you make a second red
    /// grid tab; the listing, selection, scroll, history and group-collapse set do not, because the
    /// duplicate refetches and a copied page would be stale the moment either tab refreshed.
    #[must_use]
    pub fn duplicate(&self, id: TabId) -> Self {
        let mut tab = Self::new(id, self.path.clone(), self.title.clone());
        tab.view = self.view;
        tab.flat = self.flat;
        tab.sort = self.sort;
        tab.group = self.group;
        tab
    }
}

/// A page with no rows, the starting value of a tab before its first listing (step 8 swaps in the
/// real page; the type is `DirPage`, not `Option`, exactly as plan §4.3 requires).
#[must_use]
pub fn empty_page(path: FsPath) -> DirPage {
    DirPage {
        path,
        entries: Vec::new(),
        cursor: zenman_core::cursor::Cursor(0),
        has_more: false,
        total_count: 0,
        loaded_so_far: 0,
    }
}

/// One dock pane: its tabs, the active one, the MRU ring, in-flight refreshes (plan §4.3).
#[derive(Clone, Debug, Default)]
pub struct Pane {
    /// Tabs, left to right.
    pub tabs: Vec<Tab>,
    /// Index into `tabs` (clamped by every mutation; `Pane::active_tab` never panics on it).
    pub active: usize,
    /// Most-recently-used **tab** ring, head = the tab on screen. What the <kbd>Ctrl+Tab</kbd> panel
    /// lists, in [`Pane::recent_tabs`] (`docs/tab-switcher-design.md` §3).
    pub mru: std::collections::VecDeque<TabId>,
    /// Most-recently-used **group** ring, head = the group of the shown tab. What the <kbd>Alt+Z</kbd>
    /// panel lists ([`Pane::recent_groups`], `docs/tab-switcher-design.md` §3): a group is recent when a
    /// tab inside it was shown, and a tab with **no** group never touches this ring.
    pub group_mru: std::collections::VecDeque<GroupId>,
    /// This pane's tab groups, in creation order. An entry exists **iff** at least one tab names it
    /// ([`Pane::prune_groups`]) — see the invariants at the head of the group algebra.
    pub groups: Vec<TabGroup>,
    /// The tabs the strip has multi-selected (right-click acts on all of them, and so does
    /// <kbd>New Tab Group</kbd>). Ids, because a reorder must not move the selection onto another tab.
    pub tab_sel: BTreeSet<TabId>,
    /// The anchor a <kbd>Shift</kbd>-click ranges from.
    pub tab_sel_anchor: Option<TabId>,
    /// Refreshes in flight. **Not a bool**: two refreshes in one pane must not clear each other's
    /// spinner nor hang one (plan §4.3).
    pub loading: BTreeSet<Origin>,
    /// The address field is open (plan §5.8's breadcrumb row; the pane owns it, Go owned one per
    /// pane too).
    pub address_editing: bool,
    /// Its buffer.
    pub address_buffer: String,
    /// The tab strip's overflow list is open.
    pub tabs_overflow_open: bool,
    /// How far the pane's tab strip is scrolled, in points of its own content
    /// ([`crate::panels::tab_bar::StripLayout::range`]). The wheel over the strip is what moves it, and
    /// the strip is what clamps it, so a closed tab can leave it pointing past the end for one frame
    /// only. Not saved: a scroll is not a session.
    pub tabs_scroll: f32,
    /// The tab the strip last laid out with a *reveal*. A different one is a reason to scroll: a
    /// select, a new tab, a switcher commit, a close that moved the shown tab next door.
    pub tabs_reveal: Option<TabId>,
    /// The right-button size-hold in flight in this pane (`docs/size-cache-design.md` §11.1).
    ///
    /// Per **pane**, not per tab: the hold is pointer state, and the tab it was armed on is part of
    /// the armed identity, so a tab switch cannot leave a live timer behind for a row the user is no
    /// longer looking at. Not saved: a hold is not a session.
    pub hold: crate::panels::file_pane::Hold,
}

impl Tab {
    /// The key a row is selected by: its listing-relative path, which is its name in an ordinary
    /// directory and its `a/b/c.txt` in a flat one (where names repeat).
    #[must_use]
    pub fn row_key(entry: &zenman_core::entry::FileEntry) -> &str {
        if entry.rel_path.is_empty() {
            &entry.name
        } else {
            &entry.rel_path
        }
    }

    /// Move the tab to `path`: the history grows (no depth cap, Go parity) and any forward entries
    /// the user had gone back past are truncated (plan §5.8's breadcrumb Done-when).
    ///
    /// Returns the previous path, which is what the caller stores in the per-directory selection
    /// memory before the view changes.
    pub fn navigate_to(&mut self, path: FsPath, title: impl Into<String>) -> Option<FsPath> {
        let previous = self.path.clone();
        // Anything the user had gone *forward* past is gone: a new navigation from the middle of
        // the trail truncates it (plan §5.8's breadcrumb Done-when). `hist_ix + 1` keeps the current
        // entry, which is the last thing the forward step may return to.
        self.history.truncate(self.hist_ix + 1);
        if previous != path {
            self.history.push(path.clone());
        }
        self.hist_ix = self.history.len().saturating_sub(1);
        self.title = title.into();
        self.path = path;
        self.sel.reset();
        self.scroll = ScrollState::default();
        self.collapsed_groups.clear();
        (previous != self.path).then_some(previous)
    }

    /// `true` when there is somewhere to go back to.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.hist_ix > 0
    }

    /// `true` when there is somewhere to go forward to.
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        self.hist_ix + 1 < self.history.len()
    }

    /// Step back one entry, returning the path to list.
    pub fn go_back(&mut self) -> Option<FsPath> {
        if !self.can_go_back() {
            return None;
        }
        self.hist_ix -= 1;
        let path = self.history.get(self.hist_ix).cloned()?;
        self.title = path.last_segment().unwrap_or("/").to_string();
        Some(path)
    }

    /// Step forward one entry, returning the path to list.
    pub fn go_forward(&mut self) -> Option<FsPath> {
        if !self.can_go_forward() {
            return None;
        }
        self.hist_ix += 1;
        let path = self.history.get(self.hist_ix).cloned()?;
        self.title = path.last_segment().unwrap_or("/").to_string();
        Some(path)
    }

    /// The row's own path in the tab's store — a host path in a plain directory, the **member**
    /// path in an archive listing (`/a/b.zip/inner/a.txt`). This is the currency clipboard, drag,
    /// paste and navigation speak: anything that must be able to name a member — [`Tab::row_abs`]
    /// cannot — uses this.
    ///
    /// The two stores spell `rel_path` differently and the join has to know which one it has:
    ///
    /// * host: `rel_path` is **listing**-relative (`EntryBuilder::build`,
    ///   `path.relative_to(&self.rel_base)`), and the listing root is the tab's directory, so the row
    ///   resolves against `self.path`; a plain (non-flat) listing leaves it empty and the name is the
    ///   whole relative path.
    /// * archive: `rel_path` is the member's path **inside the store** (`VirtualNode::to_entry`,
    ///   `api/archive_vfs.go:31`), which is already complete — resolving it against the listed
    ///   directory would double it (`/a/b.zip/inner` listing `a.txt`, joined, gives
    ///   `/a/b.zip/inner/inner/a.txt`), a path that exists nowhere. So it resolves against the store
    ///   root.
    #[must_use]
    pub fn row_fs(&self, entry: &zenman_core::entry::FileEntry) -> Option<FsPath> {
        let rel = if entry.rel_path.is_empty() {
            entry.name.as_str()
        } else {
            entry.rel_path.as_str()
        };
        if self.path.store.is_archive() {
            return FsPath::new(self.path.store.clone(), rel).ok();
        }
        self.path.join_rel(rel).ok()
    }

    /// The absolute **host** path a row points at. In an archive listing this is the *container* —
    /// [`FsPath::host_abs`] answers the archive file, never the member — so it must only serve
    /// genuinely-host callers: open / rename / delete / size lookups, all of which the UI refuses
    /// outright while the pane shows an archive. Anything that queues, drags or pastes a row uses
    /// [`Tab::row_fs`] instead.
    #[must_use]
    pub fn row_abs(&self, entry: &zenman_core::entry::FileEntry) -> Option<AbsPath> {
        let path = self.row_fs(entry)?;
        path.host_abs()
    }

    /// The directory rows whose size the tab does not know yet, in listing order (§10.2's batch).
    ///
    /// Two rules live here. **Files are never asked**: a file row's size is `lstat().st_size`, which
    /// the entry already carries (§1.7), so a page of plain files produces an empty list and the
    /// shell makes no cache call at all. **Archive tabs are never asked either**: an archive row's
    /// [`Tab::row_abs`] is the *container*, so keying members by it would give the whole zip one
    /// size — and §1.8 keeps archive rows at `--` regardless.
    ///
    /// Because the map holds only *known* rows, a row the engine did not have is asked again at the
    /// next landing — which is what lets a walk that finished after the page arrived show up
    /// without a re-list.
    #[must_use]
    pub fn unresolved_dir_rows(&self) -> Vec<AbsPath> {
        self.dir_rows()
            .into_iter()
            .filter(|path| !self.sizes.contains_key(path))
            .collect()
    }

    /// Every loaded **directory** row, whether the tab has a number for it or not — the batch a
    /// *refresh* asks with, and the difference between a pass that can correct a number and one
    /// that can only add them.
    ///
    /// [`Tab::unresolved_dir_rows`] is the right question for a page that just landed and the wrong
    /// one for a tab that already believes something: the row the engine deleted is exactly the row
    /// the map already holds, so a batch that skips the known rows cannot report the deletion, and
    /// §10.4's "a landing walk refreshes what is on screen" refreshes nothing that was on screen
    /// (review finding 1). The same two guards apply: no files, no archive tabs.
    #[must_use]
    pub fn loaded_dir_rows(&self) -> Vec<AbsPath> {
        self.dir_rows()
    }

    /// The listing's directory rows as absolute paths — the question both batches above ask, and
    /// the reason they cannot drift apart on the two guards (§1.7, §1.8).
    #[must_use]
    fn dir_rows(&self) -> Vec<AbsPath> {
        if matches!(self.path.store, zenman_core::path::VfsKind::Archive { .. }) {
            return Vec::new();
        }
        self.entries
            .entries
            .iter()
            .filter(|entry| entry.is_dir)
            .filter_map(|entry| self.row_abs(entry))
            .collect()
    }

    /// The selected rows' names, in listing order (the status bar's tooltip; Go's was insertion
    /// order, plan §5.8's fix).
    #[must_use]
    pub fn selected_names(&self) -> Vec<String> {
        self.entries
            .entries
            .iter()
            .filter(|entry| self.sel.contains(Self::row_key(entry)))
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// Rows of the whole listing that are not loaded yet.
    #[must_use]
    pub fn rows_left(&self) -> usize {
        self.total.saturating_sub(self.entries.entries.len())
    }

    /// Install a freshly listed page (plan §4.3: the tab's `Arc`, never its contents, is replaced).
    pub fn set_page(&mut self, page: Arc<DirPage>) {
        self.total = page.total_count;
        self.has_more = page.has_more;
        self.entries = page;
        self.error = None;
        self.scroll.reset_load_more();
        // A swap replaces every row, so every resolved size it carried is now a number for a row
        // that may not exist; the re-read starts empty (§10.2's "stale entry is a wrong number").
        self.sizes.clear();
        self.sizes_stale = true;
    }

    /// Replace the page *and* keep the selection honest (plan F21's second half): every key the new
    /// listing still has survives the swap — a reload, or a switch to a flat mode whose root rows
    /// carry the same keys — and the rows that vanished drop out. Scroll is not touched.
    pub fn set_page_keeping_selection(&mut self, page: Arc<DirPage>) {
        self.set_page(page);
        self.prune_selection();
    }

    /// Forget the selected rows this listing does not have. Called on a page *replacement*, never on
    /// an append, and keyed by row path — so a re-sort cannot prune anything (plan F21).
    pub fn prune_selection(&mut self) {
        let keys: Vec<&str> = self.entries.entries.iter().map(Self::row_key).collect();
        self.sel.retain(keys.len(), |ix| keys.get(ix).copied());
    }

    /// Append a `load-more` page (Go's `tab.loadedEntries.concat(data.entries)`).
    ///
    /// The one place a listing is copied, and it is copied on a page boundary, never per frame.
    pub fn append_page(&mut self, page: Arc<DirPage>) {
        let mut merged = (*self.entries).clone();
        merged.entries.extend(page.entries.iter().cloned());
        merged.cursor = page.cursor;
        merged.has_more = page.has_more;
        merged.total_count = page.total_count;
        merged.loaded_so_far = merged.entries.len();
        self.total = merged.total_count;
        self.has_more = merged.has_more;
        self.entries = Arc::new(merged);
        self.scroll.reset_load_more();
        // The rows already resolved keep their numbers (an append does not invalidate them); only
        // the newly arrived rows still need asking, which is what a `sizes_stale` pass resolves.
        self.sizes_stale = true;
    }

    /// Re-sort the loaded rows in place (the header click's "without a refetch", plan §5.8).
    pub fn resort(&mut self, sort: SortSpec) {
        self.sort = sort;
        let mut rows = (*self.entries).clone();
        zenman_core::services::sort::sort_entries(&mut rows.entries, sort);
        self.entries = Arc::new(rows);
    }
}

impl Pane {
    /// The shown tab, if the pane has one.
    #[must_use]
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs
            .get(self.active.min(self.tabs.len().saturating_sub(1)))
    }

    /// The shown tab, mutably.
    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let ix = self.active.min(self.tabs.len().saturating_sub(1));
        self.tabs.get_mut(ix)
    }

    /// Push a tab to the MRU ring, keeping the cap.
    pub fn touch_mru(&mut self, id: TabId) {
        self.mru.retain(|existing| *existing != id);
        self.mru.push_front(id);
        while self.mru.len() > MRU_CAP {
            self.mru.pop_back();
        }
    }

    /// Push a group to the recent-group ring — the twin of [`Pane::touch_mru`], same shape and the same
    /// cap, because <kbd>Alt+Z</kbd> lists this ring the same way <kbd>Ctrl+Tab</kbd> lists that one
    /// (`docs/tab-switcher-design.md` §3).
    pub fn touch_group_mru(&mut self, id: GroupId) {
        self.group_mru.retain(|existing| *existing != id);
        self.group_mru.push_front(id);
        while self.group_mru.len() > MRU_CAP {
            self.group_mru.pop_back();
        }
    }

    /// Re-touch **both** rings for whoever is on screen now.
    ///
    /// [`Pane::show`] is the ordinary writer, but three mutations move the screen *without* a `show`:
    /// [`Pane::close_tabs`] clamps onto the neighbour of the tab that died, and [`Pane::create_group`] /
    /// [`Pane::join_group`] / [`Pane::leave_group`] change which group the shown tab belongs to. Without
    /// this the rings would be a lie the panel then repeats — row 0 not the tab on screen
    /// (`docs/tab-switcher-design.md` §1.1), and the head of the group ring not its group (§3).
    fn sync_recency(&mut self) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let (id, group) = (tab.id, tab.group);
        self.touch_mru(id);
        if let Some(group) = group {
            self.touch_group_mru(group);
        }
    }

    /// The tabs in recently-used order: the ring first, then every tab that never earned a touch (a
    /// restored session, a tab whose ring entry was capped away) in strip order. Go's `getRecentTabs`
    /// (`frontend/js/state.js:73-92`) answers the same two-part question, and this is what both
    /// switcher panels list (`docs/tab-switcher-design.md` §3).
    #[must_use]
    pub fn recent_tabs(&self) -> Vec<TabId> {
        let mut recent: Vec<TabId> = self.mru.iter().copied().collect();
        let rest: Vec<TabId> = self
            .tabs
            .iter()
            .map(|tab| tab.id)
            .filter(|id| !recent.contains(id))
            .collect();
        recent.extend(rest);
        recent
    }

    /// Rebuild the group ring from the strip: every tab's group touched in strip order, the shown tab's
    /// group last so it lands at the head. A session restore replaces `tabs`/`groups` wholesale, which
    /// leaves the ring naming the *old* session's ids (`prune_groups` then empties it), and an empty
    /// ring would leave <kbd>Alt+Z</kbd> with a pane full of groups and nothing recent to say about them
    /// (`docs/tab-switcher-design.md` §3).
    pub fn rebuild_group_mru(&mut self) {
        let order: Vec<GroupId> = self
            .tabs
            .iter()
            .filter_map(|tab| tab.group)
            .chain(self.active_tab().and_then(|tab| tab.group))
            .collect();
        self.group_mru.clear();
        for group in order {
            self.touch_group_mru(group);
        }
    }

    /// The groups in recently-used order: the ring first, then the groups it does not name in creation
    /// order (`Pane::groups`) — the same two-part answer as [`Pane::recent_tabs`].
    #[must_use]
    pub fn recent_groups(&self) -> Vec<GroupId> {
        let mut recent: Vec<GroupId> = self.group_mru.iter().copied().collect();
        let rest: Vec<GroupId> = self
            .groups
            .iter()
            .map(|group| group.id)
            .filter(|id| !recent.contains(id))
            .collect();
        recent.extend(rest);
        recent
    }
}

// ------------------------------------------------------------------  tab groups (design §2)
//
// The algebra below is the only way a group changes. Everything the user can do — the strip's chip,
// the tab menu, a drag, a restart — ends up here, which is what keeps the four invariants true:
//
// 1. a group's members are **contiguous** in `Pane::tabs` (`Pane::compact`);
// 2. `Pane::groups` holds an entry **iff** at least one tab names it (`Pane::prune_groups`, and pruning
//    happens **before** compacting — compacting with a dangling id is the panic site);
// 3. `Pane::tab_sel` only holds ids of tabs this pane has;
// 4. a collapsed group still shows its **active** tab, so `Pane::active` is never a hidden index and
//    activation never has to edit `collapsed`.

/// One tab group of one pane.
///
/// A runtime identity, minted per shell by [`AppModel::next_group_id`] exactly like [`TabId`], and
/// persisted only as an opaque string ([`GroupId::to_store`]) because the strip, the menus, the hover
/// popup and a rename prompt all need to name a group without holding a borrow of the pane.
///
/// Colour is **not** identity: [`TabGroup`] carries both, and [`Pane::set_group_color`] can move a group
/// to another colour without any member having to change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(pub u64);

impl GroupId {
    /// The store spelling of this id — `g7`. Written into [`TabSession::group_id`]
    /// (`zenman_core::store::config`) and read back by [`GroupId::from_store`], which is what lets a
    /// restored session keep the ids it was saved with instead of dirtying itself (design §4).
    #[must_use]
    pub fn to_store(self) -> String {
        format!("g{}", self.0)
    }

    /// The id a stored string names, when this app wrote it. Anything else (`None`) is a hand-edited
    /// or foreign id and gets a fresh one.
    #[must_use]
    pub fn from_store(raw: &str) -> Option<Self> {
        let tail = raw.strip_prefix('g')?;
        if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        tail.parse::<u64>().ok().map(Self)
    }
}

/// One tab group: a label, a colour and a fold (`docs/tab-groups-design.md` §2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabGroup {
    /// Identity, minted per app by [`AppModel::next_group_id`].
    pub id: GroupId,
    /// The chip's text; **empty means "name it after the colour"**, which is why the label is derived
    /// ([`TabGroup::label`]) instead of defaulted — an unnamed group that gets re-coloured has to follow.
    pub name: String,
    /// The palette entry the chip and its members' accent bars paint with.
    pub color: GroupColor,
    /// Folded to the chip alone.
    pub collapsed: bool,
}

impl TabGroup {
    /// A group of `id` in `color`, unnamed and expanded.
    #[must_use]
    pub fn new(id: GroupId, color: GroupColor) -> Self {
        Self {
            id,
            name: String::new(),
            color,
            collapsed: false,
        }
    }

    /// What the chip says: the user's name, or the colour's own word while it has none.
    #[must_use]
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            self.color.name()
        } else {
            &self.name
        }
    }

    /// `true` when this group is the unnamed default, whose label is its colour.
    #[must_use]
    pub fn is_unnamed(&self) -> bool {
        self.name.is_empty()
    }
}

/// Which thing a [`GroupVerb`] acts on.
///
/// Two shapes because the feature has two entry points: the **chip** is the group itself, while a
/// **tab**'s menu has to ask the pane which group that tab is in (design §6). Carrying the group id in
/// the verb as well would let the two disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupTarget {
    /// The group's own menu, from its chip.
    Group(GroupId),
    /// A tab's menu: the group is whichever one holds this tab, and an ungrouped tab is the reason
    /// `New`/`NewColor`/`Leave` exist.
    Tab(TabId),
}

/// What the user asked a tab group to do (`docs/tab-groups-design.md` §6).
///
/// Which *tabs* a verb acts on is never in the verb: the menu rows are built from data and the pane's
/// `tab_sel` is the truth by the time a row is clicked, so [`crate::app::ZenApp::run_group_command`]
/// reads the selection then. Which *group* is [`GroupTarget`], not a payload of each variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupVerb {
    /// Fold or unfold the run — the chip's own click, and the group menu's toggle row.
    ToggleCollapse,
    /// Group the selected tabs in the first colour no group of this pane holds.
    New,
    /// Group the selected tabs in a chosen colour — joining the group that already wears it, or
    /// starting one. That is one verb and not two because a menu row cannot know which case it is in.
    NewColor(GroupColor),
    /// Take the selected tabs out of whichever group holds them; a group emptied dies with them.
    Leave,
    /// Release every tab of the group and forget the group. The tabs stay open — that is *ungroup*.
    Ungroup,
    /// Ask for a new name: the menu row, which opens the prompt. Its answer is
    /// [`GroupVerb::Name`], so the prompt owns the text and this verb owns the model.
    Rename,
    /// Name a group. Empty means "back to being named after its colour", which is what an unnamed group
    /// is (`TabGroup::label`).
    Name {
        /// The group the prompt was opened over, carried because the prompt outlives the menu.
        id: GroupId,
        /// The new label.
        name: String,
    },
    /// Close every tab of the group, and the group with them.
    Close,
    /// Move the group to another colour — and, when another group already wears it, merge into it (§2).
    Color(GroupColor),
    /// Select every tab of the group, so the next verb can act on the run as one.
    Select,
}

/// Where a dragged tab let go (`docs/tab-groups-design.md` §8).
///
/// Named by the tab or the chip the pointer was over, never by a gap index: the strip rebuilds its layout
/// every frame and the command is applied after that, so a position would already be somebody else's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTarget {
    /// In front of that tab, joining its group if it has one.
    Before(TabId),
    /// Behind that tab — which is how the tail of a run and the end of the strip are reached.
    After(TabId),
    /// Onto a chip: into that group, at the end of its run.
    OntoChip(GroupId),
    /// Past every item, on empty strip: the end of the strip, and of any group.
    End,
}

/// How a strip click changes the multi-selection (`SelKind` of the tab strip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabSelKind {
    /// Plain click: this tab alone.
    Replace,
    /// <kbd>Ctrl</kbd>/`Cmd`-click: in or out of the set.
    Toggle,
    /// <kbd>Shift</kbd>-click: the run from the anchor to here (hidden tabs included — the strip's order
    /// is the tab order, and a collapsed group the user cannot see is still the block they meant).
    Range,
}

impl Pane {
    /// The group `id`, if this pane still has it.
    #[must_use]
    pub fn group(&self, id: GroupId) -> Option<&TabGroup> {
        self.groups.iter().find(|group| group.id == id)
    }

    /// The colour a tab's accent bar paints with — `None` for an ungrouped tab, and for a tab whose
    /// group is gone (which [`Pane::debug_assert_invariants`] calls a bug, not a state).
    #[must_use]
    pub fn tab_color(&self, group: Option<GroupId>) -> Option<GroupColor> {
        group.and_then(|id| self.group(id)).map(|group| group.color)
    }

    /// The group of the tab `id`, if the pane has it.
    #[must_use]
    pub fn group_of(&self, id: TabId) -> Option<GroupId> {
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .and_then(|tab| tab.group)
    }

    /// The indices of a group's tabs, in strip order.
    #[must_use]
    pub fn members(&self, id: GroupId) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.group == Some(id))
            .map(|(ix, _)| ix)
            .collect()
    }

    /// The ids of a group's tabs, in strip order.
    #[must_use]
    pub fn member_ids(&self, id: GroupId) -> Vec<TabId> {
        self.members(id)
            .iter()
            .filter_map(|&ix| self.tabs.get(ix))
            .map(|tab| tab.id)
            .collect()
    }

    /// The group of the shown tab, which is the question a chip answers for one click.
    #[must_use]
    pub fn active_group(&self) -> Option<GroupId> {
        self.active_tab().and_then(|tab| tab.group)
    }

    /// The selection a right-click leaves behind (design §6): **inside** the multi-selection it changes
    /// nothing — that is the whole point of selecting three tabs and right-clicking one of them — and
    /// **outside** it collapses the set onto the clicked tab, because a menu about that tab must not act
    /// on three tabs the pointer never touched.
    ///
    /// It says nothing about which tab is *shown*: Go's `showTabContextMenu` never called `switchTab`, and
    /// a right-click that navigated would be a surprise. The two calls are separate for that reason.
    pub fn right_click_selection(&mut self, id: TabId) -> bool {
        if !self.tabs.iter().any(|tab| tab.id == id) {
            return false;
        }
        if self.tab_sel.contains(&id) {
            return true;
        }
        self.tab_sel = BTreeSet::from([id]);
        self.tab_sel_anchor = Some(id);
        true
    }

    /// Every tab of the pane, in strip order — the multi-selection resolved.
    #[must_use]
    pub fn selected_tabs(&self) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|tab| self.tab_sel.contains(&tab.id))
            .map(|tab| tab.id)
            .collect()
    }

    /// The first colour no group of this pane holds (`GroupColor::ALL` order), or — when all nine are
    /// taken, which needs nine groups and is legal — the first colour overall.
    #[must_use]
    pub fn free_color(&self) -> GroupColor {
        *GroupColor::ALL
            .iter()
            .find(|color| !self.groups.iter().any(|group| group.color == **color))
            .unwrap_or(&GroupColor::A)
    }

    /// Make `tabs` one group of `color`, unnamed, and return its id. Nothing comes back for a selection
    /// of fewer than one live tab, which is the menu's "enabled" rule written down once.
    pub fn create_group(
        &mut self,
        id: GroupId,
        tabs: &[TabId],
        color: GroupColor,
    ) -> Option<GroupId> {
        let hit: Vec<TabId> = self.resolve(tabs);
        if hit.is_empty() {
            return None;
        }
        for tab in &mut self.tabs {
            if hit.contains(&tab.id) {
                tab.group = Some(id);
            }
        }
        self.groups.push(TabGroup::new(id, color));
        self.prune_groups();
        self.compact();
        // Grouping the shown tab (or grouping it *with* others) makes this the recent group: a tab menu
        // "New group" on the tab you are looking at must lead the `Alt+Z` list, not bury itself (§3).
        self.sync_recency();
        Some(id)
    }

    /// Add `tabs` to an existing group (a drop on a chip, `Add to group` in the tab menu).
    pub fn join_group(&mut self, id: GroupId, tabs: &[TabId]) -> bool {
        if self.group(id).is_none() {
            return false;
        }
        let hit = self.resolve(tabs);
        if hit.is_empty() {
            return false;
        }
        for tab in &mut self.tabs {
            if hit.contains(&tab.id) {
                tab.group = Some(id);
            }
        }
        self.prune_groups();
        self.compact();
        self.sync_recency();
        true
    }

    /// Take `tabs` out of whatever group they are in, and drop the group when the last one leaves.
    pub fn leave_group(&mut self, tabs: &[TabId]) -> usize {
        let hit = self.resolve(tabs);
        let mut left = 0;
        for tab in &mut self.tabs {
            if hit.contains(&tab.id) && tab.group.take().is_some() {
                left += 1;
            }
        }
        self.prune_groups();
        self.compact();
        self.sync_recency();
        left
    }

    /// Release every member and forget the group — the tabs stay open (design §1: *ungroup*).
    pub fn ungroup(&mut self, id: GroupId) -> usize {
        let members = self.member_ids(id);
        let left = self.leave_group(&members);
        self.groups.retain(|group| group.id != id);
        left
    }

    /// Rename a group. An empty name is the *unnamed* state, not a name of zero width.
    pub fn rename_group(&mut self, id: GroupId, name: &str) -> bool {
        let Some(group) = self.groups.iter_mut().find(|group| group.id == id) else {
            return false;
        };
        group.name = name.trim().to_string();
        true
    }

    /// Fold or unfold a group. Never called on the shown tab's group by the *keyboard* paths, which is
    /// invariant 4's other half: the strip keeps that tab visible either way, so this cannot hide it.
    pub fn set_collapsed(&mut self, id: GroupId, collapsed: bool) -> bool {
        let Some(group) = self.groups.iter_mut().find(|group| group.id == id) else {
            return false;
        };
        group.collapsed = collapsed;
        true
    }

    /// Toggle it ([`TabCommand::ToggleGroup`](crate::panels::tab_bar::TabCommand::ToggleGroup)).
    pub fn toggle_collapsed(&mut self, id: GroupId) -> bool {
        let Some(want) = self.group(id).map(|group| !group.collapsed) else {
            return false;
        };
        self.set_collapsed(id, want)
    }

    /// Re-colour a group, and if `color` is already held, **merge** the two: the members of `id` join
    /// the group that owns the colour, which comes out expanded — folding tabs the user was looking at is
    /// a surprise, not a merge (design §2). Returns the group that survived.
    pub fn set_group_color(&mut self, id: GroupId, color: GroupColor) -> Option<GroupId> {
        let target = self
            .groups
            .iter()
            .find(|group| group.color == color && group.id != id)
            .map(|group| group.id);
        let Some(survivor) = target else {
            let group = self.groups.iter_mut().find(|group| group.id == id)?;
            group.color = color;
            return Some(id);
        };
        for tab in &mut self.tabs {
            if tab.group == Some(id) {
                tab.group = Some(survivor);
            }
        }
        self.groups.retain(|group| group.id != id);
        self.set_collapsed(survivor, false);
        self.prune_groups();
        self.compact();
        Some(survivor)
    }

    /// Append a group row. Only the restore path needs this: a runtime group is born in
    /// [`Pane::create_group`].
    pub fn add_group(&mut self, group: TabGroup) {
        if !self.groups.iter().any(|have| have.id == group.id) {
            self.groups.push(group);
        }
    }

    /// The single path that removes tabs: it keeps `active`, the MRU ring, the multi-selection and the
    /// group table in step, which is why nothing outside this `impl` may `tabs.remove` (invariant 2/3).
    /// Returns the ids it actually closed, in strip order.
    pub fn close_tabs(&mut self, ids: &[TabId]) -> Vec<TabId> {
        let hit = self.resolve(ids);
        if hit.is_empty() {
            return hit;
        }
        self.tabs.retain(|tab| !hit.contains(&tab.id));
        for id in &hit {
            self.mru.retain(|existing| existing != id);
            self.tab_sel.remove(id);
        }
        if self
            .tab_sel_anchor
            .is_some_and(|anchor| hit.contains(&anchor))
        {
            self.tab_sel_anchor = self.tab_sel.iter().next().copied();
        }
        // Clamp only to where the screen goes — `ZenApp::close_shown_tab` has its own say — but the tab
        // that ends up on screen is by definition the most recent thing the pane has, and `recent_tabs`'
        // row 0 has to be it (§1.1), so the rings follow the clamp.
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        self.prune_groups();
        self.sync_recency();
        hit
    }

    /// The shown tab's id, or `None` in an empty pane.
    #[must_use]
    pub fn active_id(&self) -> Option<TabId> {
        self.active_tab().map(|tab| tab.id)
    }

    /// Show `id` and nothing else: the pane's index, the MRU rings. No selection change, no group is
    /// unfolded — a <kbd>Ctrl</kbd>-click has to move the focus without throwing the multi-selection
    /// away, and invariant 4 already keeps the shown tab visible.
    ///
    /// A tab becoming the shown one also makes its group the recent one, which is why this stays the
    /// **single writer**: nothing else has to remember to touch the group ring
    /// (`docs/tab-switcher-design.md` §3).
    pub fn show(&mut self, id: TabId) -> bool {
        let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        self.active = ix;
        self.sync_recency();
        true
    }

    /// Show `id` **and** make the selection just that tab — what a plain click, a keyboard cycle and a
    /// restored session all mean. The strip's own clicks go through [`Pane::show`] plus
    /// [`Pane::select_tab`] instead, so <kbd>Ctrl</kbd> and <kbd>Shift</kbd> can reach the first two.
    pub fn activate(&mut self, id: TabId) -> bool {
        if !self.show(id) {
            return false;
        }
        self.tab_sel = BTreeSet::from([id]);
        self.tab_sel_anchor = Some(id);
        true
    }

    /// Show `id` and drop the strip's selection **when it was nothing but the tab being replaced** —
    /// the residue of the last activation, and not a choice.
    ///
    /// The two neighbours each get half of this wrong for a tab the shell opens itself
    /// (<kbd>Ctrl</kbd>+<kbd>T</kbd>, the `+` button, a duplicate): [`Pane::activate`] would throw away a
    /// run the user built with <kbd>Ctrl</kbd>/<kbd>Shift</kbd>, and [`Pane::show`] alone leaves the tab
    /// it replaces inside the set — and the strip edges every *selected-but-not-shown* tab, so the old
    /// one goes on wearing a highlight that reads "still focused". A selection of one on some **other**
    /// tab (a right-click's subject) is a choice, and it survives. The new tab gains no membership: the
    /// shown tab needs none, and <kbd>Ctrl</kbd>-clicking from here still starts a run of one.
    pub fn show_clearing_residue(&mut self, id: TabId) -> bool {
        let shown = self.active_id();
        if !self.show(id) {
            return false;
        }
        // The empty set satisfies `all`, which is right: a pane nobody has clicked has no residue to
        // lose, and must not gain one either.
        if self.tab_sel.iter().all(|sel| Some(*sel) == shown) {
            self.tab_sel.clear();
            self.tab_sel_anchor = None;
        }
        true
    }

    /// The strip's click handling: one tab, toggled, or the run from the anchor (see [`TabSelKind`]).
    /// Selection only — which tab is *shown* is [`Pane::show`]'s question, so a <kbd>Ctrl</kbd>-click can
    /// add to a set without collapsing it back to one.
    pub fn select_tab(&mut self, id: TabId, kind: TabSelKind) -> bool {
        let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        match kind {
            TabSelKind::Replace => {
                self.tab_sel = BTreeSet::from([id]);
                self.tab_sel_anchor = Some(id);
            }
            TabSelKind::Toggle => {
                if !self.tab_sel.insert(id) {
                    self.tab_sel.remove(&id);
                }
                self.tab_sel_anchor = Some(id);
            }
            TabSelKind::Range => {
                let anchor = self.tab_sel_anchor.unwrap_or(id);
                let from = self
                    .tabs
                    .iter()
                    .position(|tab| tab.id == anchor)
                    .unwrap_or(ix);
                let (lo, hi) = (from.min(ix), from.max(ix));
                self.tab_sel = self
                    .tabs
                    .iter()
                    .skip(lo)
                    .take(hi - lo + 1)
                    .map(|tab| tab.id)
                    .collect();
            }
        }
        self.tab_sel
            .retain(|live| self.tabs.iter().any(|tab| tab.id == *live));
        true
    }

    /// Move `tabs` to where the pointer let go (design §8).
    ///
    /// The moving tabs keep their relative order and travel as one block, in **tab-list** order (a
    /// selection set is a set; moving in selection order would re-shuffle them). The landing decides the
    /// membership: beside a tab of a group, or on a chip, means joining it — and if the block's new
    /// neighbours belong to no group, the tabs leave theirs. `compact` then makes the run contiguous,
    /// which is the difference between a drag that *reorders* a group and one that *abandons* it: the
    /// block follows the pointer, and only an explicit landing outside a run releases it.
    pub fn move_tabs(&mut self, tabs: &[TabId], target: DropTarget) -> bool {
        let moving = self.resolve(tabs);
        if moving.is_empty() {
            return false;
        }
        let (anchor, join) = match target {
            DropTarget::Before(id) => {
                if !self.tabs.iter().any(|tab| tab.id == id) {
                    return false;
                }
                (Some(id), self.group_of(id))
            }
            DropTarget::After(id) => {
                if !self.tabs.iter().any(|tab| tab.id == id) {
                    return false;
                }
                (Some(id), self.group_of(id))
            }
            DropTarget::OntoChip(group) => {
                if self.group(group).is_none() {
                    return false;
                }
                (None, Some(group))
            }
            DropTarget::End => (None, None),
        };
        // Read before the strip is emptied below: `active_id()` after the drain would answer `None`,
        // and the shown tab would then be found by a stale *index* — which is the tab that moved.
        let shown = self.active_id();
        let mut moved: Vec<Tab> = Vec::with_capacity(moving.len());
        let mut kept: Vec<Tab> = Vec::with_capacity(self.tabs.len());
        for tab in self.tabs.drain(..) {
            if moving.contains(&tab.id) {
                moved.push(tab);
            } else {
                kept.push(tab);
            }
        }
        let at = match (&anchor, join) {
            // Onto a chip: after the last tab of that run — or, the run having just been emptied by
            // this very drag, wherever the anchor tab would have been.
            (None, Some(group)) => kept
                .iter()
                .rposition(|tab| tab.group == Some(group))
                .map_or(kept.len(), |ix| ix + 1),
            (None, None) => kept.len(),
            (Some(id), _) => {
                let ix = kept.iter().position(|tab| tab.id == *id).unwrap_or(0);
                if matches!(target, DropTarget::After(..)) {
                    ix + 1
                } else {
                    ix
                }
            }
        };
        for tab in &mut moved {
            tab.group = join;
        }
        for (offset, tab) in moved.into_iter().enumerate() {
            kept.insert(at + offset, tab);
        }
        self.tabs = kept;
        if let Some(id) = shown {
            self.active = self
                .tabs
                .iter()
                .position(|tab| tab.id == id)
                .unwrap_or(self.active.min(self.tabs.len().saturating_sub(1)));
        }
        self.prune_groups();
        self.compact();
        true
    }

    /// Drop the rows no tab names any more (invariant 2). Idempotent, and called by every mutation that
    /// can empty a group. The recent-group ring is pruned against the survivors too, so the panel
    /// <kbd>Alt+Z</kbd> opens can never offer a buried group (`docs/tab-switcher-design.md` §3).
    pub fn prune_groups(&mut self) {
        self.groups
            .retain(|group| self.tabs.iter().any(|tab| tab.group == Some(group.id)));
        self.group_mru
            .retain(|id| self.groups.iter().any(|group| group.id == *id));
    }

    /// Restore contiguity (invariant 1): walking the strip, the first member of a group brings all of
    /// them with it. Tab order inside the group is kept, which is what makes it safe to run after a
    /// merge, a create or a restore of a Go session that never kept its letters contiguous.
    ///
    /// Runs on identity, not colour — two groups may share a colour once nine of them exist, and the
    /// compacting must not merge them.
    pub fn compact(&mut self) {
        if !self.tabs.iter().any(|tab| tab.group.is_some()) {
            return;
        }
        let shown = self.active_id();
        let len = self.tabs.len();
        let mut taken: Vec<bool> = vec![false; len];
        let mut order: Vec<usize> = Vec::with_capacity(len);
        for ix in 0..len {
            if taken[ix] {
                continue;
            }
            taken[ix] = true;
            order.push(ix);
            let Some(group) = self.tabs[ix].group else {
                continue;
            };
            for other in 0..len {
                if !taken[other] && self.tabs[other].group == Some(group) {
                    taken[other] = true;
                    order.push(other);
                }
            }
        }
        if order.iter().copied().eq(0..len) {
            return;
        }
        let mut slots: Vec<Option<Tab>> = self.tabs.drain(..).map(Some).collect();
        self.tabs = order
            .iter()
            .filter_map(|ix| slots.get_mut(*ix).and_then(Option::take))
            .collect();
        if let Some(id) = shown {
            self.active = self
                .tabs
                .iter()
                .position(|tab| tab.id == id)
                .unwrap_or(self.active.min(self.tabs.len().saturating_sub(1)));
        }
    }

    /// The invariants of this module, as a runtime check (design §2). Called at the end of
    /// `ZenApp::run_command` and of the workspace restore, so a UI path that breaks one is caught in
    /// the suite that exercised it rather than in the field.
    pub fn debug_assert_invariants(&self) {
        for group in &self.groups {
            let members = self.members(group.id);
            debug_assert!(
                !members.is_empty(),
                "group {:?} ({}) has no members (invariant 2)",
                group.id,
                group.label()
            );
            let contiguous = members.windows(2).all(|pair| pair[1] == pair[0] + 1);
            debug_assert!(
                contiguous,
                "group {:?} ({}) is not one run: {members:?} (invariant 1)",
                group.id,
                group.label()
            );
        }
        for tab in &self.tabs {
            if let Some(id) = tab.group {
                debug_assert!(
                    self.group(id).is_some(),
                    "tab {:?} names the dead group {id:?} (invariant 2)",
                    tab.id
                );
            }
        }
        for id in &self.tab_sel {
            debug_assert!(
                self.tabs.iter().any(|tab| tab.id == *id),
                "tab_sel holds the dead tab {id:?} (invariant 3)"
            );
        }
        debug_assert!(
            self.active < self.tabs.len() || self.tabs.is_empty(),
            "active {} points off a strip of {} (invariant 4)",
            self.active,
            self.tabs.len()
        );
        self.debug_assert_rings();

        for id in &self.mru {
            debug_assert!(
                self.tabs.iter().any(|tab| tab.id == *id),
                "mru holds the dead tab {id:?} (design §3)"
            );
            debug_assert!(
                self.mru.iter().filter(|other| *other == id).count() == 1,
                "mru names {id:?} twice (design §3)"
            );
        }
        for id in &self.group_mru {
            debug_assert!(
                self.group(*id).is_some(),
                "group_mru holds the dead group {id:?} (design §3)"
            );
            debug_assert!(
                self.group_mru.iter().filter(|other| *other == id).count() == 1,
                "group_mru names {id:?} twice (design §3)"
            );
        }
        // The rings answer "what is on screen, and what was before that", so their heads *are* the
        // shown tab and its group — `Pane::sync_recency` is the upkeep that makes that a fact rather than
        // a hope. An empty ring is the one legal exception: a restored session that has never shown a
        // tab (design §8).
    }

    /// The recency rings' own half of [`Pane::debug_assert_invariants`]
    /// (`docs/tab-switcher-design.md` §3): a doubled or a dead id in either is a bug and not a state,
    /// and the heads are the tab on screen and its group — the upkeep [`Pane::sync_recency`] exists to
    /// guarantee.
    fn debug_assert_rings(&self) {
        for id in &self.mru {
            debug_assert!(
                self.tabs.iter().any(|tab| tab.id == *id),
                "mru holds the dead tab {id:?} (design §3)"
            );
            debug_assert!(
                self.mru.iter().filter(|other| *other == id).count() == 1,
                "mru names {id:?} twice (design §3)"
            );
        }
        for id in &self.group_mru {
            debug_assert!(
                self.group(*id).is_some(),
                "group_mru holds the dead group {id:?} (design §3)"
            );
            debug_assert!(
                self.group_mru.iter().filter(|other| *other == id).count() == 1,
                "group_mru names {id:?} twice (design §3)"
            );
        }
        if let Some(shown) = self.active_id()
            && let Some(head) = self.mru.front()
        {
            debug_assert_eq!(
                *head, shown,
                "the tab ring heads {head:?} while the shown tab is {shown:?} (design §3)"
            );
        }
        if let Some(shown) = self.active_tab().and_then(|tab| tab.group)
            && let Some(head) = self.group_mru.front()
        {
            debug_assert_eq!(
                *head, shown,
                "the group ring heads {head:?} while the shown tab belongs to {shown:?} (design §3)"
            );
        }
    }

    /// Keep only the ids of tabs this pane actually has, in strip order — the resolution every
    /// id-carrying command runs first, so a tab closed between the click and the apply is ignored
    /// instead of shifting a later index (design §6).
    #[must_use]
    fn resolve(&self, ids: &[TabId]) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|tab| ids.contains(&tab.id))
            .map(|tab| tab.id)
            .collect()
    }
}

/// The page size a fresh tab asks the engine for, until the shell applies `Limits`
/// (`Limits::dir_page_default` is the same 200 Go used; the value is passed in by the caller).
pub const DEFAULT_PAGE_SIZE: usize = 200;

/// [`Pane::mru`] capacity. The switcher panel lists the ring, so the cap is "every tab a pane will
/// realistically have", not a memory bound: it sat at plan §4.3's 5 for as long as nothing drew the
/// ring, and Go's five (`state.js:91` slices to 5) is the number the panel replaced.
pub const MRU_CAP: usize = 32;

/// How one sidebar is shown — the answer a ribbon cycle button steps through, and the answer the
/// frame's layout asks before it decides whether to reserve space, float, or draw nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SidebarMode {
    /// Gone: no panel, no space, no hot edge.
    #[default]
    Off,
    /// Docked: the sidebar holds its own width out of the frame, as Go drew it.
    On,
    /// Auto-hidden: the sidebar holds **no** space and floats over the frame while the pointer is on
    /// its hot edge or inside it (see [`crate::sidebars`]).
    AutoHide,
}

impl SidebarMode {
    /// The ribbon's cycle: off → docked → auto-hide → off. One button, three states, the lamp's
    /// colour saying which one the frame is in.
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::On,
            Self::On => Self::AutoHide,
            Self::AutoHide => Self::Off,
        }
    }

    /// The keyboard's answer, and the drawer header's close button: a chord still *closes* what is on
    /// screen and *opens* what is off, so <kbd>Ctrl</kbd>+<kbd>B</kbd> keeps Go's one-press meaning
    /// instead of skipping over the auto-hide state.
    #[must_use]
    pub fn toggled(self) -> Self {
        if self == Self::Off {
            Self::On
        } else {
            Self::Off
        }
    }

    /// `true` when the sidebar's content is on screen, docked or floating — what a row that lives in
    /// the panel needs to know before it queries.
    #[must_use]
    pub fn is_shown(self) -> bool {
        self != Self::Off
    }

    /// `true` when the sidebar is the docked one that reserves its width.
    #[must_use]
    pub fn is_docked(self) -> bool {
        self == Self::On
    }

    /// The state's word, for a tooltip that has to say which click is coming.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "hidden",
            Self::On => "docked",
            Self::AutoHide => "auto-hide",
        }
    }
}

/// The left drawer's sections, in the order they are drawn
/// ([`crate::panels::side_panel::show_left`]).
///
/// An enum and not a `&'static str` because the drawer's fold has to be *addressed*: a header click
/// reports which section it was, and the shell must be able to answer for one section without
/// guessing at its name. `QuickLaunch` is here before its rows are: the header exists now, and a
/// section that can be folded has to be nameable whether or not it has anything to fold away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawerSection {
    /// Go's fixed places list (`sidebar.js:9-15`).
    Places,
    /// The port-only quick-launch rows, between Places and Bookmarks
    /// (`docs/quick-launch-plan.md` §1).
    QuickLaunch,
    /// This port's favourites (Go's "bookmarks").
    Bookmarks,
    /// The mount table (`api/places.go:236-291`).
    Drives,
}

impl DrawerSection {
    /// Every section, in the order the drawer draws them.
    pub const ALL: [Self; 4] = [
        Self::Places,
        Self::QuickLaunch,
        Self::Bookmarks,
        Self::Drives,
    ];

    /// The section's name as it is written — the drawer uppercases it for the header, and the
    /// accessibility label is that uppercase form, which is what the tests resolve a section by.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Places => "Places",
            Self::QuickLaunch => "Quick Launch",
            Self::Bookmarks => "Bookmarks",
            Self::Drives => "Mounted Drives",
        }
    }
}

impl std::fmt::Display for DrawerSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.title())
    }
}

/// One drawer row a grip can carry (`docs/quick-launch-plan.md` §12).
///
/// A row is named by **what it is**, never by where it is sitting: a position is a promise the
/// list cannot keep between the frame that drew the row and the frame that applies the drop (the
/// row above may have been removed, or dragged away in the same gesture), which is exactly the
/// defect part 1 of this feature carried in its editor card. Each variant carries the address its
/// own list uses: a bookmark has no id and must not gain one (`bookmarks` is a Go-parity key of
/// `config.json`, plan §9), so it is keyed by its stored path; a Quick Launch row and a custom
/// action are keyed by the ids the engine mints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKey {
    /// A bookmark row, by its **stored** path — the [`Bookmark::path`] the reorder is addressed by.
    ///
    /// [`Bookmark::path`]: zenman_core::store::config::Bookmark::path
    Bookmark(String),
    /// A Quick Launch row, by its id.
    Quick(String),
    /// A custom action row, by its id.
    Action(String),
}

impl RowKey {
    /// The string that addresses this row **inside its own list**: the id, or a bookmark's path.
    ///
    /// The lists are keyed differently (`reorder_bookmarks` takes paths, `reorder_quick_launch`
    /// and `action_reorder` take ids), and every one of them takes it as a `&[String]` — this is
    /// the one place the two spellings meet, so a caller cannot mix a Quick id into a bookmark
    /// order and let the engine's "forgotten rows go last" fold quietly hide the mistake.
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            Self::Bookmark(path) | Self::Quick(path) | Self::Action(path) => path,
        }
    }

    /// `true` when both keys name rows of the **same** list — the list a grip reorder stays inside.
    ///
    /// The other-list case is plan §13's cross-list conversion, which the drawer's own hit-test
    /// answers with [`DropSlot::Into`] rather than with a gap: a pointer over a foreign row is never
    /// a gap *here*, and reordering inside a section the user was not pointing at is worse than a
    /// cancel.
    #[must_use]
    pub fn same_list(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// The left drawer's section this row's list is drawn in — `None` for a custom action, whose
    /// list lives in the **right** drawer and has no section to be dropped into.
    ///
    /// Two questions are answered by this one mapping, and they are the two halves of plan §13:
    /// which section a row may leave (a row with no section never converts), and which section a
    /// drop may *not* convert it into (the one it already sits in is a reorder, never a move).
    #[must_use]
    pub fn section(&self) -> Option<DrawerSection> {
        match self {
            Self::Bookmark(_) => Some(DrawerSection::Bookmarks),
            Self::Quick(_) => Some(DrawerSection::QuickLaunch),
            Self::Action(_) => None,
        }
    }

    /// What the list this row belongs to is called in a sentence — the words a refusal of a write
    /// to it uses, which are the words the rest of the shell uses for the same three lists.
    #[must_use]
    pub fn list_noun(&self) -> &'static str {
        match self {
            Self::Bookmark(_) => "bookmarks",
            Self::Quick(_) => "quick launch",
            Self::Action(_) => "custom actions",
        }
    }
}

/// The gap a dragged drawer row was let go over (`docs/quick-launch-plan.md` §12), or the section it
/// was let go **inside** (§13).
///
/// Named by the row the pointer was over and the half of it, never by an index: the drawer rebuilds
/// its layout every frame and the command is applied after that, so a position would already be
/// somebody else's (the same rule [`DropTarget`] follows for the tab strip).
///
/// [`DropTarget`]: crate::state::DropTarget
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropSlot {
    /// Above that row: the moved row takes its place and it slides down.
    Before(RowKey),
    /// Below that row.
    After(RowKey),
    /// Past the last row of the list, within the reach that claim has: 1.5 row-heights
    /// (`DROP_END_REACH`), cut short at the line where the other user list's rows begin
    /// (`RowSlots::end_reach` — with the drawer's tokens that is 43 px under a list followed by an
    /// open BOOKMARKS section, 60 px under one with nothing below it). The moved row goes to the
    /// end of its list. It is not the *only* way to reach the end — [`DropSlot::After`] of the last
    /// row lands the row in the same place — it is the only way a pointer that never crossed a row's
    /// rect can say it.
    End,
    /// The pointer came up inside **the other** user list's section, so the row leaves one list and
    /// joins that one (plan §13). Two things are true of every slot of this kind, and the frame
    /// that produces it is the only place they are decided: the section is one of the left drawer's
    /// two user lists — PLACES and MOUNTED DRIVES are fixed lists that accept nothing — and it is
    /// not the section the dragged row already sits in, because a drop on one's own list is a
    /// reorder and never a conversion. A custom action is never carried into one: the right drawer
    /// draws no target and the shell refuses the command it cannot draw.
    Into(DrawerSection),
}

impl DropSlot {
    /// The row this slot names — the neighbour the moved row lands beside — `None` for
    /// [`DropSlot::End`] and for [`DropSlot::Into`], neither of which names a row: the first has
    /// nothing to be beside, the second names a list rather than a place in one.
    #[must_use]
    pub fn row(&self) -> Option<&RowKey> {
        match self {
            Self::Before(row) | Self::After(row) => Some(row),
            Self::End | Self::Into(_) => None,
        }
    }
}

/// Which of the left drawer's sections are folded away.
///
/// **Shell view state, not engine state**: the fold answers "how much of this panel does the user
/// want to see", the same question [`SidebarMode`] answers about the panel itself, so it lives with
/// the drawer modes in `persist.rs` / `config.toml` — never in `config.json`, which is the Go-parity
/// contract `zenman-core` writes and must not grow a craft-settings dependency for
/// (`docs/quick-launch-plan.md` §2).
///
/// `true` = collapsed, and nobody is collapsed by default: a drawer the user has never folded must
/// look exactly as it did before folding existed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SectionFold {
    /// The Places section.
    pub places: bool,
    /// The Quick Launch section.
    pub quick_launch: bool,
    /// The Bookmarks section.
    pub bookmarks: bool,
    /// The Mounted Drives section.
    pub drives: bool,
}

impl SectionFold {
    /// `true` when the section's rows are folded away and only its header is drawn.
    #[must_use]
    pub fn is_folded(self, section: DrawerSection) -> bool {
        match section {
            DrawerSection::Places => self.places,
            DrawerSection::QuickLaunch => self.quick_launch,
            DrawerSection::Bookmarks => self.bookmarks,
            DrawerSection::Drives => self.drives,
        }
    }

    /// The header click: folded becomes expanded and the other way round.
    pub fn toggle(&mut self, section: DrawerSection) {
        let on = !self.is_folded(section);
        self.set_folded(section, on);
    }

    /// The direct answer: this section is, or is not, folded. [`Self::toggle`] is the header's verb;
    /// this is the one for a caller that already knows the state it wants (and what `toggle` writes).
    pub fn set_folded(&mut self, section: DrawerSection, on: bool) {
        match section {
            DrawerSection::Places => self.places = on,
            DrawerSection::QuickLaunch => self.quick_launch = on,
            DrawerSection::Bookmarks => self.bookmarks = on,
            DrawerSection::Drives => self.drives = on,
        }
    }
}

/// An off-canvas sidebar (the Go app's two drawers): its place in the frame's cycle, and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawerState {
    /// Whether — and how — it is shown.
    pub mode: SidebarMode,
}

impl DrawerState {
    /// The state of a sidebar that is drawn at all.
    #[must_use]
    pub fn shown(mode: SidebarMode) -> Self {
        Self { mode }
    }

    /// `true` when the sidebar is docked or floating (Go's `open` flag asked this question).
    #[must_use]
    pub fn is_shown(self) -> bool {
        self.mode.is_shown()
    }
}

/// The shell's own view state (plan §4.3 `AppModel`). The clipboard, modal stack and notices queue
/// arrive with their steps (9 and 10); `notices` lives in `widgets::toast::State` on `ZenApp`
/// because the toast widget owns its expiry.
#[derive(Clone, Debug)]
pub struct AppModel {
    /// Every pane by slot. A slot absent from the map is not part of the current grid — the grid
    /// shape and the pane contents are one question, answered once (which is how the plan's
    /// `layout_mode_is_consistent` test can be a real check).
    pub panes: BTreeMap<PaneSlot, Pane>,
    /// The persisted layout (core's `LayoutMode`: `Single | Split`). The plan's `Quad` is *shell*
    /// state with no Go wire counterpart — see [`AppModel::quad`], which derives the four-pane
    /// question from the pane map instead of inventing a config value Go cannot read.
    pub layout: LayoutMode,
    /// The pane that owns the keyboard focus.
    pub active_pane: PaneSlot,
    /// Left drawer (bookmarks/places, step 14 fills the content).
    pub left_drawer: DrawerState,
    /// Right drawer (disks — `widgets::disk_meter` is its first occupant).
    pub right_drawer: DrawerState,
    /// Action-log slide-in (`panels/action_log.rs`), on the same three states as the drawers.
    pub log_panel: DrawerState,
    /// Which of the left drawer's sections are folded away (`panels::side_panel` draws a folded
    /// section as its header alone). View state like the drawer modes, and persisted with them.
    pub left_sections: SectionFold,
    /// The tabs a [`DirChanged`](zenman_core::events::EngineEvent::DirChanged) invalidated and that
    /// have not been re-listed yet (see [`AppModel::mark_stale`]). A *set* — that is what coalesces
    /// ten events of one paste into one reload per tab.
    pub stale: BTreeSet<TabId>,
    /// Tab-id allocator (see [`AppModel::next_tab_id`]).
    next_tab: u64,
    /// Tab-group-id allocator (see [`AppModel::next_group_id`]).
    next_group: u64,
}

impl Default for AppModel {
    fn default() -> Self {
        Self {
            panes: BTreeMap::new(),
            layout: LayoutMode::default(),
            active_pane: PaneSlot::default(),
            left_drawer: DrawerState::default(),
            right_drawer: DrawerState::default(),
            log_panel: DrawerState::default(),
            left_sections: SectionFold::default(),
            stale: BTreeSet::new(),
            next_tab: 1,
            next_group: 1,
        }
    }
}

impl AppModel {
    /// Fresh shell state with the layout's panes registered and empty.
    #[must_use]
    pub fn new(layout: LayoutMode) -> Self {
        let mut model = Self {
            layout,
            ..Self::default()
        };
        model.set_grid(panes_for(layout));
        model
    }

    /// The plan row's consistency rule: the pane map and `layout` agree, for all three modes.
    /// `Single` is reachable from the quad grid — Go's F3 silently dropped the bottom panes' state
    /// on the way back; here `set_grid` *is* the single mutation, so nothing can be dropped.
    #[must_use]
    pub fn layout_mode_is_consistent(&self) -> bool {
        let want: Vec<PaneSlot> = panes_for(self.layout);
        let mut have: Vec<PaneSlot> = self.panes.keys().copied().collect();
        have.sort();
        let mut want_sorted = want;
        want_sorted.sort();
        have == want_sorted
    }

    /// `true` when the grid shows all four panes (the plan's `LayoutMode::Quad`, derived not stored).
    #[must_use]
    pub fn quad(&self) -> bool {
        self.panes.len() == 4
    }

    /// Replace the pane grid, preserving the state of every pane that stays.
    pub fn set_grid(&mut self, slots: Vec<PaneSlot>) {
        let old = std::mem::take(&mut self.panes);
        for slot in &slots {
            if let Some(pane) = old.get(slot) {
                self.panes.insert(*slot, pane.clone());
            } else {
                self.panes.insert(*slot, Pane::default());
            }
        }
        if !slots.contains(&self.active_pane) {
            self.active_pane = slots.first().copied().unwrap_or(PaneSlot::Left);
        }
    }

    /// The plan row's accessor.
    pub fn pane_mut(&mut self, slot: PaneSlot) -> &mut Pane {
        self.panes.entry(slot).or_default()
    }

    /// The shown tab of the active pane.
    pub fn tab_mut(&mut self) -> Option<&mut Tab> {
        let slot = self.active_pane;
        self.panes.get_mut(&slot)?.active_tab_mut()
    }

    /// Every tab of `slot` the tab strip should show — with the tab-group collapse (step 8's
    /// filtering) this is still every tab; the strip is the filter's owner.
    #[must_use]
    pub fn visible_tabs(&self, slot: PaneSlot) -> Vec<&Tab> {
        self.panes
            .get(&slot)
            .map(|pane| pane.tabs.iter().collect())
            .unwrap_or_default()
    }

    /// Every tab currently displaying `path` — the invalidation and post-revert fan-out helper.
    #[must_use]
    pub fn tabs_showing(&self, path: &FsPath) -> Vec<(PaneSlot, usize)> {
        self.panes
            .iter()
            .flat_map(|(slot, pane)| {
                pane.tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, tab)| &tab.path == path)
                    .map(move |(ix, _)| (*slot, ix))
            })
            .collect()
    }

    /// Borrow one addressed tab.
    #[must_use]
    pub fn tab_at(&self, k: (PaneSlot, usize)) -> Option<&Tab> {
        self.panes.get(&k.0)?.tabs.get(k.1)
    }

    /// Borrow one addressed tab mutably.
    pub fn tab_at_mut(&mut self, k: (PaneSlot, usize)) -> Option<&mut Tab> {
        self.panes.get_mut(&k.0)?.tabs.get_mut(k.1)
    }

    /// `(PaneSlot, index)` of a tab id, the method form of the plan's stored `tab_index`.
    #[must_use]
    pub fn tab_index(&self, id: TabId) -> Option<(PaneSlot, usize)> {
        self.panes.iter().find_map(|(slot, pane)| {
            pane.tabs
                .iter()
                .position(|tab| tab.id == id)
                .map(|ix| (*slot, ix))
        })
    }

    /// Mark every tab that lists `path` **or something inside it** for a reload (plan §4.3's "explicit
    /// invalidation on every `DirChanged` touching the path or an ancestor"), answering with how many
    /// tabs it caught.
    ///
    /// The answer is the coalescing rule's other half: the queue is a set of tab ids, so N events in
    /// one frame — a paste that touched a directory and its parent, a watcher burst — reload each
    /// tab exactly once, in [`AppModel::take_stale`]'s single pass.
    pub fn mark_stale(&mut self, path: &FsPath) -> usize {
        let hits: Vec<TabId> = self
            .panes
            .values()
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| tab.path.starts_with(path))
            .map(|tab| tab.id)
            .collect();
        let count = hits.len();
        self.stale.extend(hits);
        count
    }

    /// Drain the reload queue (empty afterwards, so an event that arrives *during* the reload pass is
    /// queued for the next one instead of being lost or double-run).
    pub fn take_stale(&mut self) -> Vec<TabId> {
        std::mem::take(&mut self.stale).into_iter().collect()
    }

    /// Mark every tab that could be **showing a row for** the directory `walked` as needing a size
    /// re-read (§10.4: "a landing walk refreshes what is on screen").
    ///
    /// Two callers, because two events change a row's number: `DirSizeReady` (a walk landed) and
    /// `DirChanged` (a mutation invalidated the row's key and its ancestor chain, §9.2). The second
    /// is the one that used to be missing, and it is the whole of review finding 1: the tab that
    /// *lists* the changed directory is re-listed by [`AppModel::mark_stale`], and never re-reads a
    /// size it already has, while the tab that *shows it as a row* — its parent — was marked by
    /// nobody.
    ///
    /// `DirSizeReady` is a broadcast with no `Origin` and no tab address (`events.rs`), so the
    /// "owning" tab has to be derived: it is a tab whose listing *contains* the walked directory,
    /// which is `walked.starts_with(tab.path)` — a tab listing `/a` shows the row `/a/b`, and a tab
    /// listing `/a/b/c` cannot show a row for `/a/b`. Archive tabs are skipped: their rows are
    /// members, and §1.8 keeps them at `--`.
    ///
    /// Answering with the count is the coalescing half: ten finished walks over one open tab cost
    /// one batched read on the next frame, not ten.
    pub fn mark_sizes_stale(&mut self, walked: &AbsPath) -> usize {
        let walked = FsPath::from_abs(walked.clone());
        let mut count = 0usize;
        for pane in self.panes.values_mut() {
            for tab in &mut pane.tabs {
                if tab.sizes_stale
                    || matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. })
                {
                    continue;
                }
                if walked.starts_with(&tab.path) {
                    tab.sizes_stale = true;
                    count += 1;
                }
            }
        }
        count
    }

    /// Queue one tab for that same next-pass reload, without an event to ask for it.
    ///
    /// This is the deferred half of a session restore: the tab that is not on screen does not need to
    /// be read before the window exists, and reading it there would put an archive open, a dead mount,
    /// or a slow directory in front of the first frame.
    pub fn queue_reload(&mut self, id: TabId) {
        self.stale.insert(id);
    }

    /// Allocate the next tab id.
    pub fn next_tab_id(&mut self) -> TabId {
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        id
    }

    /// A fresh tab-group identity. `restore` re-uses the ids a session was saved with, so this also has
    /// to be **bumped past** them (`ZenApp::apply_workspace`) or the next `New Tab Group` would mint an
    /// id that is already on the strip.
    #[must_use]
    pub fn next_group_id(&mut self) -> GroupId {
        let id = GroupId(self.next_group);
        self.next_group += 1;
        id
    }

    /// Adopt a group id read back from a session: same number, and the allocator moves past it.
    ///
    /// Restoring must not re-mint, because a restore that changed its own ids would come out `!=` the
    /// bytes it read, and [`Autosave`](zenman_core::services::workspaces::Autosave) compares the session
    /// by value — every start would dirty the session file.
    pub fn adopt_group_id(&mut self, raw: &str) -> GroupId {
        match GroupId::from_store(raw) {
            Some(id) => {
                self.next_group = self.next_group.max(id.0 + 1);
                id
            }
            None => self.next_group_id(),
        }
    }

    /// The pane slots the current grid shows.
    #[must_use]
    pub fn grid_slots(&self) -> Vec<PaneSlot> {
        self.panes.keys().copied().collect()
    }
}

/// The pane set a layout mode means (the single source for `dock::default_layout` too).
#[must_use]
pub fn panes_for(layout: LayoutMode) -> Vec<PaneSlot> {
    match layout {
        LayoutMode::Single => vec![PaneSlot::Left],
        LayoutMode::Split => vec![PaneSlot::Left, PaneSlot::Right],
    }
}

/// The four-pane grid (the plan's `Quad`; not in `LayoutMode` because the Go config cannot store
/// it — see [`AppModel::quad`]).
#[must_use]
pub fn quad_slots() -> Vec<PaneSlot> {
    vec![
        PaneSlot::Left,
        PaneSlot::Right,
        PaneSlot::LeftBottom,
        PaneSlot::RightBottom,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of a listing, in whichever coordinates its store spells `rel_path`.
    fn entry(name: &str, rel_path: &str, is_dir: bool) -> zenman_core::entry::FileEntry {
        zenman_core::entry::FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size: 0,
            mod_time: None,
            mode: String::new(),
            rel_path: rel_path.into(),
            depth: 0,
            files_count: None,
        }
    }

    /// `rel_path` means two different things — listing-relative for a host row
    /// (`EntryBuilder::build`), *store*-relative for a member (`VirtualNode::to_entry`) — and
    /// [`Tab::row_fs`] is the one place that has to know which row it is holding. Resolving the
    /// archive spelling against the listed directory is the `…/box.zip/docs/docs/nested` path that
    /// answers "Path not found" one level into a container.
    #[test]
    fn a_row_resolves_against_the_root_its_store_spells_rel_path_in() {
        let host = Tab::new(
            TabId(1),
            FsPath::fs("/data/tree").expect("host dir"),
            "host",
        );
        assert_eq!(
            host.row_fs(&entry("a.txt", "", false))
                .map(|p| p.to_string()),
            Some("/data/tree/a.txt".into()),
            "a plain listing's row is its own name"
        );
        assert_eq!(
            host.row_fs(&entry("b.txt", "sub/b.txt", false))
                .map(|p| p.to_string()),
            Some("/data/tree/sub/b.txt".into()),
            "a flat listing's row is relative to the listed directory"
        );

        let store = FsPath::new(
            zenman_core::path::VfsKind::Archive {
                host: AbsPath::from_path("/data/box.zip").expect("abs"),
                nested: None,
            },
            "docs",
        )
        .expect("member directory");
        let deep = Tab::new(TabId(2), store, "archive");
        assert_eq!(
            deep.row_fs(&entry("nested", "docs/nested", true))
                .map(|p| p.to_string()),
            Some("/data/box.zip/docs/nested".into()),
            "the member's internal path resolves from the store root, not from `docs`"
        );
        assert_eq!(
            deep.row_abs(&entry("nested", "docs/nested", true))
                .map(|p| p.to_string_lossy()),
            Some("/data/box.zip".into()),
            "and the host answer is still the container, which is why queueing must not use it"
        );
    }

    /// The §10.2 rule the map exists for: **a swap re-resolves, an append only adds**. Keyed by
    /// path, a wrong alignment is impossible — but a *stale* entry is a wrong number, so the
    /// clearing has to happen on the swap and not on the append.
    #[test]
    fn a_page_swap_drops_the_resolved_sizes_and_an_append_keeps_them() {
        let path = FsPath::fs("/data/tree").expect("host dir");
        let mut tab = Tab::new(TabId(1), path.clone(), "host");
        let known = AbsPath::from_path("/data/tree/docs").expect("abs");
        tab.sizes.insert(
            known.clone(),
            FileSizes {
                bytes: 4_111,
                files: Some(3),
            },
        );

        tab.append_page(page(path.clone(), &["sub"]));
        assert!(
            tab.sizes.contains_key(&known),
            "an append adds rows; it does not invalidate the ones already resolved"
        );
        assert!(
            tab.sizes_stale,
            "and the new rows still have to be asked about"
        );

        tab.set_page(page(path, &["sub"]));
        assert!(
            tab.sizes.is_empty(),
            "a swap replaces every row, so every resolved size is now a guess"
        );
        assert!(tab.sizes_stale);
    }

    /// §10.2's "a page whose rows are all files must do zero cache work", plus the two rules that
    /// make the batch honest: files are never asked about (their size is on the row already) and
    /// an archive tab is never asked about at all (its rows' `row_abs` is the *container*).
    #[test]
    fn only_unknown_host_directories_are_asked_about() {
        let path = FsPath::fs("/data/tree").expect("host dir");
        let mut tab = Tab::new(TabId(1), path.clone(), "host");
        tab.entries = page_of(
            path.clone(),
            vec![entry("a.txt", "", false), entry("b.txt", "", false)],
        );
        assert!(
            tab.unresolved_dir_rows().is_empty(),
            "a page of files asks nothing"
        );

        tab.entries = page_of(path.clone(), vec![entry("docs", "", true)]);
        let rows = tab.unresolved_dir_rows();
        assert_eq!(
            rows.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
            vec!["/data/tree/docs".to_string()],
            "the directory row, and only it"
        );
        tab.sizes.insert(
            AbsPath::from_path("/data/tree/docs").expect("abs"),
            FileSizes {
                bytes: 1,
                files: Some(1),
            },
        );
        assert!(
            tab.unresolved_dir_rows().is_empty(),
            "a row the map already answers is not asked twice"
        );

        let store = FsPath::new(
            zenman_core::path::VfsKind::Archive {
                host: AbsPath::from_path("/data/box.zip").expect("abs"),
                nested: None,
            },
            "docs",
        )
        .expect("member directory");
        let mut archive = Tab::new(TabId(2), store, "archive");
        archive.entries = page_of(
            archive.path.clone(),
            vec![entry("nested", "docs/nested", true)],
        );
        assert!(
            archive.unresolved_dir_rows().is_empty(),
            "§1.8: an archive listing never asks — every member would key to the container"
        );
    }

    /// §10.4's address question: a walk of `/a/b` is a row of the tab listing `/a`, never of the
    /// tab listing `/a/b/c`.
    #[test]
    fn a_landed_size_marks_the_tabs_that_can_show_it() {
        let mut model = AppModel::new(LayoutMode::Single);
        {
            let pane = model.pane_mut(PaneSlot::Left);
            pane.tabs
                .push(Tab::new(TabId(1), FsPath::fs("/a").expect("dir"), "parent"));
            pane.tabs.push(Tab::new(
                TabId(2),
                FsPath::fs("/a/b/c").expect("dir"),
                "too deep",
            ));
            pane.tabs.push(Tab::new(
                TabId(3),
                FsPath::fs("/elsewhere").expect("dir"),
                "unrelated",
            ));
        }
        let walked = AbsPath::from_path("/a/b").expect("abs");
        assert_eq!(
            model.mark_sizes_stale(&walked),
            1,
            "only the tab whose listing contains /a/b has anything to re-read"
        );
        let pane = model.panes.get(&PaneSlot::Left).expect("pane");
        assert!(pane.tabs[0].sizes_stale, "/a shows the /a/b row");
        assert!(!pane.tabs[1].sizes_stale, "/a/b/c cannot show it");
        assert!(!pane.tabs[2].sizes_stale, "/elsewhere cannot show it");
    }

    /// A page of `name` rows, each of them a directory, in the tab's own listing.
    fn page(path: FsPath, names: &[&str]) -> Arc<DirPage> {
        Arc::new(DirPage {
            entries: names.iter().map(|n| entry(n, "", true)).collect(),
            ..empty_page(path)
        })
    }

    /// A page whose rows are given verbatim — the file-only and mixed cases the size batch cares
    /// about.
    fn page_of(path: FsPath, entries: Vec<zenman_core::entry::FileEntry>) -> Arc<DirPage> {
        Arc::new(DirPage {
            entries,
            ..empty_page(path)
        })
    }

    #[test]
    fn every_mode_is_consistent_and_quad_reduces_to_split_then_single() {
        let mut model = AppModel::new(LayoutMode::Split);
        assert!(model.layout_mode_is_consistent());
        model.set_grid(quad_slots());
        assert!(model.quad());
        // The plan's F3 regression: Single must be reachable from the four-pane grid with the
        // surviving panes' state intact.
        model
            .pane_mut(PaneSlot::Left)
            .tabs
            .push(Tab::new(TabId(9), FsPath::ROOT, "left"));
        model.set_grid(panes_for(LayoutMode::Single));
        model.layout = LayoutMode::Single;
        assert!(model.layout_mode_is_consistent());
        assert_eq!(
            model.panes[&PaneSlot::Left].tabs.len(),
            1,
            "pane state survived"
        );
        assert!(!model.quad());
    }

    #[test]
    fn active_pane_follows_the_grid() {
        let mut model = AppModel::new(LayoutMode::Split);
        model.active_pane = PaneSlot::Right;
        model.set_grid(panes_for(LayoutMode::Single));
        assert_eq!(model.active_pane, PaneSlot::Left);
    }

    #[test]
    fn tabs_showing_and_tab_at_agree() {
        let mut model = AppModel::new(LayoutMode::Split);
        let a = model.next_tab_id();
        let b = model.next_tab_id();
        model
            .pane_mut(PaneSlot::Left)
            .tabs
            .push(Tab::new(a, FsPath::ROOT, "/"));
        model
            .pane_mut(PaneSlot::Right)
            .tabs
            .push(Tab::new(b, FsPath::ROOT, "/"));
        let hits = model.tabs_showing(&FsPath::ROOT);
        assert_eq!(hits.len(), 2);
        for (slot, ix) in hits {
            assert_eq!(
                model.tab_at((slot, ix)).map(|t| t.path.clone()),
                Some(FsPath::ROOT)
            );
            let id = model.tab_at((slot, ix)).map(|t| t.id).unwrap_or(a);
            assert_eq!(model.tab_index(id), Some((slot, ix)));
        }
        assert_eq!(model.tab_index(b), model.tab_index(b));
    }

    #[test]
    fn the_mru_ring_caps_at_the_full_strip_of_a_pane() {
        // `MRU_CAP` is the switcher panel's row budget, not a memory bound (design §3): past it the
        // oldest touch falls off the back, newest first.
        let mut pane = Pane::default();
        for i in 1..=(MRU_CAP as u64) + 8 {
            pane.touch_mru(TabId(i));
        }
        assert_eq!(pane.mru.len(), MRU_CAP);
        assert_eq!(
            pane.mru.front(),
            Some(&TabId(MRU_CAP as u64 + 8)),
            "most recent first"
        );
        assert!(
            pane.mru.iter().all(|id| id.0 > 8),
            "the eight oldest touches are gone"
        );
    }

    #[test]
    fn the_recent_tab_list_is_the_ring_and_then_the_tabs_that_never_earned_a_touch() {
        // Go's `getRecentTabs` (`state.js:73-92`) answers both halves, and the panel needs both: a
        // restored session has an empty ring over a full strip (design §8).
        let mut pane = Pane::default();
        for i in 1..=4 {
            pane.tabs
                .push(Tab::new(TabId(i), FsPath::ROOT, format!("t{i}")));
        }
        pane.touch_mru(TabId(3));
        pane.touch_mru(TabId(1));
        assert_eq!(
            pane.recent_tabs(),
            vec![TabId(1), TabId(3), TabId(2), TabId(4)],
            "the ring in its own order, then the untouched tabs in strip order"
        );
        // An empty ring is the whole strip, in strip order; a full one adds nothing to it.
        let mut blank = Pane::default();
        blank
            .tabs
            .push(Tab::new(TabId(7), FsPath::ROOT, "only".to_string()));
        assert_eq!(blank.recent_tabs(), vec![TabId(7)]);
        let mut ring_only = Pane::default();
        ring_only.touch_mru(TabId(9));
        assert_eq!(
            ring_only.recent_tabs(),
            vec![TabId(9)],
            "a ring entry is listed even while its tab is between frames (the caller prunes it)"
        );
    }

    #[test]
    fn a_change_to_a_directory_marks_itself_and_everything_below_it_once() {
        use zenman_core::path::AbsPath;

        let mut model = AppModel::new(LayoutMode::Split);
        let here = model.next_tab_id();
        let inside = model.next_tab_id();
        let elsewhere = model.next_tab_id();
        let root = AbsPath::try_from(std::path::Path::new("/watched"))
            .unwrap_or_else(|e| panic!("a fixture path parses: {e}"));
        let root = FsPath::from_abs(root);
        model
            .pane_mut(PaneSlot::Left)
            .tabs
            .push(Tab::new(here, root.clone(), "watched"));
        model.pane_mut(PaneSlot::Left).tabs.push(Tab::new(
            inside,
            root.join("sub").unwrap_or(root.clone()),
            "sub",
        ));
        let other = FsPath::from_abs(
            AbsPath::try_from(std::path::Path::new("/other")).unwrap_or_else(|e| panic!("{e}")),
        );
        model
            .pane_mut(PaneSlot::Right)
            .tabs
            .push(Tab::new(elsewhere, other, "other"));
        // The directory itself and the tab deep inside it are stale; the unrelated pane is not.
        assert_eq!(model.mark_stale(&root), 2, "the path and its descendants");
        // Twice more, however many events arrive: the queue is a set, one reload per tab.
        assert_eq!(model.mark_stale(&root), 2);
        assert_eq!(model.mark_stale(&root), 2);
        let queued = model.take_stale();
        assert_eq!(queued.len(), 2, "three events, one reload each");
        assert!(!queued.contains(&elsewhere), "and never the unrelated tab");
        assert!(model.take_stale().is_empty(), "the queue drained");
    }

    #[test]
    fn a_flat_mode_maps_to_the_engine_mode_that_walks_the_same_way() {
        use zenman_core::services::dirs::FlatMode as Core;

        assert_eq!(FlatMode::Off.to_core(), Core::Off);
        assert_eq!(FlatMode::Mixed.to_core(), Core::Mixed);
        assert_eq!(
            FlatMode::Grouped.to_core(),
            Core::Mixed,
            "grouped walks like mixed: the grouping is the pane's render over `rel_path`"
        );
        assert_eq!(FlatMode::MixedNoFolders.to_core(), Core::MixedNoFolders);
        // The one question the engine answers differently — rows, not recursion.
        assert!(!Core::MixedNoFolders.includes_dirs());
        assert!(Core::MixedNoFolders.is_flat());
    }

    #[test]
    fn a_reload_keeps_the_selection_exactly_as_far_as_the_rows_do() {
        // The unit behind [`Tab::prune_selection`], which a page swap calls: plan F21's second half.
        let keys = |ix: usize| match ix {
            0 => Some("kept"),
            1 => Some("gone"),
            _ => None,
        };
        let mut sel = Selection::new();
        sel.apply(SelKind::Single, 0, 2, keys);
        sel.apply(SelKind::RangeAdd, 1, 2, keys);
        assert_eq!(sel.len(), 2);
        // The reloaded listing holds `kept` and `new`; `gone` was deleted out from under the tab.
        sel.retain(2, |ix| match ix {
            0 => Some("kept"),
            _ => Some("new"),
        });
        assert!(
            sel.contains("kept") && !sel.contains("gone"),
            "the selection survives exactly as far as the rows do"
        );
        assert_eq!(sel.origin(), Some("kept"), "and so does the anchor");
    }

    /// The listing half of the same rule as [`Pane::right_click_selection`]: a right-click on a row
    /// already in the selection leaves the multi-selection alone; one outside it replaces it.
    #[test]
    fn a_right_click_folds_the_row_selection_onto_what_it_hit() {
        let keys = |ix: usize| match ix {
            0 => Some("a"),
            1 => Some("b"),
            2 => Some("c"),
            _ => None,
        };
        let mut sel = Selection::new();
        sel.apply(SelKind::Single, 0, 3, keys);
        sel.apply(SelKind::Add, 2, 3, keys);
        assert_eq!(sel.len(), 2, "a and c");
        assert_eq!(sel.origin(), Some("c"), "ctrl-click moved the anchor");
        // Inside the set: untouched — same two keys, same anchor.
        assert!(sel.fold_right_click(2, keys), "a row of the listing");
        assert_eq!(
            sel.len(),
            2,
            "the multi-selection survived its own right-click"
        );
        assert!(sel.contains("a") && sel.contains("c"));
        assert_eq!(sel.origin(), Some("c"), "and so did the range anchor");
        // Outside the set: the pointer names the new subject.
        assert!(sel.fold_right_click(1, keys));
        assert_eq!(sel.len(), 1, "one row, not three");
        assert!(sel.contains("b"));
        assert_eq!(
            sel.origin(),
            Some("b"),
            "a fresh anchor for a fresh subject"
        );
        // A row that is gone is not a target, and changes nothing.
        assert!(!sel.fold_right_click(9, keys));
        assert_eq!(sel.len(), 1);
    }

    #[test]
    fn empty_tab_page_has_no_rows_and_no_more() {
        let tab = Tab::new(TabId(1), FsPath::ROOT, "/");
        assert!(tab.entries.entries.is_empty());
        assert!(!tab.entries.has_more);
        assert_eq!(tab.total, 0);
    }
}

/// The in-cell rename editor (plan §5.8 `modals.rs`: "in-cell `TextEdit` for rename").
///
/// It lives on the [`Tab`], not on the app, for the same reason the selection does: the row it sits
/// in belongs to one tab of one pane, and a tab that reloads out from under it loses both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameEditor {
    /// The row's key (the listing-relative identity `Selection` uses).
    pub key: String,
    /// The name being typed.
    pub buf: String,
    /// The inline refusal — Go's second `alert()`, now in the place the user is already looking.
    pub error: Option<String>,
    /// The names already in the directory (the loaded listing's; the engine's guard is the
    /// authority, this is the fast path).
    pub taken: Vec<String>,
    /// Until the first frame the field holds the keyboard.
    pub fresh: bool,
    /// How many leading characters to select on open — the base name, extension excluded.
    pub select: usize,
}

impl RenameEditor {
    /// Open an editor on `name`: the buffer holds the whole name, the selection holds the base.
    ///
    /// The extension is excluded the way every desktop file manager does it — the split is at the
    /// *last* dot that is not leading, so `.hidden` and `archive.tar.gz` keep their prefixes intact.
    #[must_use]
    pub fn new(key: String, name: &str) -> Self {
        Self {
            key,
            buf: name.to_string(),
            error: None,
            taken: Vec::new(),
            fresh: true,
            select: base_name_len(name),
        }
    }
}

/// Where the base name ends (see [`RenameEditor::new`]).
#[must_use]
pub fn base_name_len(name: &str) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 => dot,
        _ => name.len(),
    }
}

/// The group algebra, away from any widget: the four invariants of this module, one test each, plus the
/// moves the strip and the menus make (`docs/tab-groups-design.md` §2).
#[cfg(test)]
mod groups {
    use super::*;

    /// A pane of `names` ungrouped tabs, and their ids in strip order.
    fn strip(names: &[&str]) -> (Pane, Vec<TabId>) {
        let mut pane = Pane::default();
        let ids: Vec<TabId> = (1..=names.len()).map(|ix| TabId(ix as u64)).collect();
        for (ix, name) in names.iter().enumerate() {
            pane.tabs
                .push(Tab::new(ids[ix], FsPath::ROOT, (*name).to_string()));
        }
        (pane, ids)
    }

    /// The strip order, as tab ids — what `compact` is allowed and not allowed to change.
    fn order(pane: &Pane) -> Vec<TabId> {
        pane.tabs.iter().map(|tab| tab.id).collect()
    }

    #[test]
    fn a_group_is_one_contiguous_run_and_its_label_is_its_colour_until_it_is_named() {
        let (mut pane, ids) = strip(&["one", "two", "three", "four", "five"]);
        let gid = GroupId(1);
        // Non-contiguous on purpose: tabs 0, 3 and 4 (the last *first*, which is where the user was).
        pane.create_group(gid, &[ids[0], ids[4], ids[3]], GroupColor::A)
            .expect("three live tabs");
        assert_eq!(
            pane.members(gid),
            vec![0, 1, 2],
            "the run sits where its first member was: {:?}",
            order(&pane)
        );
        assert_eq!(
            order(&pane),
            vec![ids[0], ids[3], ids[4], ids[1], ids[2]],
            "and the rest of the strip kept its order"
        );
        let group = pane.group(gid).expect("the group exists");
        assert_eq!(group.label(), "Red", "unnamed means named after its colour");
        assert!(group.is_unnamed() && !group.collapsed);
        assert_eq!(pane.tab_color(Some(gid)), Some(GroupColor::A));
        pane.rename_group(gid, "work");
        assert_eq!(pane.group(gid).expect("still there").label(), "work");
        // An empty (or blank) name is the *unnamed* state again, not a label of zero width.
        pane.rename_group(gid, "   ");
        assert_eq!(pane.group(gid).expect("still there").label(), "Red");
        pane.debug_assert_invariants();
    }

    #[test]
    fn two_groups_of_one_colour_are_still_two_groups() {
        // Legal past the ninth group, and `compact` must key on identity: merging by colour here would
        // silently fuse two groups that merely happen to look alike.
        let (mut pane, ids) = strip(&["a", "b", "c", "d", "e", "f"]);
        let (red_a, red_b) = (GroupId(1), GroupId(2));
        pane.create_group(red_a, &[ids[0], ids[2]], GroupColor::A)
            .expect("three");
        pane.create_group(red_b, &[ids[3], ids[5]], GroupColor::A)
            .expect("three");
        // The first group pulled `c` up beside `a`; the second then pulled `f` beside `d`, where `d`
        // had landed. Both runs are tight, and neither swallowed the other.
        assert_eq!(
            order(&pane),
            vec![ids[0], ids[2], ids[1], ids[3], ids[5], ids[4]]
        );
        assert_eq!(pane.members(red_a), vec![0, 1], "{:?}", order(&pane));
        assert_eq!(pane.members(red_b), vec![3, 4], "{:?}", order(&pane));
        pane.rename_group(red_a, "first");
        assert_eq!(pane.group(red_b).expect("kept").label(), "Red");
        pane.debug_assert_invariants();
    }

    #[test]
    fn joining_and_leaving_keep_everything_consistent() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0], ids[1]], GroupColor::B)
            .expect("two");
        assert!(pane.join_group(gid, &[ids[3]]));
        assert_eq!(
            pane.members(gid),
            vec![0, 1, 2],
            "the joiner moved up to the run"
        );
        assert_eq!(pane.group_of(ids[3]), Some(gid));
        // A tab that leaves by itself: the group lives on, the strip does not reorder.
        let before = order(&pane);
        assert_eq!(pane.leave_group(&[ids[3]]), 1);
        assert_eq!(order(&pane), before, "leaving is not a reorder");
        assert_eq!(pane.group_of(ids[3]), None, "it is gone from the group");
        assert!(!pane.join_group(GroupId(99), &[ids[2]]), "no such group");
        pane.debug_assert_invariants();
    }

    #[test]
    fn ungrouping_releases_the_tabs_and_closing_the_last_one_buries_the_group() {
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0], ids[1]], GroupColor::C)
            .expect("two");
        // Ungroup: the tabs are still open, the record is not.
        assert_eq!(pane.ungroup(gid), 2, "two tabs released");
        assert_eq!(pane.tabs.len(), 3, "no tab was closed by ungrouping");
        assert!(pane.group(gid).is_none());
        assert_eq!(pane.tab_color(Some(gid)), None);
        // And the same by closing: one tab left, one tab left none.
        pane.create_group(gid, &[ids[0], ids[2]], GroupColor::C)
            .expect("two again");
        pane.close_tabs(&[ids[2]]);
        assert!(pane.group(gid).is_some(), "one member is still a group");
        pane.close_tabs(&[ids[0]]);
        assert!(
            pane.group(gid).is_none(),
            "the last member closed, so the row went with it"
        );
        assert_eq!(pane.tabs.len(), 1);
        pane.debug_assert_invariants();
    }

    #[test]
    fn a_colour_clash_merges_and_forces_the_survivor_open() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        let (keep, gone) = (GroupId(1), GroupId(2));
        pane.create_group(keep, &[ids[0], ids[1]], GroupColor::A)
            .expect("two");
        pane.create_group(gone, &[ids[2], ids[3]], GroupColor::F)
            .expect("two");
        pane.set_collapsed(gone, true);
        assert_eq!(
            pane.set_group_color(gone, GroupColor::A),
            Some(keep),
            "red was taken, so the merge lands on the group that held it"
        );
        assert_eq!(pane.groups.len(), 1, "one row, not two");
        assert_eq!(pane.members(keep).len(), 4, "four tabs, one group");
        assert!(
            !pane.group(keep).expect("kept").collapsed,
            "a merge never folds tabs the user was looking at"
        );
        assert_eq!(
            pane.members(keep),
            vec![0, 1, 2, 3],
            "both runs moved together: {:?}",
            order(&pane)
        );
        assert_eq!(
            pane.group_of(ids[3]),
            Some(keep),
            "nothing points at the dead id"
        );
        // The boring case: a colour nobody holds is one field write.
        pane.set_group_color(keep, GroupColor::I);
        assert_eq!(pane.group(keep).expect("kept").color, GroupColor::I);
        assert_eq!(pane.group_of(ids[0]), Some(keep));
        assert_eq!(pane.groups.len(), 1);
        pane.debug_assert_invariants();
    }

    #[test]
    fn free_colour_walks_the_palette_and_then_repeats() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
        for (ix, color) in GroupColor::ALL.iter().copied().enumerate() {
            assert_eq!(pane.free_color(), color, "the {}th group", ix + 1);
            pane.create_group(GroupId(ix as u64 + 1), &[ids[ix]], color)
                .expect("one tab");
        }
        assert_eq!(
            pane.free_color(),
            GroupColor::A,
            "past the ninth, colours repeat: a colour is an attribute, not an identity"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    fn closing_tabs_keeps_the_ring_the_selection_and_the_shown_index_honest() {
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        pane.activate(ids[1]);
        pane.select_tab(ids[0], TabSelKind::Toggle);
        pane.close_tabs(&[ids[0], ids[1]]);
        assert_eq!(order(&pane), vec![ids[2]]);
        assert!(
            !pane.tab_sel.contains(&ids[0]),
            "a closed tab cannot be selected"
        );
        assert_eq!(pane.active, 0, "the shown index stayed on the strip");
        assert_eq!(pane.active_id(), Some(ids[2]));
        assert!(pane.mru.iter().all(|id| *id == ids[2]));
        // Closing everything is legal and leaves no dangling state behind.
        pane.close_tabs(&[ids[2]]);
        assert!(pane.tabs.is_empty());
        assert_eq!(pane.active, 0);
        assert_eq!(pane.active_id(), None);
        assert!(pane.tab_sel_anchor.is_none() || pane.tab_sel.is_empty());
        pane.debug_assert_invariants();
    }

    #[test]
    fn the_group_ring_walks_the_same_way_as_the_tab_ring() {
        // `Alt+Z` lists this ring, so a re-touch has to *move* a group, not name it twice, and the
        // oldest one falls off the back just past `MRU_CAP` (design §3).
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let (red, blue) = (GroupId(1), GroupId(2));
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.create_group(blue, &[ids[1], ids[2]], GroupColor::B)
            .expect("two tabs");
        pane.touch_group_mru(red);
        pane.touch_group_mru(blue);
        assert_eq!(pane.group_mru.front(), Some(&blue), "most recent first");
        pane.touch_group_mru(red);
        assert_eq!(
            pane.group_mru.len(),
            2,
            "a re-touch moves, it does not double"
        );
        assert_eq!(
            pane.recent_groups(),
            vec![red, blue],
            "the panel's list is the ring, then the groups the ring does not name"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    fn showing_a_tab_makes_its_group_the_recent_one() {
        // The one rule that keeps the two panels telling the same story: `show` writes both rings, so
        // no caller has to remember the group half (design §3).
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let (red, blue) = (GroupId(1), GroupId(2));
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.create_group(blue, &[ids[2]], GroupColor::B)
            .expect("one tab");
        assert!(pane.show(ids[0]));
        assert_eq!(
            pane.group_mru.front(),
            Some(&red),
            "the shown tab's group heads the ring"
        );
        assert!(pane.show(ids[2]));
        assert_eq!(
            pane.recent_groups(),
            vec![blue, red],
            "and follows the shown tab"
        );
        // A tab with no group is no group's news: the ring keeps the last one that was.
        assert!(pane.show(ids[1]));
        assert_eq!(
            pane.group_mru.front(),
            Some(&blue),
            "an ungrouped tab touches nothing"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    fn burying_a_group_takes_it_out_of_the_ring_too() {
        // Invariant 2 is the ring's business as much as the table's: `Alt+Z` must never offer a group
        // that no tab names any more (design §3).
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let (red, blue) = (GroupId(1), GroupId(2));
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.create_group(blue, &[ids[1], ids[2]], GroupColor::B)
            .expect("two tabs");
        pane.activate(ids[1]);
        assert_eq!(pane.group_mru.front(), Some(&blue));
        pane.close_tabs(&[ids[1], ids[2]]);
        assert!(
            pane.group(blue).is_none(),
            "the last member went, so the row went"
        );
        assert!(
            !pane.group_mru.contains(&blue),
            "and the ring does not name a buried group"
        );
        assert_eq!(
            pane.recent_groups(),
            vec![red],
            "the surviving group is still listed, untouched as it is"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "mru names")]
    fn a_tab_ring_that_names_one_tab_twice_is_a_bug_the_check_catches() {
        let (mut pane, ids) = strip(&["a"]);
        pane.mru.push_back(ids[0]);
        pane.mru.push_back(ids[0]);
        pane.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "mru holds the dead tab")]
    fn a_tab_ring_that_names_a_closed_tab_is_a_bug_the_check_catches() {
        let (mut pane, _ids) = strip(&["a"]);
        pane.mru.push_back(TabId(99));
        pane.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "group_mru names")]
    fn a_group_ring_that_names_one_group_twice_is_a_bug_the_check_catches() {
        let (mut pane, ids) = strip(&["a"]);
        let red = GroupId(1);
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.group_mru.push_back(red);
        pane.group_mru.push_back(red);
        pane.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "group_mru holds the dead group")]
    fn a_group_ring_that_names_a_buried_group_is_a_bug_the_check_catches() {
        let (mut pane, ids) = strip(&["a", "b"]);
        let red = GroupId(1);
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.activate(ids[0]);
        // The ring keeps an id the table no longer holds — what `prune_groups` exists to prevent.
        pane.group_mru.push_back(GroupId(99));
        pane.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "the group ring heads")]
    fn a_group_ring_heading_the_wrong_group_is_a_bug_the_check_catches() {
        let (mut pane, ids) = strip(&["a", "b"]);
        let (red, blue) = (GroupId(1), GroupId(2));
        pane.create_group(red, &[ids[0]], GroupColor::A)
            .expect("one tab");
        pane.create_group(blue, &[ids[1]], GroupColor::B)
            .expect("one tab");
        pane.activate(ids[0]);
        // A writer that touched the ring without showing the tab: the head no longer names the screen.
        pane.touch_group_mru(blue);
        pane.debug_assert_invariants();
    }

    #[test]
    fn the_click_kinds_follow_the_modifiers() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        pane.activate(ids[1]);
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[1]],
            "a click shows and selects"
        );
        pane.select_tab(ids[3], TabSelKind::Toggle);
        assert_eq!(pane.selected_tabs(), vec![ids[1], ids[3]], "ctrl adds");
        pane.select_tab(ids[3], TabSelKind::Toggle);
        assert_eq!(pane.selected_tabs(), vec![ids[1]], "ctrl again removes");
        // A ctrl-click moved the anchor to itself on the way out, so the range runs from there.
        pane.select_tab(ids[0], TabSelKind::Range);
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[0], ids[1], ids[2], ids[3]],
            "shift ranges from the last click to here, in strip order, whatever is folded"
        );
        pane.select_tab(ids[1], TabSelKind::Replace);
        pane.select_tab(ids[3], TabSelKind::Range);
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[1], ids[2], ids[3]],
            "and from the anchor the plain click left"
        );
        pane.select_tab(ids[2], TabSelKind::Replace);
        assert_eq!(pane.selected_tabs(), vec![ids[2]]);
        assert_eq!(pane.active, 1, "a selection is not a navigation");
        assert!(
            !pane.activate(TabId(99)),
            "an id this pane does not have is refused, not clamped"
        );
        assert!(!pane.select_tab(TabId(99), TabSelKind::Replace));
    }

    #[test]
    fn a_tab_the_shell_opens_takes_the_highlight_off_the_one_it_left() {
        // What `ZenApp::open_tab` and a duplicate owe the strip: it edges every selected tab that is
        // *not* the shown one, so the residue of the last activation has to go with the tab it sat on —
        // while a run the user built with ctrl/shift is a choice the shell must not drop.
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        pane.activate(ids[0]);
        assert!(
            pane.show_clearing_residue(ids[1]),
            "the hand-over an open makes"
        );
        assert_eq!(pane.active_id(), Some(ids[1]));
        assert!(
            pane.selected_tabs().is_empty(),
            "the tab it left is selected no more, and the new one claims no membership"
        );
        // Which is what a ctrl-click after an open needs: a run of the tab it hit, and nothing else.
        pane.select_tab(ids[2], TabSelKind::Toggle);
        assert_eq!(pane.selected_tabs(), vec![ids[2]]);
        // A real multi-selection, taken while `b` was the shown tab, survives the same navigation.
        pane.select_tab(ids[1], TabSelKind::Toggle);
        assert_eq!(pane.selected_tabs(), vec![ids[1], ids[2]]);
        assert!(pane.show_clearing_residue(ids[0]));
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[1], ids[2]],
            "the run the user made is not the shell's to drop"
        );
        assert_eq!(
            pane.active_id(),
            Some(ids[0]),
            "and the tab moved all the same"
        );
        // A selection of one on *another* tab is right-click's subject, not an activation's residue.
        pane.select_tab(ids[1], TabSelKind::Replace);
        assert!(pane.show_clearing_residue(ids[2]));
        assert_eq!(pane.selected_tabs(), vec![ids[1]], "so it stays");
        // A pane nobody has clicked has nothing to clear, and gains nothing.
        let (mut fresh, fresh_ids) = strip(&["a", "b"]);
        assert!(fresh.show_clearing_residue(fresh_ids[1]));
        assert!(fresh.selected_tabs().is_empty());
        assert!(
            !pane.show_clearing_residue(TabId(99)),
            "an id this pane does not have is refused, not clamped"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    fn a_right_click_folds_the_selection_onto_what_it_hit() {
        // The rule the tab menu's enablement is read off (`docs/tab-groups-design.md` §6): inside the
        // selection a right-click is a question about the whole set, outside it a question about one tab.
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        pane.select_tab(ids[1], TabSelKind::Replace);
        pane.select_tab(ids[2], TabSelKind::Toggle);
        assert_eq!(pane.selected_tabs(), vec![ids[1], ids[2]]);
        assert!(pane.right_click_selection(ids[1]), "inside the set");
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[1], ids[2]],
            "so the set the menu will act on survives"
        );
        assert!(pane.right_click_selection(ids[3]), "outside the set");
        assert_eq!(
            pane.selected_tabs(),
            vec![ids[3]],
            "and a tab the pointer never touched leaves it"
        );
        assert!(
            !pane.right_click_selection(TabId(99)),
            "a tab that is gone is not a target"
        );
        assert_eq!(pane.selected_tabs(), vec![ids[3]], "and changes nothing");
    }

    #[test]
    fn folding_a_group_never_hides_the_tab_on_screen() {
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0], ids[1]], GroupColor::D)
            .expect("two");
        pane.activate(ids[1]);
        assert!(pane.toggle_collapsed(gid));
        assert!(pane.group(gid).expect("kept").collapsed);
        assert_eq!(
            pane.active_id(),
            Some(ids[1]),
            "collapsing did not move the shown tab out from under the pane"
        );
        assert!(
            pane.activate(ids[0]),
            "and activating inside it does not unfold it either"
        );
        assert!(pane.group(gid).expect("kept").collapsed);
        // `items()` of the strip is what keeps this visible; the model only promises the id is honest.
        assert!(pane.members(gid).contains(&pane.active));
        pane.debug_assert_invariants();
    }

    #[test]
    fn compacting_follows_the_shown_tab_and_is_a_no_op_when_the_runs_are_already_tidy() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        pane.activate(ids[2]);
        // `c` joins a group whose first member is `a`: the compact has to move `c`, and the shown tab
        // is `c`, so `active` (which is an index) has to follow it by id.
        pane.create_group(GroupId(7), &[ids[0], ids[2]], GroupColor::E)
            .expect("two");
        assert_eq!(pane.members(GroupId(7)), vec![0, 1]);
        assert_eq!(
            pane.active_id(),
            Some(ids[2]),
            "the shown tab followed its id"
        );
        assert_eq!(pane.active, 1);
        let before = order(&pane);
        pane.compact();
        assert_eq!(
            order(&pane),
            before,
            "compacting tidy state changes nothing"
        );
        // A pane with no groups at all is not touched by it either.
        let (mut plain, _) = strip(&["a", "b"]);
        plain.compact();
        assert_eq!(plain.tabs.len(), 2);
    }

    #[test]
    fn a_duplicated_tab_stays_in_its_group() {
        let (mut pane, ids) = strip(&["a", "b"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0]], GroupColor::G)
            .expect("one");
        let copy = Tab::duplicate(&pane.tabs[0], TabId(50));
        assert_eq!(copy.group, Some(gid), "Go's duplicateTab kept the colour");
        pane.tabs.insert(1, copy);
        pane.prune_groups();
        pane.compact();
        assert_eq!(pane.members(gid), vec![0, 1]);
        pane.debug_assert_invariants();
    }

    #[test]
    fn dropping_on_a_chip_folds_the_tab_into_that_run() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0], ids[1]], GroupColor::A)
            .expect("two");
        // d onto the chip: it joins, and lands at the tail of the run — not where it was dropped
        // "between", because a chip is a group, not a gap.
        assert!(pane.move_tabs(&[ids[3]], DropTarget::OntoChip(gid)));
        assert_eq!(pane.members(gid), vec![0, 1, 2], "{:?}", order(&pane));
        assert_eq!(order(&pane), vec![ids[0], ids[1], ids[3], ids[2]]);
        assert_eq!(pane.group_of(ids[3]), Some(gid));
        pane.debug_assert_invariants();
    }

    #[test]
    fn dropping_in_a_run_joins_it_and_dropping_outside_one_leaves_it() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d", "e"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[1], ids[2]], GroupColor::B)
            .expect("two");
        // c is in the run; drop e in front of it → e joins, and the run stays one run.
        assert!(pane.move_tabs(&[ids[4]], DropTarget::Before(ids[2])));
        assert_eq!(
            pane.group_of(ids[4]),
            Some(gid),
            "the neighbour's group is the landing"
        );
        assert_eq!(pane.members(gid), vec![1, 2, 3], "{:?}", order(&pane));
        // …and now drag b out to the bare tail: it releases, and the rest of the run closes ranks.
        let b = ids[1];
        assert!(pane.move_tabs(&[b], DropTarget::End));
        assert_eq!(
            pane.group_of(b),
            None,
            "an explicit drop outside a run is how you leave one"
        );
        assert_eq!(pane.members(gid).len(), 2, "b left, c and e stayed");
        assert_eq!(pane.tabs.last().map(|tab| tab.id), Some(b));
        pane.debug_assert_invariants();
    }

    #[test]
    fn the_whole_selection_moves_as_one_block_in_strip_order() {
        let (mut pane, ids) = strip(&["a", "b", "c", "d", "e"]);
        // Selected in the order a click can select them, which is not the order they sit in.
        pane.select_tab(ids[3], TabSelKind::Replace);
        pane.select_tab(ids[1], TabSelKind::Toggle);
        pane.select_tab(ids[0], TabSelKind::Toggle);
        let moving = pane.selected_tabs();
        assert_eq!(
            moving,
            vec![ids[0], ids[1], ids[3]],
            "strip order, whatever the order of the clicks"
        );
        assert!(pane.move_tabs(&moving, DropTarget::After(ids[4])));
        assert_eq!(
            order(&pane),
            vec![ids[2], ids[4], ids[0], ids[1], ids[3]],
            "the block kept its own order"
        );
        pane.debug_assert_invariants();
    }

    #[test]
    fn a_move_ignores_a_tab_that_died_and_still_shows_the_one_it_showed() {
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        pane.activate(ids[1]);
        // The tab under the pointer closed between the drag and the release.
        pane.close_tabs(&[ids[2]]);
        assert!(!pane.move_tabs(&[ids[2]], DropTarget::Before(ids[0])));
        assert_eq!(
            order(&pane),
            vec![ids[0], ids[1]],
            "nothing moved, nothing vanished"
        );
        assert_eq!(
            pane.active_id(),
            Some(ids[1]),
            "and the pane is still showing what it showed"
        );
        // A target that has died is a cancel too, never a drop at the end.
        assert!(!pane.move_tabs(&[ids[0]], DropTarget::After(ids[2])));
        assert!(
            pane.move_tabs(&[ids[0]], DropTarget::End),
            "the empty floor is still a place"
        );
        assert_eq!(order(&pane), vec![ids[1], ids[0]]);
        assert_eq!(
            pane.active_id(),
            Some(ids[1]),
            "and the shown tab followed its id, not its index"
        );
    }

    #[test]
    fn dragging_the_last_tab_of_a_run_out_buries_the_group() {
        let (mut pane, ids) = strip(&["a", "b", "c"]);
        let gid = GroupId(1);
        pane.create_group(gid, &[ids[0]], GroupColor::C)
            .expect("one");
        assert!(pane.move_tabs(&[ids[0]], DropTarget::After(ids[2])));
        assert!(
            pane.group(gid).is_none(),
            "the run is empty, so the row went with it (invariant 2)"
        );
        assert_eq!(order(&pane), vec![ids[1], ids[2], ids[0]]);
        pane.debug_assert_invariants();
    }

    #[test]
    fn ids_come_back_from_the_store_as_they_went() {
        assert_eq!(GroupId(7).to_store(), "g7");
        assert_eq!(GroupId::from_store("g7"), Some(GroupId(7)));
        assert_eq!(GroupId::from_store("g"), None, "a bare prefix is not an id");
        assert_eq!(GroupId::from_store("g1x"), None);
        assert_eq!(
            GroupId::from_store("tab_1_z"),
            None,
            "Go's tab ids are not group ids"
        );
        let mut model = AppModel::new(LayoutMode::Single);
        assert_eq!(
            model.adopt_group_id("g41"),
            GroupId(41),
            "a restored group keeps the id it was saved with"
        );
        assert_eq!(
            model.next_group_id(),
            GroupId(42),
            "and the allocator moved past it, so nothing can collide"
        );
        let fresh = model.adopt_group_id("nonsense");
        assert_eq!(fresh, GroupId(43));
        assert_ne!(model.next_group_id(), fresh);
    }
}

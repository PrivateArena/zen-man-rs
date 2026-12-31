//! The file pane (plan §5.8 `file_pane.rs` row): the column header, the list, the grid, the
//! pagination banner and the empty row.
//!
//! The pane is the shell's biggest view and the smallest possible brain. It owns the **visual
//! order** (which rows exist, in what sequence, which are hidden behind a collapsed group) and the
//! **selection** (which is what that order ranges over), and nothing else. Every question with an
//! answer in the engine leaves as a [`PaneCommand`] — navigation, opening, sorting, paging,
//! refreshing — and the caller (`dock_content`'s adapter, then `ZenApp`) turns it into a `Session`
//! call.
//!
//! # Where each Go behaviour went
//!
//! | Thing | Go (`frontend/js/file-list.js`) | Here |
//! |---|---|---|
//! | Row | 40 px, `8px 20px`, four flex cells (`:69`, `file-list.css:31-62`) | the same, from `theme::Tokens` |
//! | Size cell | `40 B (undefined files)` for an un-warmed directory (`:159-165`) | `--` ([`entry_row::size_cell`]) |
//! | Sort | `data-sort` in the markup, **no click handler** | a header that sorts the loaded rows locally, dirs first in both directions |
//! | Selection | path-keyed set + `anchorPath` (`:475-516`) | [`Selection`], with the anchor kept by key (origin-preserving) |
//! | Pagination | a banner at the end of the list with two buttons (`:179-190`) | the same, *and* scrolling onto it fires `LoadMore` once |
//! | Grid | `minmax(110px,1fr)` tiles, `gap:15px` | the same rule, virtualised by tile row |
//! | Groups | `grouped` flat view with `▶`/`▼` and counts (`:71-96`) | the same, live since step 9d |
//! | Empty | `Directory is empty` (`:104`) | the same |

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use egui::{Id, Pos2, Rect, Sense, Ui};

use zenman_core::entry::{DirPage, FileEntry};
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{PaneSlot, SortColumn, ViewMode};

use crate::dock::DockId;
use crate::jobs_ui::JobSlot;
use crate::keymap::consume_key;
use egui::widgets::text_edit::TextEditState;

use crate::state::{
    DropTarget, FlatMode, GroupId, GroupTarget, GroupVerb, RenameEditor, Selection, SizeTree, Tab,
    TabId, TabSelKind, TreeRow, TreeShared, TreeSrc,
};
use crate::theme::Tokens;
use crate::typing::ci_contains;
use crate::widgets::entry_row::{self, SelectionState, SizeLookup};
use crate::widgets::virtual_list::{
    self, GridSpec, ListSpec, RowColumns, RowEvent, RowHit, RowMetrics, ScrollState, SelKind,
};

/// What the pane asked the shell to do (plan row: `PaneCommand`).
#[derive(Clone, Debug, PartialEq)]
pub enum PaneCommand {
    /// List this path in this tab.
    Navigate(FsPath),
    /// Step the tab's history back.
    Back,
    /// …forward.
    Forward,
    /// `..` — the parent of the listed path.
    Up,
    /// The address bar held something [`FsPath::resolve`] refused (plan §4.2: that *is* the guard).
    BadAddress(String),
    /// One row was opened (Enter or double-click): a directory enters it, a file opens it.
    Open {
        /// Index into the listing, not the visual order.
        ix: usize,
    },
    /// The key-carrying twin of [`Self::Open`] (`docs/size-tree-design.md` §6): a row the tree
    /// shows but the page does not hold has no listing index, so the double-click on one names it
    /// by its [`Tab::row_key`] and the shell resolves it through [`Tab::row_by_key`] before running
    /// the *same* body the index form runs.
    OpenKey {
        /// The row's [`Tab::row_key`], page row or deep tree row alike.
        key: String,
    },
    /// Right-click, on a row or on the background.
    Context {
        /// The row under the cursor, `None` for the empty area.
        ix: Option<usize>,
        /// Where the menu should open.
        at: Pos2,
    },
    /// The key-carrying twin of [`Self::Context`] (design §6): raised by a right-click on a tree
    /// row the page does not hold. The shell resolves the key through [`Tab::row_by_key`] for the
    /// menu's `on_dir`/`on_run` facts and folds the row into the selection exactly the way the
    /// index form does — an unselected deep row is selected by its right-click.
    ContextKey {
        /// The row's [`Tab::row_key`].
        key: String,
        /// Where the menu should open.
        at: Pos2,
    },
    /// The right button is **held** on a directory row: the arm request of the size gesture
    /// (`docs/size-cache-design.md` §11.1, the port of `app.js:93-164`). Sent on every frame the
    /// press stays on the row, which is what makes the frames the decision is built from cheap —
    /// one small command, and only while a hold is actually in flight.
    SizeHold {
        /// The row's [`Tab::row_key`], never its index (see [`HoldSight`]).
        key: String,
        /// The pointer, which is where the ring is drawn.
        at: Pos2,
    },
    /// Measure one directory: the verb the hold fires into, the `Folder size` menu row, and
    /// <kbd>Folder size</kbd> on the keyboard all spell the same thing (§11.2).
    FolderSize {
        /// The row's [`Tab::row_key`]. The shell resolves it again when the command runs, because
        /// the row may have moved — or gone — between the press and the fire.
        key: String,
    },
    /// A primary click on the **target text** of a symlink row: the shell copies the link's absolute target to the system clipboard and toasts, and the row's selection is left alone (the click replaced the normal [`RowEvent::Select`] for that press).
    CopyLinkTarget {
        /// The row's [`Tab::row_key`], the same shape [`Self::FolderSize`] carries.
        key: String,
    },
    /// The 1.5 s right-button hold on a **symlink** row: reveal the target's containing folder in this tab with the target row selected — the link half of the hold gesture, and the verb that **wins** on a symlink-to-dir row (a link gets the reveal, a plain directory keeps the folder-size walk).
    RevealLinkTarget {
        /// The row's [`Tab::row_key`].
        key: String,
    },
    /// Right-click on a **folder that is not a row** — a breadcrumb chip (Go's
    /// `showFolderContextMenu`, wired at `navigation.js:211-215`). The menu acts on `path`, not on the
    /// pane's selection.
    FolderContext {
        /// The chip's path (Go's `data-target-path`).
        path: FsPath,
        /// Where the menu should open.
        at: Pos2,
    },
    /// Right-click on a **tab of the strip** — Go's `showTabContextMenu` (`tabs.js:351-386`). The menu
    /// acts on the tab `id` names, which is *not* necessarily the shown one: the right-click that opens
    /// it must not switch tabs.
    TabContext {
        /// The tab the click landed on. An id and not a strip index, because the command is queued: by
        /// the time it is applied a close or a reorder may have moved that index onto another tab.
        id: TabId,
        /// Where the menu should open.
        at: Pos2,
    },
    /// A column header was clicked.
    Sort(SortColumn),
    /// List ⇄ grid.
    ToggleGrid,
    /// The flat-view dropdown.
    SetFlat(FlatMode),
    /// One more page (`LoadMore` in the plan row).
    LoadMore,
    /// A Size Tree node's triangle was clicked and the fold it opens has **no children listed yet**
    /// (§3's decision D1: the children come from a plain listing of that folder, fetched on the
    /// first fold-out). The pane asks the shell because the shell owns the `Session`:
    /// [`apply_events`] can change view state and cannot read a directory. One command, so one click
    /// is one fold with the children appearing in the frame after it — not a fold now and a fetch
    /// that no longer has a reason to run.
    FoldNode {
        /// The node's key in tab coordinates (§5.1). Never `""`: the root's children are the page.
        key: String,
        /// `true` when the click *opens* the node (which is the only case this command is sent in,
        /// and the field the shell folds to).
        expand: bool,
    },
    /// §11's `… and N more items in <name>` row was clicked: read that node's next page and append
    /// it to its listing. The row disappears when the engine stops handing back a cursor.
    LoadMoreNode {
        /// The node whose listing is truncated — the more row's [`TreeRow::parent`].
        key: String,
    },
    /// Every remaining row (Go's `loadMoreFiles(paneId, true)`).
    LoadAll,
    /// Re-read the directory (`F5`).
    Refresh,
    /// A tab-group verb and the group or tab it was aimed at — the chip's click, the tab menu and the
    /// group menu all end up here (`docs/tab-groups-design.md` §6), each naming its subject by id because
    /// a strip index is worth nothing once the run folds.
    TabGroup {
        /// Chip, or tab.
        target: GroupTarget,
        /// What to do.
        verb: GroupVerb,
    },
    /// Right-click on a group's **chip**: the group's own menu, over the group `id` names.
    GroupContext {
        /// The group the click landed on.
        id: GroupId,
        /// Where the menu opens.
        at: Pos2,
    },
    /// A new tab in this pane.
    NewTab,
    /// Show this tab, and select it that way. An id and not an index into [`crate::state::Pane::tabs`]:
    /// a queued command must not act on a shifted index — the shell resolves the id when it applies the
    /// command, and drops it when the tab is gone.
    SelectTab {
        /// The tab the click landed on.
        id: TabId,
        /// What the modifier keys said the click meant.
        kind: TabSelKind,
    },
    /// A strip drag began on that tab (`docs/tab-groups-design.md` §8). The shell owns the drag — two
    /// strips can be on screen and only one pane's tabs move — and the strip only reports the start and
    /// the release, so the model is never reordered while the pointer is still down.
    BeginTabDrag(TabId),
    /// …and let go over that target, or on nothing at all (`None`, which cancels the drag and changes
    /// no tab order).
    EndTabDrag(Option<DropTarget>),
    /// Close this tab — likewise by id (see [`PaneCommand::SelectTab`]).
    CloseTab(TabId),
    /// Close these tabs in one step: the bulk form of the command above, and the only way to close
    /// several at once, so a group that is wiped takes its MRU entries, its selection and its now-empty
    /// group row with it exactly like a single close does.
    CloseTabs(Vec<TabId>),
    /// Select every loaded row (Go's `selectAll`, `file-list.js:679-691`).
    SelectAll,
    /// Clear the selection (Go's `Esc`, which its key registry never wired).
    SelectNone,
    /// A row's drag began: the shell fills the payload (Go's `dragstart`, `file-list.js:299-306`).
    BeginDrag {
        /// Index into the listing.
        ix: usize,
    },
    /// The key-carrying twin of [`Self::BeginDrag`] (design §6): a drag out of a tree row the page
    /// does not hold. The payload rule is the index form's — a row inside the selection drags the
    /// whole selection, a row outside it drags only itself — and `selection_fs` walks
    /// [`Tab::all_rows`], so a deep selection answers deep paths.
    BeginDragKey {
        /// The row's [`Tab::row_key`].
        key: String,
    },
    /// A drag was released over a **directory row** — Go's `if (isDir)` drop (`file-list.js:320-322`).
    DropInto {
        /// The directory row that was dropped on.
        ix: usize,
        /// <kbd>Ctrl</kbd> was held, which forces a copy (the port's addition; Go reads no modifier).
        copy: bool,
    },
    /// The key-carrying twin of [`Self::DropInto`]: a drop onto a deep folder row. The target
    /// directory is that row's own path ([`Tab::row_abs`]), which is the whole point — the drop
    /// goes *into* the folder the pointer is on, not next to it.
    DropIntoKey {
        /// The directory row's [`Tab::row_key`].
        key: String,
        /// <kbd>Ctrl</kbd> held at release, as in the index form.
        copy: bool,
    },
    /// A drag was released on the pane's own background: `DropIntent::PasteInto{pane}` in the dock's
    /// vocabulary, i.e. into the directory that pane is showing.
    DropOnBackground {
        /// <kbd>Ctrl</kbd> held at release.
        copy: bool,
    },
    /// The in-cell rename committed (Enter or its own accept path).
    CommitRename {
        /// Index into the listing — the row the editor was drawn over.
        ix: usize,
        /// What was typed.
        name: String,
    },
    /// The key-carrying twins of [`Self::BeginRename`]-style arming and of [`Self::CommitRename`]
    /// (design §6): <kbd>F2</kbd> already arms by key (`start_rename` reads the selection), so
    /// [`Self::BeginRenameKey`] is the seam the same arm gets for a named row, and
    /// [`Self::CommitRenameKey`] is what the editor sends when the row it sits on is a tree row
    /// the page does not hold.
    BeginRenameKey {
        /// The row's [`Tab::row_key`].
        key: String,
    },
    /// …and the commit: resolve the key through [`Tab::row_by_key`], then run the index form's
    /// body unchanged.
    CommitRenameKey {
        /// The row's [`Tab::row_key`] — the same string [`Tab::rename_target`] holds.
        key: String,
        /// What was typed.
        name: String,
    },
    /// The in-cell rename was refused (Escape): the row is untouched.
    CancelRename,
}

// --------------------------------------------------------------------------------------- the hold
//
// The 1.5 s right-button hold of `app.js:93-164`, as a pure state machine: the pane owns the
// geometry (only a drawn row knows its own rect), the shell owns the consequence (only the shell
// may ask the engine for a walk). Between them is one command per frame while a hold is in flight.

/// How long the right button must stay down on a directory row before the walk starts — the
/// reference's `HOLD_DURATION = 1500` (`app.js:93-164`), ported at the same length because the
/// gesture is muscle memory for anyone who used the Go build.
pub const HOLD_DURATION: Duration = Duration::from_millis(1_500);

/// The seconds `HOLD_DURATION` is worth on the clock the state machine runs on.
#[must_use]
pub fn hold_seconds() -> f64 {
    HOLD_DURATION.as_secs_f64()
}

/// The row the secondary button is down on, as one painted row reported it.
#[derive(Clone, Debug, PartialEq)]
pub struct HoldSight {
    /// The row's [`Tab::row_key`] — an id and not a painted index, because `row_id(slot, ix)` is
    /// positional and a scroll mid-hold would otherwise hand the walk to whatever slid into the
    /// slot (the repo's own queued-command rule, `PaneCommand::SelectTab`).
    pub key: String,
    /// The row's rect **as painted this frame**: the leave test measures the pointer against the
    /// row where it is now, not where the press started.
    pub rect: Rect,
    /// The pointer, which is where the ring is drawn (`app.js:146-148`'s `updatePosition`).
    pub at: Pos2,
    /// Is it a **directory** row — the `data-dir === "true"` test of `app.js:99`, and the gate on
    /// the timer only. It used to be an early return in [`hold_sight`], which is how the file rows
    /// ended up with no press record at all and therefore no menu out of a release egui eats
    /// (review finding 4): a file's size is `lstat().st_size` so there is nothing to *walk*, but a
    /// right press on its row is a right-click that egui stops calling one at exactly the same
    /// moment as one on a directory.
    pub is_dir: bool,
    /// Is it a **symlink** row: the second half of the arm gate, and the tie-break of the fired verb — a link's hold reveals the target's folder even when the row is also a directory (a symlink-to-dir is `is_dir` **and** `is_symlink`), and a plain directory keeps the walk.
    pub is_link: bool,
}

/// A hold in flight.
#[derive(Clone, Debug, PartialEq)]
pub struct HoldArmed {
    /// The row it is armed on.
    pub key: String,
    /// The tab it is armed on: a tab switch is a different row's story (§11.1's disarming rule).
    pub tab: TabId,
    /// egui's clock at the press (`InputState::time`), **not** a [`std::time::Instant`]: it is the
    /// seam every other timed pane runs on (`ZenApp::tick_group_hover`) and the one a `kittest`
    /// harness drives, which is what lets the 1.5 s be tested without a test that sleeps.
    pub started: f64,
    /// The last position the row reported for the pointer — the press position while the hand stays
    /// still, and the only position a release frame can name (see [`HoldOwed::at`]).
    pub at: Pos2,
}

/// A context menu the pane still owes a row, because the press on it ended without either of the
/// two things that would have asked for one.
///
/// egui stops calling a right press a click at `InputOptions::max_click_duration` (0.8 s,
/// `input_state/mod.rs:115`, read by `InputState::could_any_button_be_click` at `:1551-1563`), which
/// is *before* [`HOLD_DURATION`]: a release in that window asks for no walk (the timer had not
/// reached 1.5 s) and no menu either (`secondary_clicked()` is false, so [`row_event`] answers
/// `None`). Legacy had no such window — its `mouseup` only cleared the timer and the browser's own
/// `contextmenu` opened the menu (`app.js:145-164`). The debt is the port of that behaviour.
#[derive(Clone, Debug, PartialEq)]
pub struct HoldOwed {
    /// The row the press was on, by [`Tab::row_key`] like the hold itself: the row may have moved
    /// between the release and the frame that pays the debt. `None` is the pane's **background
    /// band**, which is not a row and has no key — see [`band_press`].
    pub key: Option<String>,
    /// The last position the row reported for the pointer. The frame that owes the menu has no
    /// [`HoldSight`] to ask (the button is up, so no row claims the press), so the debt carries the
    /// position forward from the frame before the release rather than inventing one.
    pub at: Pos2,
}

/// One frame's verdict of the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldStep {
    /// Nothing armed, nothing seen — the ordinary frame, which is every frame that is not a hold.
    Nothing,
    /// A hold is armed and still waiting.
    Armed,
    /// The armed hold reached [`HOLD_DURATION`] with its row still under the cursor: run the verb.
    Fired,
    /// The armed hold ended before it fired — released, moved off the row, or the row is gone.
    Cancelled,
}

/// The facts one frame offers [`Hold::tick`].
#[derive(Clone, Debug, PartialEq)]
pub struct HoldFrame<'a> {
    /// The row that claims the secondary press this frame — directory or file, see [`HoldSight`]'s
    /// [`is_dir`](HoldSight::is_dir) — `None` when nothing does.
    pub sight: Option<&'a HoldSight>,
    /// The tab being drawn, which the armed row has to belong to.
    pub tab: TabId,
    /// egui's clock, in seconds.
    pub now: f64,
    /// The secondary button is down this frame (`Hold::consumed` lives exactly as long as it is).
    pub down: bool,
    /// A secondary button went **down** this frame. One frame can carry a release and a fresh
    /// press (kittest and a real device both batch events into a pass), and `down` alone cannot
    /// tell the old press from the new one — which is how `consumed` came to eat the *next* row's
    /// click (review finding 5).
    pub pressed: bool,
    /// How far past the row's edge the pointer may go and still count as *on* the row
    /// ([`crate::theme::Tokens::hold_slack`]).
    pub slack: f32,
}

/// The pane's hold state (design §11.1): the armed press, and the flag that says the press has
/// already been answered by a walk — so the click that follows it must not also open the menu
/// (legacy's `isHoldTriggered`, `app.js:150-160`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hold {
    /// The press being held, if any.
    pub armed: Option<HoldArmed>,
    /// `true` between a fire and the release that follows it: the next right-click on a row is the
    /// gesture's own release, not a request for a menu.
    pub consumed: bool,
    /// The press this pane owns *right now*: the row (or band) the button is down on, refreshed
    /// every frame from what the rows reported. The dead-zone debt is keyed to **this** and not to
    /// [`Hold::armed`], because a press egui may eat does not care whether the row under it had a
    /// timer (review finding 4).
    pub press: Option<HoldOwed>,
    /// The menu a release left unasked-for, if any — see [`HoldOwed`]. Paid by [`show`] in the same
    /// frame it is earned, which is what keeps it from leaking into a later listing.
    pub owed: Option<HoldOwed>,
}

impl Hold {
    /// Advance the hold by one frame.
    #[must_use]
    pub fn tick(&mut self, frame: &HoldFrame<'_>) -> HoldStep {
        // The swallow flag belongs to the press that earned it and to nothing after it: the release
        // is the frame whose `secondary_clicked` has to be eaten, and this runs *after* the draw,
        // so clearing here is one frame late in exactly the right direction — unless a **fresh
        // press** arrived in the same frame, which is a different gesture that must answer for its
        // own click (review finding 5: the release of one row and the press of the next can share
        // a frame, and the old flag ate the new row's menu).
        if !frame.down || frame.pressed {
            self.consumed = false;
        }
        // The press record starts from nothing under the same rule: a debt belongs to the press
        // that is live, and `frame.pressed` says a new one is.
        if frame.pressed {
            self.press = None;
        }
        if let Some(sight) = frame.sight {
            // Only a row the pointer is honestly *on* owns the press. Leaving the row is not a
            // release, and a debt left behind by a leave is a menu opened over a row nobody is
            // holding any more — which is the same rule the armed hold applies to its own timer.
            // And a press a **fired** hold already answered is not recorded either: the walk paid
            // for it, and the frames between the fire and the release must not hand the row a menu
            // on top of it (`app.js:150-160`'s `isHoldTriggered`, seen from the debt's side).
            let on_row = sight.rect.expand(frame.slack).contains(sight.at);
            self.press = if on_row && !self.consumed {
                Some(HoldOwed {
                    key: Some(sight.key.clone()),
                    at: sight.at,
                })
            } else {
                None
            };
        }
        let Some(sight) = frame.sight else {
            // No row claims the press this frame: the button came up, the pointer left the row,
            // or the row left the listing (a scroll, a re-sort, a page swap).
            let was_armed = self.armed.take().is_some();
            if !frame.down {
                // …and the reason is the **release**, not a leave: whatever the press was standing
                // on when the button came up is owed the menu, because past `max_click_duration`
                // egui will not call the press a click and so [`row_event`] never asks (§11.1's
                // dead zone, the port of `app.js:145-164`). The debt is keyed to the *press* and
                // not to the timer, so a file row and a directory row are paid the same way; a
                // hold that **fired** dropped its press when it fired, which is why the row that
                // just started a walk still opens nothing.
                self.owed = self.press.take();
            } else {
                // The button is still down and no row claims it: the row the press started on has
                // stopped being painted (a scroll, a re-sort, a page swap), or something outside
                // the listing took the pane's place. A press nobody reports is not owed a menu over
                // the row it left behind — the same rule the leave test applies a frame earlier.
                // The band's record is the exception, and has to be: only [`show`] can see it, and
                // only after this frame has been decided (see [`band_press`]).
                self.press = self.press.take().filter(|owed| owed.key.is_none());
            }
            return if was_armed {
                HoldStep::Cancelled
            } else {
                HoldStep::Nothing
            };
        };
        match &mut self.armed {
            None => {
                // A fired hold still owns *this* press: the button has not come up, so the gesture
                // has already been answered and must not arm a second hold on the same hold.
                if self.consumed {
                    return HoldStep::Nothing;
                }
                // …and so does a *left* row. egui keeps `is_pointer_button_down_on` set on the
                // widget a press started on however far the pointer wanders (`response.rs:640-652`),
                // so a row the cursor abandoned goes on reporting the press. Arming it again would
                // cancel again next frame — an arm/cancel flicker that repaints the ring for a
                // gesture that is over, and leaves the release finding an armed hold whose row it
                // owes a menu to. The arm test is therefore the same geometry the continue test
                // below uses.
                if !sight.rect.expand(frame.slack).contains(sight.at) {
                    return HoldStep::Nothing;
                }
                // §1.7's gate, and `app.js:99`'s `data-dir === "true"`: a file's size is `lstat().st_size`, already painted, so there is nothing to walk and nothing to arm — **except** a symlink, whose hold reveals the target's folder instead (the priority rule: a link row arms for the reveal even when the link is not to a directory, and a symlink-to-dir arms for the reveal and not for the walk).
                //
                // The press record above is already this row's, which is what its release is paid out of — the timer is the only thing a plain file row cannot start.
                if !sight.is_dir && !sight.is_link {
                    return HoldStep::Nothing;
                }
                self.armed = Some(HoldArmed {
                    key: sight.key.clone(),
                    tab: frame.tab,
                    started: frame.now,
                    at: sight.at,
                });
                HoldStep::Armed
            }
            Some(armed) if armed.tab != frame.tab || armed.key != sight.key => {
                // A *different* row claims the press, on a different tab or after a scroll. The old
                // hold is over and the new one starts on this frame's clock — which is the whole
                // point of arming on the key: the row that slid under the cursor does not inherit
                // a timer it never started.
                if !sight.is_dir && !sight.is_link {
                    // …unless the new row is a plain file's, which has no timer to start.
                    //
                    // Its press is still recorded, so its release still gets its menu.
                    self.armed = None;
                    return HoldStep::Cancelled;
                }
                *armed = HoldArmed {
                    key: sight.key.clone(),
                    tab: frame.tab,
                    started: frame.now,
                    at: sight.at,
                };
                HoldStep::Cancelled
            }
            Some(armed) => {
                if !sight.rect.expand(frame.slack).contains(sight.at) {
                    // The pointer is gone from the row. egui keeps the press claimed by the widget
                    // it started on, so this is the only leave test that can be honest. A leave owes
                    // nothing: the row it names is no longer under the cursor, and the button is
                    // still down, so this is not the release the debt is recorded on.
                    self.armed = None;
                    return HoldStep::Cancelled;
                }
                // The position the debt will be paid at, if this press ends before the timer: the
                // release frame reports no sight, so the row's last report is the truth the pane
                // has.
                armed.at = sight.at;
                if frame.now - armed.started >= hold_seconds() {
                    self.armed = None;
                    self.consumed = true;
                    // The walk answered this press; it is not also owed a menu (`app.js:150-160`).
                    self.press = None;
                    return HoldStep::Fired;
                }
                HoldStep::Armed
            }
        }
    }

    /// How far through [`HOLD_DURATION`] an armed press is, `0.0`–`1.0` — the ring's arc, and
    /// `None` when nothing is armed.
    #[must_use]
    pub fn progress(&self, now: f64) -> Option<f32> {
        let armed = self.armed.as_ref()?;
        let held = now - armed.started;
        Some((held / hold_seconds()).clamp(0.0, 1.0) as f32)
    }

    /// How long until an armed press fires — what the frame loop is asked to wait for, so the ring
    /// stays honest without a busy poll (§11.1).
    #[must_use]
    pub fn remaining(&self, now: f64) -> Option<Duration> {
        let armed = self.armed.as_ref()?;
        let left = hold_seconds() - (now - armed.started);
        Some(Duration::from_secs_f64(left.max(0.0)))
    }

    /// Drop the hold: the pane is gone, the tab is gone, the listing moved under it. A row that is
    /// not on screen cannot be owed a menu, so the debt and the row's press record go with the
    /// timer. The **band's** press survives, because the one caller of this is `show`'s empty-listing
    /// branch, which calls it between two frames of a press on the band — and a listing with no rows
    /// in it is nothing but the band.
    pub fn disarm(&mut self) {
        self.armed = None;
        self.owed = None;
        self.press = self.press.take().filter(|owed| owed.key.is_none());
    }
}

/// One row of the visual order: a listing row or a group header.
///
/// A Size Tree tab has **no** entry here: its frame order is [`crate::state::TreeShared::order`],
/// built on the stamp, and `RowOrder` borrows `VisualRowRef::Node` out of that plus
/// [`crate::state::TreeShared::rows`] — a per-frame `VisualRow::Node` slot per tree row was the
/// rev 2.1 review's B5 (three `Vec`s of them per frame), and the `Tree` kind now allocates none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisualRow {
    /// `ix` indexes [`DirPage::entries`].
    Entry(usize),
    /// A flat listing's group header, with its item count.
    Group {
        /// The group's key (its listing-relative directory, `""` for the listing root).
        key: String,
        /// Every loaded row of this group, wherever it sorts (Go's count, `file-list.js:79-86`).
        count: usize,
    },
}

/// Which of the three orders a frame is showing, and therefore which of its two arenas a visual
/// index addresses. Replaces the `grouped: bool` the two-kind days had: a Size Tree tab is neither
/// the page's own order nor the group index, and a bool cannot say that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderKind {
    /// One visual row per loaded entry, the engine's order (`FlatMode::Off` and the flat modes'
    /// ungrouped renders, which is what [`crate::state::FlatMode::SizeTree`] hands the engine).
    Plain,
    /// The page's rows with the group headers interleaved (`FlatMode::Grouped`).
    Grouped,
    /// The tab's cached tree order (`FlatMode::SizeTree`, `docs/size-tree-design.md` §7).
    Tree,
    /// The rows that survived the tab's [`Filter`](crate::typing::Filter) — addressed through `rows`
    /// exactly like [`Self::Grouped`], and named apart because the Vec is there for a different
    /// reason (hidden rows, not headers). A Size Tree tab never gets one: §7's cached order is a
    /// reader's, and rebuilding it per frame to hide rows is the thing §9 forbids.
    Filtered,
}

/// One frame's visual order: the rows the pane shows, in the sequence the user sees.
///
/// It owns an `Arc` clone of the page — never a copy of it — plus, in the grouped case, the
/// header/entry index built once per frame from the loaded page. That index is O(loaded rows), and
/// loaded rows are bounded by the flat-walk cap (`Limits::flat_walk_cap`, Go's 10 000), which is why
/// it cannot be driven by an arbitrary directory size.
///
/// A Size Tree frame adds the third case, and it is the one that *cannot* be built per frame: a
/// fully expanded tree is thousands of rows of `String` pairs, so the order is cached on the tab and
/// this struct clones the `Arc` it lives behind ([`crate::state::TreeShared`], §7). The `tree` handle
/// is a refcount bump for every mode — a non-tree tab clones the process-wide empty shared state,
/// which allocates nothing — so a row can be resolved to its entry without reaching back into the
/// tab that is not borrowed here.
#[derive(Clone, Debug)]
pub struct RowOrder {
    page: Arc<DirPage>,
    rows: Vec<VisualRow>,
    kind: OrderKind,
    /// The tab's shared tree state: the cached frame order (`order`) and the rows it indexes
    /// (`rows`), plus the opened nodes a [`crate::state::TreeSrc::Kids`] row's entry lives in.
    tree: Arc<TreeShared>,
}

impl RowOrder {
    /// Whichever order the tab is in.
    #[must_use]
    pub fn build(tab: &Tab) -> Self {
        let page = Arc::clone(&tab.entries);
        if tab.flat == FlatMode::SizeTree {
            let tree = tab.tree.shared();
            return Self {
                page,
                // §7 as amended by rev 2.2: the **frame order itself** is cached — it is
                // [`TreeShared::order`], written on the same stamp as the rows by
                // [`crate::state::SizeTree::set_rows`] — so a Tree frame builds no `Vec` at all:
                // one `Arc` clone plus a length, and `get`/`entry_at`/`key_at` borrow
                // `tree.order[ix]` + `tree.rows[..]`. Before this, every frame spent a
                // `VisualRow` slot per tree row here, three times a frame — a ~1.9 MB fresh
                // allocation per frame on a 20 000-row expanded tree, exactly what "allocates
                // nothing" forbade. Pinned by
                // `a_tree_frame_borrows_the_cached_order_and_builds_no_rows_vec`.
                rows: Vec::new(),
                kind: OrderKind::Tree,
                tree: Arc::clone(tree),
            };
        }
        if tab.flat == FlatMode::Grouped {
            let rows = group_index(&tab.entries.entries, &tab.collapsed_groups);
            return match tab.filter.needle() {
                None => Self {
                    page,
                    rows,
                    kind: OrderKind::Grouped,
                    tree: SizeTree::empty_shared(),
                },
                Some(needle) => {
                    let rows = drop_hidden(&rows, &page, &needle);
                    Self {
                        page,
                        rows,
                        kind: OrderKind::Filtered,
                        tree: SizeTree::empty_shared(),
                    }
                }
            };
        }
        match tab.filter.needle() {
            // The common path, unchanged: no needle, no `Vec`, visual index == listing index.
            None => Self {
                page,
                rows: Vec::new(),
                kind: OrderKind::Plain,
                tree: SizeTree::empty_shared(),
            },
            Some(needle) => {
                // The survivors, in the engine's order, addressed by their **listing** index — which
                // is why hiding a row cannot move an `Open` onto the wrong file.
                let rows = page
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| ci_contains(&entry.name, &needle))
                    .map(|(ix, _)| VisualRow::Entry(ix))
                    .collect();
                Self {
                    page,
                    rows,
                    kind: OrderKind::Filtered,
                    tree: SizeTree::empty_shared(),
                }
            }
        }
    }

    /// Rows on screen, headers and tree rows included.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.kind {
            OrderKind::Plain => self.page.entries.len(),
            // The cached frame order's own length — no Vec was built to count.
            OrderKind::Tree => self.tree.order.len(),
            OrderKind::Grouped | OrderKind::Filtered => self.rows.len(),
        }
    }

    /// `true` when the listing has no rows at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The cached tree row a visual index shows, `None` for any other kind of row. The one place
    /// the frame index is turned back into its `TreeRow`, so the identity between the two orders
    /// lives here and nowhere else: `order[ix]` says **which** cached row visual row `ix` shows,
    /// and `rows[..]` owns it (§7 — the frame borrowed both, it copied neither).
    #[must_use]
    fn tree_row(&self, ix: usize) -> Option<&TreeRow> {
        let node = *self.tree.order.get(ix)? as usize;
        self.tree.rows.get(node)
    }

    /// The visual row at `ix`, borrowed. `None` past the end — the plain order has one row per
    /// listing entry, the grouped one has headers too, and the tree's rows live in the tab's cached
    /// order rather than in either.
    ///
    /// It used to hand back a `VisualRow::Entry(usize::MAX)` sentinel for the plain order, which any
    /// caller that trusted it would have turned into an out-of-bounds listing index; the borrowed
    /// enum says what it means and costs nothing.
    #[must_use]
    pub fn get(&self, ix: usize) -> Option<VisualRowRef<'_>> {
        match self.kind {
            OrderKind::Plain => (ix < self.page.entries.len()).then_some(VisualRowRef::Entry(ix)),
            OrderKind::Grouped | OrderKind::Filtered => match *self.rows.get(ix)? {
                VisualRow::Entry(entry_ix) => Some(VisualRowRef::Entry(entry_ix)),
                VisualRow::Group { ref key, count } => Some(VisualRowRef::Group { key, count }),
            },
            OrderKind::Tree => self.tree_row(ix).map(VisualRowRef::Node),
        }
    }

    /// The **listing** index a visual row shows — the index [`PaneCommand::Open`] and friends
    /// address the page with.
    ///
    /// `None` for anything the page does not hold: a group header, the tree's synthetic root row,
    /// and a deep node whose entry lives in an opened node's listing rather than in the page (§6).
    /// It answers `None` and not a wrong number on purpose, because every consumer of this index
    /// (`row_event` → `PaneCommand::Open`/`Context`/`BeginDrag`) indexes `tab.entries` with it, and
    /// a stale or invented one opens the wrong file. The key-carrying commands are Step 4's.
    #[must_use]
    pub fn entry_ix(&self, ix: usize) -> Option<usize> {
        match self.kind {
            OrderKind::Plain => (ix < self.page.entries.len()).then_some(ix),
            OrderKind::Grouped | OrderKind::Filtered => match *self.rows.get(ix)? {
                VisualRow::Entry(entry_ix) => Some(entry_ix),
                VisualRow::Group { .. } => None,
            },
            OrderKind::Tree => {
                let row = self.tree_row(ix)?;
                // §11's `… and N more` row owns no entry and no listing slot, like the root row.
                if row.is_more {
                    return None;
                }
                match row.src {
                    TreeSrc::Page(entry_ix) => Some(entry_ix),
                    TreeSrc::Root | TreeSrc::Kids(_) => None,
                }
            }
        }
    }

    /// The entry a visual row shows, `None` for a header and for the tree's root row.
    ///
    /// A tree row resolves through its own [`TreeSrc`] (§7's arena handle): the page for a root
    /// child, the owning node's listing for a deeper one, nothing for the synthetic root. No search,
    /// no allocation, and no clone of either listing.
    #[must_use]
    pub fn entry_at(&self, ix: usize) -> Option<&FileEntry> {
        if self.kind != OrderKind::Tree {
            return self
                .entry_ix(ix)
                .and_then(|entry_ix| self.page.entries.get(entry_ix));
        }
        let row = self.tree_row(ix)?;
        if row.is_more {
            // A label, not a row of the listing (§11): no entry, ever, whatever `src` says.
            return None;
        }
        match row.src {
            TreeSrc::Page(entry_ix) => self.page.entries.get(entry_ix),
            // The row's *owner*, which is the listing its entry was read from — not necessarily
            // the row it is indented under (the orphan rule, `size_tree`'s `reparent`).
            TreeSrc::Kids(entry_ix) => self
                .tree
                .kids
                .get(&row.parent)
                .and_then(|kids| kids.entries.get(entry_ix)),
            TreeSrc::Root => None,
        }
    }

    /// The selection key of a visual row — `None` for a group header, which is not selectable
    /// (Go's `getOrderedSelectablePaths`, `file-list.js:451-471`, skips headers too), and `None`
    /// for the size tree's **root row** for the same reason in the other direction: its key is
    /// `""`, which is the fold-all key (§5.3) and not a row the shell can name. A `Some("")` here
    /// would put an unresolvable key in [`Selection`] and make the row look selected to nothing.
    ///
    /// A tree row's key is the string [`Tab::row_key`] answers for its entry, borrowed out of
    /// `tree.rows[ix].key` — which is why this method and [`RowOrder::get`] borrow `&self` and not
    /// the page: the row is the key's owner, and `Selection::apply` stores that key.
    #[must_use]
    pub fn key_at(&self, ix: usize) -> Option<&str> {
        match self.get(ix)? {
            // Neither the synthetic root row (whose key is the fold-all key, `""`) nor §11's
            // `… and N more` row (which names a *page* and not a file) is selectable, and
            // `ZenApp::move_cursor` skips a row this answers `None` for — which is the whole of
            // "the keyboard cursor never stops on a more row".
            VisualRowRef::Node(row) if row.is_root || row.is_more => None,
            VisualRowRef::Node(row) => Some(row.key.as_str()),
            VisualRowRef::Entry(_) => Some(Tab::row_key(self.entry_at(ix)?)),
            VisualRowRef::Group { .. } => None,
        }
    }

    /// The row's **display name** — what type-ahead matches and what the filter hides on. `None` for
    /// the rows [`Self::key_at`] says are unnamed: a group header, the size tree's root row, and its
    /// `… and N more` label (a page's own row, not a file's, and no keystroke should stop on it).
    #[must_use]
    pub fn name_at(&self, ix: usize) -> Option<&str> {
        match self.get(ix)? {
            VisualRowRef::Node(row) if row.is_more => None,
            _ => self.row_label(ix).map(|(_, name, _)| name),
        }
    }

    /// The selected rows' names, in display order — the status bar's tooltip, and the fix to Go's
    /// insertion-ordered `Array.from(set)` (`file-list.js:569`).
    ///
    /// A tree row's name comes from the row, not from an entry: the root row has none, and a deep
    /// row's is the same string the row paints.
    #[must_use]
    pub fn selected_names(&self, sel: &Selection) -> Vec<String> {
        (0..self.len())
            .filter_map(|ix| {
                let (key, name, _) = self.row_label(ix)?;
                sel.contains(key).then(|| name.to_string())
            })
            .collect()
    }

    /// One row's selection key and display name, **borrowed** — `None` for a row that can be
    /// neither selected nor named (a group header, and the size tree's root row, which has no key
    /// the shell can resolve, §6).
    ///
    /// Both halves live as long as `self`: the tree row's come from `tree.rows[ix]` and the entry
    /// row's from the page, which is exactly why [`Self::key_at`] borrows `&self` too. The status bar
    /// asks this of every row of the listing **every frame**, so nothing here may allocate: a frame
    /// that selects nothing clones no key and no name.
    fn row_label(&self, ix: usize) -> Option<(&str, &str, bool)> {
        match self.get(ix)? {
            VisualRowRef::Node(row) => {
                (!row.is_root).then_some((row.key.as_str(), row.name.as_str(), row.is_dir))
            }
            VisualRowRef::Entry(_) => {
                let entry = self.entry_at(ix)?;
                Some((Tab::row_key(entry), entry.name.as_str(), entry.is_dir))
            }
            VisualRowRef::Group { .. } => None,
        }
    }

    /// The selected rows as the status bar's hover list wants them — the name, the class the glyph
    /// shows, the size — in the same display order [`Self::selected_names`] keeps, stopped at `limit`
    /// because the bar shows a counted head rather than a scrolled list.
    ///
    /// A directory reports the **content size the tab knows** (§10.5), not its `st_size`: the
    /// inode's record is what [`entry_row::size_cell`] refuses to print as a size (the
    /// `(undefined files)` bug's other half), and the tab's [`Tab::sizes`] map now holds the real
    /// answer for every row the engine had a cache row for. A directory nobody has walked is
    /// unknown, and the bar says so with `None` — the same `--` the row above it prints.
    ///
    /// A Size Tree row answers from [`TreeRow::bytes`] instead of asking the map again: the row's
    /// number *is* the cache's answer, resolved once by the order builder (§7), and joining the path
    /// a second time per selected row would both cost a `AbsPath` and risk disagreeing with the
    /// number the row above it is showing.
    ///
    /// `tab` is the listing these rows belong to: the path of a row is the tab's directory plus the
    /// row's `rel_path`, which is a question only the tab can answer correctly (a `RowOrder` index
    /// is a *visual* row, and the order can be the grouped one).
    #[must_use]
    pub fn selected_items(
        &self,
        sel: &Selection,
        tab: &Tab,
        limit: usize,
    ) -> Vec<crate::panels::status_bar::StatusItem> {
        (0..self.len())
            .filter_map(|ix| {
                let (key, name, is_dir) = self.row_label(ix)?;
                if !sel.contains(key) {
                    return None;
                }
                let size = match self.get(ix)? {
                    VisualRowRef::Node(row) => row.bytes,
                    VisualRowRef::Entry(_) => {
                        let entry = self.entry_at(ix)?;
                        if entry.is_dir {
                            tab.row_abs(entry)
                                .as_ref()
                                .and_then(|path| tab.sizes.get(path))
                                .map(|sizes| sizes.bytes)
                        } else {
                            // The same one rule every other reader of `entry.size` applies (F8:
                            // `size_cell`, `size_tree::row_size`, `dialogs/properties`): the wire's
                            // "no size" is a negative, and it is a **0-byte file** here too — a
                            // status bar that said `--` under a row that said `0 B` is the same
                            // two-readings-of-one-file defect, one panel further on.
                            Some(u64::try_from(entry.size.max(0)).unwrap_or(u64::MAX))
                        }
                    }
                    VisualRowRef::Group { .. } => None,
                };
                Some(crate::panels::status_bar::StatusItem {
                    name: name.to_string(),
                    is_dir,
                    size,
                })
            })
            .take(limit)
            .collect()
    }

    /// The keys of every selectable row, in display order.
    ///
    /// A Size Tree contributes every row its tab can name — the root row excluded, because
    /// [`Self::key_at`] says a row with no nameable key is not selectable — so the tree's deep rows
    /// are in the list that `Ctrl+A` and the search reveal walk.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        (0..self.len())
            .filter_map(|ix| self.key_at(ix))
            .map(str::to_string)
            .collect()
    }

    /// The listing index of the row a [`Tab::row_key`] names, `None` when the page no longer has it.
    ///
    /// The inverse of [`Self::key_at`], and needed for the same reason every queued command in this
    /// pane names an id and not a position: a hold is keyed by path, so the menu a release owes has
    /// to be turned back into an index here, against the rows of *this* frame. The answer is a
    /// **listing** index, because that is what [`PaneCommand::Context`]'s `ix` carries (see
    /// [`row_event`], which is the other producer of the same command).
    ///
    /// A Size Tree's deep rows are deliberately not searched: their key names a row the page does
    /// not hold, so there is no listing index to answer, and `None` here is what keeps a held
    /// release on a deep row from opening the *page's* same-named row's menu instead. The debt
    /// path answers them through [`PaneCommand::ContextKey`] (Step 4's key-carrying twin), which
    /// is what the `None` always pointed at — see [`AppModel::show`]'s debt block and
    /// [`RowOrder::has_key`].
    #[must_use]
    pub fn entry_ix_of_key(&self, key: &str) -> Option<usize> {
        self.page
            .entries
            .iter()
            .position(|entry| Tab::row_key(entry) == key)
    }

    /// `true` when some row of **this frame's order** answers `key` — the existence test that
    /// tells "a Size Tree row still on screen, owed its menu" from "a row that is gone, owed
    /// nothing". Linear like [`Self::entry_ix_of_key`], and only ever called on a debt frame.
    #[must_use]
    pub fn has_key(&self, key: &str) -> bool {
        (0..self.len()).any(|ix| self.key_at(ix) == Some(key))
    }
}

/// [`VisualRow`] without the `String`: what [`RowOrder::get`] answers, borrowing the group key and
/// the tree row out of the order instead of cloning them per painted row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VisualRowRef<'a> {
    /// `ix` indexes [`DirPage::entries`].
    Entry(usize),
    /// A flat listing's group header.
    Group {
        /// The group's key.
        key: &'a str,
        /// Rows under the header.
        count: usize,
    },
    /// A Size Tree row, borrowed out of the tab's cached order (`RowOrder`'s `Arc`, §7).
    Node(&'a TreeRow),
}

/// The group index of a flat listing.
///
/// The emission is *run-based*, exactly like Go's (`file-list.js:71-97` compares each row's parent
/// against `currentGroup`): the engine sorts a flat listing by base name, so one directory's rows
/// are **not** contiguous and a group can get more than one header. The count, as in Go, is the whole
/// group's — every loaded row of that key, wherever it sorts — not the run's.
fn group_index(entries: &[FileEntry], collapsed: &BTreeSet<String>) -> Vec<VisualRow> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        *counts.entry(group_of(entry)).or_insert(0) += 1;
    }
    let mut rows = Vec::new();
    let mut index = 0usize;
    while index < entries.len() {
        let key = group_of(&entries[index]);
        let start = index;
        while index < entries.len() && group_of(&entries[index]) == key {
            index += 1;
        }
        let is_collapsed = collapsed.contains(&key);
        rows.push(VisualRow::Group {
            count: counts.get(&key).copied().unwrap_or(index - start),
            key,
        });
        if is_collapsed {
            continue;
        }
        rows.extend((start..index).map(VisualRow::Entry));
    }
    rows
}

/// The rows of a **grouped** order that survive the filter, headers kept only where the group has a
/// visible match under it.
///
/// A collapsed group contributes its header and no entries, so it drops out: there is nothing on
/// screen under that fold for the needle to have matched, and a lone header is the one thing a
/// narrowed listing must not leave behind. The header's `count` stays the *group's* count (Go's
/// number, `file-list.js:79-86`) — the rows the filter hid are still rows of that folder.
fn drop_hidden(rows: &[VisualRow], page: &DirPage, needle: &str) -> Vec<VisualRow> {
    let mut out = Vec::new();
    // The header whose match has not arrived yet, as its index in `rows` — cloned only when a match
    // is emitted under it, so a dropped group costs no `String`.
    let mut held: Option<usize> = None;
    for (ix, row) in rows.iter().enumerate() {
        match row {
            VisualRow::Group { .. } => held = Some(ix),
            VisualRow::Entry(entry_ix) => {
                let keeps = page
                    .entries
                    .get(*entry_ix)
                    .is_some_and(|entry| ci_contains(&entry.name, needle));
                if keeps {
                    if let Some(header) = held.take() {
                        out.push(rows[header].clone());
                    }
                    out.push(row.clone());
                }
            }
        }
    }
    out
}

/// The group a flat row belongs to: the directory half of its listing-relative path, `""` for the
/// listing root (Go's `.`, whose header is labelled `Root` — `file-list.js:74-79`).
#[must_use]
pub fn group_of(entry: &FileEntry) -> String {
    match entry.rel_path.rfind('/') {
        Some(slash) => entry.rel_path[..slash].to_string(),
        None => String::new(),
    }
}

/// Everything the pane draws from (plan row's `PaneModel`, over the as-built `Tab` rather than a
/// second copy of its fields — a `PaneModel` of borrowed halves could not re-sort or select).
pub struct PaneModel<'a> {
    /// Which pane this is; commands come back addressed with it.
    pub slot: PaneSlot,
    /// The shown tab.
    pub tab: &'a mut Tab,
    /// The tab is loading its first page.
    pub loading: bool,
    /// The pane's live jobs (Go had none; the banner's wording uses it).
    pub jobs: &'a [JobSlot],
    /// The row count the last frame showed, for the status bar.
    pub visible_rows: usize,
    /// The drag in flight, if any (step 10c): every directory row and the pane background may claim
    /// its release. Cloned in, because the pane must not hold the app's field across the draw.
    pub drag: Option<crate::drag_drop::DragPayload>,
    /// The rows the *cut* clipboard queues — Go's `.cut-state` class (`file-list.css:41-43`), which
    /// the pane now actually applies: a queued row paints dimmed until the clipboard goes away.
    /// `None` when nothing is queued **or** the queue is a *copy*, which dims nothing. The set is
    /// built once per frame by the shell and shared by every pane, so a pane only ever borrows it.
    pub cut: Option<&'a HashSet<AbsPath>>,
    /// The pane's right-button size-hold, ticked once per frame by [`show`] (design §11.1). It
    /// lives on the [`Pane`](crate::state::Pane), because a `PaneModel` is built fresh every frame
    /// (`dock_content.rs`'s `listing`) and the hold has to outlive one.
    pub hold: &'a mut Hold,
}

/// The visual state of one row: selected, queued in a cut clipboard, both, or neither.
///
/// Pure so the pairing rule is testable without a session: the selection is the pane's own
/// [`Selection`], the cut queue is the engine's clipboard projected onto absolute paths
/// ([`ZenApp::cut_clip`](crate::app::ZenApp::cut_clip)) — host paths only, since a cut queue is
/// host-only (core refuses cutting a member). Go's class was path-keyed too, so the pairing stays
/// a plain set test on the row's [`Tab::row_abs`].
#[must_use]
pub fn row_state(
    entry_abs: Option<&AbsPath>,
    selected: bool,
    cut: Option<&HashSet<AbsPath>>,
) -> SelectionState {
    let queued = match (entry_abs, cut) {
        (Some(path), Some(paths)) => paths.contains(path),
        // No path, or no cut clipboard (a copy clipboard is `None` here): nothing to dim.
        _ => false,
    };
    SelectionState::of(selected, queued)
}

/// Draw one pane body, returning the commands the shell must carry out.
pub fn show(
    ui: &mut Ui,
    panel: &DockId,
    model: &mut PaneModel<'_>,
    tokens: &Tokens,
) -> Vec<PaneCommand> {
    let mut out = Vec::new();
    let drag = model.drag.clone();
    let _ = panel;
    header_row(ui, model, tokens, &mut out);
    // The filter bar sits **above** the column header's rows and below the header itself, so the
    // header the user is filtering stays legible, and so the list simply gets a shorter rect: the
    // bar is allocated, the scroller never learns about it.
    filter_row(ui, model.tab, tokens);
    if let Some(error) = &model.tab.error {
        error_row(ui, tokens, &error.user_message());
    }
    // The pane's own background: a secondary click on the empty space of the listing is the menu's
    // *background* variant (Go cleared the selection there and showed Paste / New Folder,
    // `context-menu.js:108-124`). See the band computation under [`PaneCommand::Context`].
    let bg_rect = ui.available_rect_before_wrap();
    let secondary_down = ui.input(|i| i.pointer.button_down(egui::PointerButton::Secondary));
    // An error is its own state: printing "Directory is empty" underneath it would claim the
    // archive was empty, which is the failure mode §7 row 13 names (step 13b).
    if model.tab.entries.entries.is_empty() && model.tab.error.is_none() {
        // No rows: nothing can claim the press, so a hold that was in flight when the listing
        // emptied is over. §11.1's "a page re-list disarms", in the one branch that draws no rows.
        model.hold.disarm();
        empty_row(ui, tokens, model.loading);
        // Nothing else in the body is interactive, so all of it is the background — allocated after
        // the placeholder's own labels, so exactly one rect owns the pointer (see below).
        let background = ui.interact(
            bg_rect,
            ui.scope_id().with("pane-background"),
            Sense::click(),
        );
        push_background_context(&background, bg_rect, &mut out);
        // …and an empty listing's band is the *only* band this branch draws, so its dead zone is
        // remembered and paid here rather than further down (review finding 4; see [`band_press`]).
        band_press(ui, model.hold, &background, secondary_down);
        if let Some(owed) = model.hold.owed.take()
            && owed.key.is_none()
            && !out
                .iter()
                .any(|command| matches!(command, PaneCommand::Context { .. }))
        {
            let at = ui.input(|i| i.pointer.hover_pos()).unwrap_or(owed.at);
            out.push(PaneCommand::Context { ix: None, at });
        }
        // An empty pane is still a drop target — the cross-pane case where the other side has
        // nothing listed yet.
        if drag.is_some() && background.contains_pointer() && ui.input(|i| i.pointer.any_released())
        {
            out.push(PaneCommand::DropOnBackground {
                copy: ui.input(|i| i.modifiers.ctrl),
            });
        }
        return out;
    }
    // The cached order is **not** rebuilt here. §7's rule is that the paint path is a reader, and
    // Step 3 moved the one `size_tree::refresh` call to the logic pass —
    // `ZenApp::logic::tick_size_trees`, right after `refresh_stale_sizes`, whose answers are the
    // reason most rebuilds happen. A pane that rebuilt on the stamp would still be cheap; a pane
    // that rebuilt on the stamp *and* on the click is where a stale index starts painting the wrong
    // file, so the logic pass owns it and `RowOrder::build` below only ever clones the `Arc`.
    let order = RowOrder::build(model.tab);
    // The banner is painted *after* the scroller, so the scroller must leave its space: a
    // `has_more` pane reserves [`Tokens::load_more_height`] and the banner lands inside it.
    // Unreserved, the banner falls off the bottom of the window, where its buttons sit under
    // later-allocated chrome and eat nothing (plan §9.2 step 8: last-allocated rect wins).
    // Two lines can be owed at the bottom of the pane, and each reserves a band of its own: Go's
    // paging banner, and §8.6's `measuring sizes…` notice. They are independent — a Size Tree tab
    // whose root page is truncated *and* whose walk is running shows both, one above the other —
    // so the reservation is a sum and not an `if`/`else`, which is what keeps the list's height
    // honest when both are up.
    let paging = model.tab.has_more;
    // The walk is the pane's, so is the wait: any size job this tab asked for counts, which is the
    // same set `measure_size` files on and `jobs_ui` clears (`docs/size-tree-design.md` §8.6: no new
    // progress widget, the job strip already says which job is running).
    let measuring = model.tab.flat == FlatMode::SizeTree && !model.tab.pending_size.is_empty();
    let mut reserve = 0.0;
    if paging {
        reserve += tokens.load_more_height;
    }
    if measuring {
        reserve += tokens.load_more_height;
    }
    let list_height = (ui.available_height() - reserve).max(tokens.row_height);
    // A Size Tree tab draws **list** rows even when its view is Grid (§10): the mode's whole
    // content is the indent, the triangle and the bar, and a tile has no left edge to put any of
    // them on. The tab's `view` is untouched, so leaving the mode restores the grid it left.
    let is_grid = model.tab.view == ViewMode::Grid && model.tab.flat != FlatMode::SizeTree;
    let list = ui.allocate_ui(egui::vec2(ui.available_width(), list_height), |ui| {
        if is_grid {
            grid(ui, model, tokens)
        } else {
            list(ui, model, tokens)
        }
    });
    let inner = list.inner;
    let events = inner.events;
    // §11.1's one state check per frame, made from what the rows reported: the hold advances here,
    // not per row, and not in `logic` — only a painted row knows its own rect, and the rect is
    // what the leave test measures the pointer against.
    let now = ui.input(|i| i.time);
    let step = model.hold.tick(&HoldFrame {
        sight: inner.sight.as_ref(),
        tab: model.tab.id,
        now,
        down: secondary_down,
        // A press that starts this frame, which is the one fact `down` cannot carry: a release and a
        // re-press inside a single pass would otherwise let the old gesture's swallow flag eat the
        // new one's click (review finding 5).
        pressed: ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary)),
        slack: tokens.hold_slack,
    });
    match step {
        // The arm request, once per frame while a hold lives: the cursor it carries is where the
        // ring is drawn, and the shell cannot see the row that reported it.
        HoldStep::Armed => {
            if let Some(sight) = &inner.sight {
                out.push(PaneCommand::SizeHold {
                    key: sight.key.clone(),
                    at: sight.at,
                });
            }
        }
        HoldStep::Fired => {
            if let Some(sight) = &inner.sight {
                // The priority rule: a symlink row's hold reveals the target's folder **even when the row is also a directory** (a symlink-to-dir is `is_dir` and `is_symlink`); a plain directory keeps the folder-size walk.
                //
                // The fired hold has already eaten its release's menu either way (`Hold::consumed`), so no context menu is owed.
                let command = if sight.is_link {
                    PaneCommand::RevealLinkTarget {
                        key: sight.key.clone(),
                    }
                } else {
                    PaneCommand::FolderSize {
                        key: sight.key.clone(),
                    }
                };
                out.push(command);
            }
        }
        HoldStep::Nothing | HoldStep::Cancelled => {}
    }
    // An armed hold is an animation and a deadline, and nothing else on screen will ask egui for
    // the frames either of them needs (`jobs_ui::keep_polling` is the same trick for a job).
    if let Some(left) = model.hold.remaining(now) {
        ui.ctx()
            .request_repaint_after(left.max(crate::jobs_ui::REPAINT_CADENCE));
    }
    // The two typed overlays, painted over the rows, and the deadline that un-paints the buffer:
    // an expiring type-ahead string is a deadline like an armed hold is, and nothing else on screen
    // will ask egui for the frame that removes it.
    typed_overlays(ui, model.tab, &order, list.response.rect, tokens, now);
    if let Some(left) = model.tab.type_ahead.remaining(now) {
        let left = Duration::from_secs_f64(left);
        ui.ctx()
            .request_repaint_after(left.max(crate::jobs_ui::REPAINT_CADENCE));
    }
    // The background is the band **below the rows**, never a rect stacked over them: an interactive
    // rect that overlaps the rows' own `ui.interact` rects does not merely lose the click to them,
    // it makes two hover claims disagree every frame and the pane never stops repainting (measured in
    // step 10b: the file-pane tests' `Harness::run` stopped settling inside its `max_steps`). A
    // listing that fills its viewport therefore has no background band — which is the space Go's
    // `.file-list` container leaves over anyway.
    let rows_tall = order.len() as f32 * tokens.row_height;
    let free_top = if is_grid || rows_tall >= list.response.rect.height() {
        list.response.rect.max.y
    } else {
        list.response.rect.min.y + rows_tall
    };
    // The reserved band at the bottom *is* the pagination banner when there is one, and its buttons
    // must stay clickable, so the background never reaches past the scroller's own bottom there.
    let bg_bottom = if reserve > 0.0 {
        list.response.rect.max.y
    } else {
        bg_rect.max.y
    };
    let bg = Rect::from_min_max(
        Pos2::new(bg_rect.min.x, free_top),
        Pos2::new(bg_rect.max.x, bg_bottom.max(free_top)),
    );
    model.visible_rows = order.len();
    apply_events(model, events, &order, &mut out);
    out.extend(inner.commands);
    if model.tab.has_more {
        banner(ui, model, tokens, &mut out);
    }
    if measuring {
        measuring_note(ui, tokens);
    }
    // Allocated **last**: the banner's buttons came earlier and are narrower, so the band cannot eat
    // them, and every row rect is above `bg`'s top edge by construction.
    let background = ui.interact(bg, ui.scope_id().with("pane-background"), Sense::click());
    // A drag let go over the pane's own background lands in the directory the pane shows — the
    // `DropIntent::PasteInto` route. `contains_pointer()` (not `hovered()`), because the dragged row
    // still owns the drag and would otherwise swallow the release.
    if drag.is_some() && background.contains_pointer() && ui.input(|i| i.pointer.any_released()) {
        out.push(PaneCommand::DropOnBackground {
            copy: ui.input(|i| i.modifiers.ctrl),
        });
    }
    // A row's own right-click (if there was one) already produced the request; the background only
    // answers when nothing under the cursor did.
    push_background_context(&background, bg, &mut out);
    // …and the band's own press is remembered while it still reports it (review finding 4: the dead
    // zone was closed for directory rows only, and the band is its third case).
    band_press(ui, model.hold, &background, secondary_down);
    // …and so does a **released press that never got to ask** (§11.1's dead zone). egui stops
    // treating a right press as a click at `InputOptions::max_click_duration` (0.8 s,
    // `input_state/mod.rs:115`), which is *before* [`HOLD_DURATION`] — so a release between the two
    // would start no walk (the timer had not fired) and open no menu (`row_event` saw no
    // `secondary_clicked`). Legacy opened the menu there (`app.js:145-164`), and this is the port of
    // that: the debt the tick recorded is paid as the very command the row would have sent, unless
    // the frame already asked for a menu (a short press, whose click did arrive) — and unless the
    // row is gone, in which case there is nothing to menu. A debt with no key is the band's, which
    // has no row to lose.
    if let Some(owed) = model.hold.owed.take()
        && !out.iter().any(|command| {
            matches!(
                command,
                PaneCommand::Context { .. } | PaneCommand::ContextKey { .. }
            )
        })
    {
        // The live pointer is where the button came up; the debt's own position is the last one
        // the row reported (the press position, if the hand did not move), which is the fallback
        // for a frame that names no pointer at all.
        let at = ui.input(|i| i.pointer.hover_pos()).unwrap_or(owed.at);
        // Resolve the key against **this** frame: the page's index form while the page holds the
        // row (the pre-Step-4 behaviour, unchanged), the key-carrying form for a Size Tree row
        // the order still shows, and nothing for a row that has gone.
        let command = match owed.key.as_deref() {
            None => Some(PaneCommand::Context { ix: None, at }),
            Some(key) => match order.entry_ix_of_key(key) {
                Some(ix) => Some(PaneCommand::Context { ix: Some(ix), at }),
                None => order.has_key(key).then(|| PaneCommand::ContextKey {
                    key: key.to_string(),
                    at,
                }),
            },
        };
        if let Some(command) = command {
            out.push(command);
        }
    }
    out
}

/// Note that the pane's background band owns the secondary press, so that a release inside egui's
/// click dead zone can open the **background** menu (`docs/size-cache-design.md` §11.1, the third
/// case of review finding 4: the pane owed a menu to an armed *hold*, which is a thing only a
/// directory row can start, when what it owes one to is a *press*).
///
/// Can the band see the press? Yes, and only for a moment: it is allocated every frame with
/// `Sense::click()`, so `is_pointer_button_down_on` is set from the frame the press starts on — but
/// `interaction.rs:229-231` drops `potential_click_id` as soon as the press can no longer be a click,
/// and a click-only sense never owns the `potential_drag_id` that keeps a *row* reporting one past
/// 0.8 s. So the press is recorded on the frames that still report it, and the release frame — which
/// reports nothing — is paid out of the record. That is all the pane needs, and it is why this cannot
/// simply ask the response on the release frame.
fn band_press(ui: &Ui, hold: &mut Hold, background: &egui::Response, secondary_down: bool) {
    if secondary_down {
        if background.is_pointer_button_down_on()
            && let Some(at) = background
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.hover_pos()))
        {
            hold.press = Some(HoldOwed { key: None, at });
        }
        return;
    }
    // The button is up. Where there are rows, [`Hold::tick`] ran first and has already moved the
    // record into `owed`; this is the branch that draws none, so the move happens here.
    if hold.owed.is_none() {
        hold.owed = hold.press.take();
    }
}

/// The background variant of [`PaneCommand::Context`], once per frame at most.
fn push_background_context(
    background: &egui::Response,
    bg_rect: egui::Rect,
    out: &mut Vec<PaneCommand>,
) {
    if !background.secondary_clicked() {
        return;
    }
    if out
        .iter()
        .any(|command| matches!(command, PaneCommand::Context { .. }))
    {
        return;
    }
    out.push(PaneCommand::Context {
        ix: None,
        at: background
            .interact_pointer_pos()
            .unwrap_or(Pos2::new(bg_rect.min.x, bg_rect.min.y)),
    });
}

/// The two anchored halves of a full-width band, split at its centre (see [`band_at`]).
#[must_use]
pub fn band(whole: Rect) -> (Rect, Rect) {
    band_at(whole, 0.5)
}

/// The two anchored halves of a full-width band (15c D7): the left controls start at the pane's left
/// edge, the right controls end at its **right** edge, and the halves are disjoint by construction —
/// so neither group can eat the other's clicks (rule 10) and neither can be pushed out of a narrow
/// pane. The band is reserved *before* the groups are placed in it, which is step 8's
/// `load_more_height` lesson: reserve the height, then let the container fill it.
#[must_use]
pub fn band_at(whole: Rect, share: f32) -> (Rect, Rect) {
    let mid = whole.min.x + whole.width() * share;
    (
        Rect::from_min_max(whole.min, Pos2::new(mid, whole.max.y)),
        Rect::from_min_max(Pos2::new(mid, whole.min.y), whole.max),
    )
}

/// The filter field's width: room to read a name fragment in, and narrow enough that the bar never
/// pushes the column header it belongs to out of a half-width pane.
const FILTER_FIELD_WIDTH: f32 = 200.0;
/// How far the typed overlays sit in from the listing's own edges — the buffer is right-aligned
/// because the size column is the quiet one — and how far below the listing's top the "nothing
/// matches" note starts.
const OVERLAY_INSET: f32 = 8.0;
const OVERLAY_DROP: f32 = 4.0;

/// The pane's **filter bar** (<kbd>Ctrl+I</kbd>, [`crate::typing::Filter`]): the tier between
/// type-ahead and the quick-find dialog. Whatever is in the field hides the loaded rows whose name
/// does not contain it, and nothing is asked of the engine — no walk, so no recursion, so the bar can
/// only ever narrow the folder that is already on screen.
///
/// Drawn only while the bar is open, which is why every pane that never saw the chord lays out as it
/// did before. Of the keys the bar is associated with, this draw owns only <kbd>Enter</kbd> — hand
/// the keyboard to the list, keep the needle. <kbd>Escape</kbd> and <kbd>Ctrl+I</kbd> are answered
/// by [`ZenApp::handle_keys`](crate::app::ZenApp::handle_keys), which now makes its one exception to
/// plan F15's text-field stand-down for them. <kbd>Escape</kbd> *cannot* be answered here: egui
/// surrenders a focused field in its own event pass, so `field.has_focus()` is already `false` in the
/// frame the key lands in, and a rung written against that reading is dead code whose key goes to
/// `Command::SelectNone`. What this draw owns instead is the **claim**
/// ([`Filter::set_had_focus`](crate::typing::Filter::set_had_focus)) — last frame's answer to "who
/// owned the keyboard" — which is the evidence the logic pass reads.
fn filter_row(ui: &mut Ui, tab: &mut Tab, tokens: &Tokens) {
    if !tab.filter.is_open() {
        return;
    }
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Filter")
                .size(tokens.font_size - 1.0)
                .color(tokens.text_muted),
        );
        let mut text = tab.filter.text().to_owned();
        let field = ui.add(
            egui::TextEdit::singleline(&mut text)
                .hint_text("show only names containing…")
                .desired_width(FILTER_FIELD_WIDTH)
                .font(tokens.font()),
        );
        if tab.filter.wants_focus() {
            // Once, not every frame: re-asking for focus each frame is a repaint that never settles.
            field.request_focus();
            tab.filter.took_focus();
        }
        if text != tab.filter.text() {
            tab.filter.set_text(text);
        }
        // The claim for the logic pass, recorded **before** any key of this frame is answered: it is
        // last frame's answer to "who owns the keyboard", and it is what tells an <kbd>Escape</kbd>
        // typed into the bar from one pressed over the list.
        tab.filter.set_had_focus(field.has_focus());
        if field.has_focus() && consume_key(ui, egui::Key::Enter) {
            // <kbd>Enter</kbd> hands the keyboard to the list and *keeps* the bar: the point of the
            // tier is a narrowed listing to walk with the arrows.
            field.surrender_focus();
        }
        if ui
            .small_button("×")
            .on_hover_text("Close the filter (Ctrl+I)")
            .clicked()
        {
            tab.filter.close();
        }
    });
}

/// The typed overlays, both **painted** over the listing's own rect and never allocated beside it:
/// the type-ahead buffer, which must not change the geometry of the rows it is jumping through, and
/// the "nothing matches" answer, which belongs where the rows would have been.
fn typed_overlays(ui: &mut Ui, tab: &Tab, order: &RowOrder, rect: Rect, tokens: &Tokens, now: f64) {
    if tab.type_ahead.is_live(now) {
        ui.painter().text(
            Pos2::new(
                rect.max.x - OVERLAY_INSET,
                rect.min.y + tokens.row_height / 2.0,
            ),
            egui::Align2::RIGHT_CENTER,
            tab.type_ahead.text(),
            tokens.font(),
            tokens.accent,
        );
    }
    if tab.filter.is_active() && order.is_empty() {
        ui.painter().text(
            Pos2::new(rect.min.x + OVERLAY_INSET, rect.min.y + OVERLAY_DROP),
            egui::Align2::LEFT_TOP,
            format!(
                "Nothing in this folder matches \u{201c}{}\u{201d}",
                tab.filter.text()
            ),
            tokens.font(),
            tokens.text_muted,
        );
    }
}

/// The column header: four sortable cells, the active one carrying the arrow.
///
/// Go's markup had `data-sort="name|size|date"` and **no handler at all** — plan §2.3's bug list,
/// §6.2's "Sort is clickable". Clicking the active column flips the direction; the rows re-sort
/// locally (`PaneCommand::Sort` → [`Tab::resort`]), which is what keeps the scroll position.
fn header_row(ui: &mut Ui, model: &PaneModel<'_>, tokens: &Tokens, out: &mut Vec<PaneCommand>) {
    let columns = columns_of(model.tab.flat);
    // §9: in a Size Tree the arrow describes **the tree's** order, which lives in `tab.tree` and is
    // the number `size_tree::build` sorted by. Reading `tab.sort` here would draw an arrow over a
    // queue that is not in that order. The command emitted is still `Sort(column)`; `run_command`
    // routes it back to the same field this reads.
    let sort = if model.tab.flat == FlatMode::SizeTree {
        model.tab.tree.sort()
    } else {
        model.tab.sort
    };
    let (row_rect, _) = ui.allocate_at_least(
        egui::vec2(ui.available_width(), tokens.header_row_height),
        egui::Sense::hover(),
    );
    if ui.is_rect_visible(row_rect) {
        ui.painter().rect_filled(row_rect, 0.0, tokens.bg_card);
        ui.painter()
            .hline(row_rect.x_range(), row_rect.max.y - 1.0, tokens.hairline());
    }
    let cells = entry_row::column_rects(row_rect, &columns, tokens);
    // Go's own four labels (`index.html:188-191`): *Name*, *Relative Path*, *Size*, *Modified*. The
    // rel-path column is **not** a sort control — Go's markup gives it no `data-sort`, and core has
    // no "relative path" sort column (`SortColumn` is `Name|Size|Date|Mode|Ext`, and its `Ext` arm
    // sorts by name, `api/dir.go:315`), so labelling it "Path" and making it sortable would promise
    // a sort that cannot happen. It is a header, like Go's.
    let labels: [(&str, Option<SortColumn>); 4] = [
        ("Name", Some(SortColumn::Name)),
        ("Relative Path", None),
        ("Size", Some(SortColumn::Size)),
        ("Modified", Some(SortColumn::Date)),
    ];
    for (rect, (label, column)) in cells.iter().zip(labels) {
        let Some(column) = column else {
            if columns.rel > 0.0 {
                // The flat listing's non-sortable path header (`file-list.css:206-211`) —
                // painted, never allocated: decoration that allocates a rect over an interactive
                // one steals the click in this egui fork (plan §9.2 step 8, the row-painting rule).
                let mut job = egui::text::LayoutJob::simple(
                    (*label).to_owned(),
                    egui::FontId::proportional(tokens.font_size - 1.0),
                    tokens.text_muted,
                    rect.width().max(1.0),
                );
                job.wrap = egui::text::TextWrapping {
                    max_width: rect.width().max(1.0),
                    max_rows: 1,
                    break_anywhere: true,
                    overflow_character: Some('…'),
                };
                let galley = ui.painter().layout_job(job);
                ui.painter().galley(
                    egui::pos2(rect.min.x, rect.center().y - galley.size().y / 2.0),
                    galley,
                    tokens.text_muted,
                );
            }
            continue;
        };
        let active = sort.column == column;
        let glyph = if !active {
            ""
        } else if sort.descending {
            " ▼"
        } else {
            " ▲"
        };
        let button = egui::Button::new(
            egui::RichText::new(format!("{label}{glyph}"))
                .color(if active {
                    tokens.text_main
                } else {
                    tokens.text_muted
                })
                .size(tokens.font_size - 1.0)
                .strong(),
        )
        .frame(false);
        let text = ui.put(*rect, button);
        let response = text
            .clone()
            .on_hover_text(format!("Sort by {label} (click again to reverse)"));
        if response.clicked() {
            out.push(PaneCommand::Sort(column));
        }
    }
}

/// The flex table this listing uses: the flat columns appear exactly when rows carry a `rel_path`
/// (`file-list.css:204-224`).
#[must_use]
pub fn columns_of(flat: FlatMode) -> RowColumns {
    match flat {
        FlatMode::Off => RowColumns::LIST,
        // The tree's own table (`docs/size-tree-design.md` §10): no rel-path column, because the
        // indentation says what it said, and a wider size cell, because the share bar lives there.
        FlatMode::SizeTree => RowColumns::TREE,
        FlatMode::Mixed | FlatMode::MixedNoFolders | FlatMode::Grouped => RowColumns::FLAT,
    }
}

/// What one frame of a scroller produced: the rows' own events, and the commands the in-cell editor
/// and the drop targets added while they were painted.
pub struct ListOut {
    /// The row events, applied by [`apply_events`].
    pub events: Vec<RowEvent>,
    /// The commands, handed straight to the shell.
    pub commands: Vec<PaneCommand>,
    /// The directory row the secondary button was down on, if any — the hold's whole input, and
    /// `None` on every ordinary frame ([`hold_sight`]).
    pub sight: Option<HoldSight>,
}

/// What one frame of the hold needs, gathered once (never per row).
#[derive(Clone, Copy, Debug)]
struct HoldWatch {
    /// The secondary button is down this frame — the only frame shape in which a row is asked
    /// anything about the hold at all.
    down: bool,
    /// A hold has fired and its release is still owed an answer: the next `secondary_clicked` is
    /// the gesture's own tail, not a request for the menu (`app.js:150-160`).
    swallow: bool,
    /// The pointer, for the ring and for the leave test.
    pointer: Option<Pos2>,
}

/// The row list.
fn list(ui: &mut Ui, model: &mut PaneModel<'_>, tokens: &Tokens) -> ListOut {
    let metrics = row_metrics(tokens, model.tab.flat);
    let mut scroll = take_scroll(model.tab);
    // The editor comes *out* of the tab: the scroller borrows the tab immutably to paint rows, and the
    // editor is the one piece of pane state that a draw mutates.
    let mut editor = model.tab.rename_editor.take();
    // And it is seeded *here*, before a single row is painted: the row a fresh `rename_target` names
    // has already given its name text up to the field ([`is_renaming`]), so an editor that only
    // appeared once the rows were drawn would blink the name out for a frame.
    finish_editor(model.tab, &mut editor);
    let order = RowOrder::build(model.tab);
    let drag = model.drag.clone();
    let mut commands = Vec::new();
    let tab: &Tab = model.tab;
    let size_of = |path: &AbsPath| tab.sizes.get(path).copied();
    let partial_of = |path: &AbsPath| tab.sizes_partial.contains(path);
    let slot = model.slot;
    let watch = hold_watch(ui, model.hold);
    let facts = RowFacts {
        sizes: SizeLookup(&size_of, &partial_of),
        cut: model.cut,
        watch,
    };
    let mut sight: Option<HoldSight> = None;
    let events = virtual_list::show_list(
        ui,
        ListSpec {
            id: pane_id(slot),
            rows: order.len(),
            metrics: &metrics,
            has_more: tab.has_more,
        },
        |ix| row_id(slot, ix),
        |ui, ix, hit| {
            let event = paint_row(ui, hit, ix, &order, tab, &facts, tokens);
            paint_row_overlay(
                ui,
                hit,
                ix,
                &order,
                tab,
                &facts,
                tokens,
                &drag,
                &mut editor,
                &mut commands,
            );
            if watch.down && sight.is_none() {
                sight = hold_sight(&order, ix, hit, watch.pointer);
            }
            event
        },
        &mut scroll,
    );
    model.tab.scroll = scroll;
    // Back in the tab it came from, in step with the arming (a commit or a cancel that the shell has
    // since applied leaves `rename_target` empty, and the editor goes with it).
    finish_editor(model.tab, &mut editor);
    model.tab.rename_editor = editor;
    ListOut {
        events,
        commands,
        sight,
    }
}

/// The icon grid.
fn grid(ui: &mut Ui, model: &mut PaneModel<'_>, tokens: &Tokens) -> ListOut {
    let metrics = row_metrics(tokens, model.tab.flat);
    let mut scroll = take_scroll(model.tab);
    let order = RowOrder::build(model.tab);
    let mut commands: Vec<PaneCommand> = Vec::new();
    let tab: &Tab = model.tab;
    let size_of = |path: &AbsPath| tab.sizes.get(path).copied();
    let partial_of = |path: &AbsPath| tab.sizes_partial.contains(path);
    let slot = model.slot;
    let watch = hold_watch(ui, model.hold);
    let facts = RowFacts {
        sizes: SizeLookup(&size_of, &partial_of),
        cut: model.cut,
        watch,
    };
    let drag = model.drag.clone();
    let mut sight: Option<HoldSight> = None;
    let events = virtual_list::show_grid(
        ui,
        GridSpec {
            base: ListSpec {
                id: pane_id(slot),
                rows: order.len(),
                metrics: &metrics,
                has_more: tab.has_more,
            },
            min_tile: tokens.grid_tile_min,
            gap: tokens.grid_gap,
        },
        |ix| row_id(slot, ix),
        |ui, ix, hit| {
            let event = paint_row(ui, hit, ix, &order, tab, &facts, tokens);
            // A grid tile is a drop target too; the in-cell editor is a list-view thing (a tile has
            // no name cell to sit in, and Go had no grid view at all).
            if drag.is_some() {
                drop_target(ui, hit, ix, &order, tokens, &mut commands);
            }
            if watch.down && sight.is_none() {
                sight = hold_sight(&order, ix, hit, watch.pointer);
            }
            event
        },
        &mut scroll,
    );
    model.tab.scroll = scroll;
    ListOut {
        events,
        commands,
        sight,
    }
}

/// The frame's hold facts, read **once** — the per-row question is a flag test behind this gate,
/// which is what keeps the hold off the frame's cost when nobody is holding anything.
fn hold_watch(ui: &Ui, hold: &Hold) -> HoldWatch {
    HoldWatch {
        down: ui.input(|i| i.pointer.button_down(egui::PointerButton::Secondary)),
        swallow: hold.consumed,
        pointer: ui.input(|i| i.pointer.hover_pos()),
    }
}

/// What one painted row says about the frame's press: `Some` when *this* row is the one the
/// secondary button is down on.
///
/// It reports a **file** row as readily as a directory one and says which it is
/// ([`HoldSight::is_dir`]): the gate of `app.js:99` belongs to the timer, which only a directory can
/// fire, and not to the debt, which any row's release can earn (review finding 4). The frame cost is
/// unchanged either way — `is_pointer_button_down_on` is true for at most one widget, so at most one
/// key is cloned per pane per frame, and only while the right button is down.
///
/// `Response::is_pointer_button_down_on` is set from the press frame onwards and holds while the
/// pointer wanders (`response.rs:651`), so the rect test is [`Hold::tick`]'s, against the rect this
/// frame painted — a row that scrolled away reports nothing, and the hold cancels on the key.
fn hold_sight(
    order: &RowOrder,
    ix: usize,
    hit: &RowHit<'_>,
    pointer: Option<Pos2>,
) -> Option<HoldSight> {
    let entry = order.entry_at(ix)?;
    if !hit.response.is_pointer_button_down_on() {
        return None;
    }
    let at = hit.response.interact_pointer_pos().or(pointer)?;
    Some(HoldSight {
        key: Tab::row_key(entry).to_string(),
        rect: hit.rect,
        at,
        is_dir: entry.is_dir,
        is_link: entry.is_symlink,
    })
}

/// What a row asks about the frame, once the tab and the visual order are settled: the directory-size
/// answers and the cut queue. A struct rather than two arguments because the crate denies
/// `too_many_arguments` and the row painter was already at the limit — and because the two *are*
/// one thing: the facts the engine holds that a drawn row needs.
struct RowFacts<'a> {
    /// The tab's own size map, as a [`SizeLookup`] the row asks with the entry's path
    /// ([`Tab::sizes`], design §10.2) plus the lower-bound flags beside it
    /// ([`Tab::sizes_partial`], §10's `~`). It used to be a closure over `Session::cached_dir_sizes`,
    /// which the row called *per frame per directory*; the map is a memory read of state the shell
    /// already refreshed once per page.
    sizes: SizeLookup<'a>,
    /// The frame's cut queue, as [`PaneModel::cut`]: the rows that paint dimmed.
    cut: Option<&'a HashSet<AbsPath>>,
    /// The frame's hold facts, read once by [`hold_watch`] so the per-row question stays a flag
    /// test behind a gate that is false on every ordinary frame.
    watch: HoldWatch,
}

/// Draw one visual row and read its click.
fn paint_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    ix: usize,
    order: &RowOrder,
    tab: &Tab,
    facts: &RowFacts<'_>,
    tokens: &Tokens,
) -> Option<RowEvent> {
    if let Some(VisualRowRef::Node(_)) = order.get(ix) {
        return paint_node_row(ui, hit, ix, order, tab, facts, tokens);
    }
    let Some(entry) = order.entry_at(ix) else {
        // A group header row.
        let Some(VisualRowRef::Group { key, count }) = order.get(ix) else {
            return None;
        };
        let collapsed = tab.collapsed_groups.contains(key);
        entry_row::paint_group_header(
            ui,
            hit,
            if key.is_empty() { "Root" } else { key },
            count,
            collapsed,
            tokens,
        );
        return hit.response.clicked().then(|| RowEvent::GroupToggle {
            key: key.to_string(),
        });
    };
    let entry_ix = order.entry_ix(ix)?;
    let key = Tab::row_key(entry);
    let path = tab.row_abs(entry);
    let sel = row_state(path.as_ref(), tab.sel.contains(key), facts.cut);
    let renaming = is_renaming(tab, entry);
    // The symlink target text: a **list** row of a link whose target resolved, with the editor out of the name cell (the editor owns the name while it is open, and the target is measured off the name's width).
    //
    // Archive rows never carry one: their `row_abs` is the container and the resolve pass leaves their cache empty, so the read below answers `None` there by construction — the store test keeps the intent visible.
    let target_text: Option<String> = if tab.view != ViewMode::Grid && !renaming {
        symlink_target_text(tab, path.as_ref())
    } else {
        None
    };
    // The span the painter draws the `> {target}` text into: the same helper off the same context the row is painted with, so the hit-test below and the pixels above cannot disagree.
    let target_span = target_text.as_deref().and_then(|target| {
        entry_row::link_target_span(
            ui.ctx(),
            entry_row::list_name_rect(hit.rect, &hit.metrics.columns, tokens),
            &entry.name,
            target,
            tokens.font_size,
        )
    });
    if tab.view == ViewMode::Grid {
        entry_row::paint_grid_tile(ui, hit, entry, sel, tokens);
    } else {
        entry_row::paint_list_row(
            ui,
            hit,
            entry_row::RowSpec {
                entry,
                path: path.as_ref(),
                sel,
                // The editor owns this row's name from here on: `rename_rects` puts its glyph box on
                // the rect this call would otherwise paint the name into, so painting both would show
                // the old name behind the new one. The icon is *not* part of that deal.
                renaming,
                link_target: target_text.as_deref(),
            },
            &hit.metrics.columns,
            &facts.sizes,
            tokens,
        );
    }
    // The hover card of a symlink row whose target resolved: the target and the two gestures it unlocks.
    //
    // `on_hover_ui` and not `on_hover_text`: the text form would offer the target path as the widget's a11y *name* (the note in `tab_bar`'s tab tooltip), and the row's name is what `get_by_label` must keep finding.
    if let Some(target) = target_text.as_deref() {
        hit.response.clone().on_hover_ui(|ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            ui.label(format!("Target: {target}"));
            ui.label("Click the target to copy it · Hold right-click to reveal its folder");
        });
    }
    // The decoration paints and never allocates, so the row's a11y node comes from here: one
    // node per row, labelled with the entry name (`Response::widget_info`, plan §9.2 step 8).
    let name = entry.name.clone();
    hit.response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(name.as_str().into());
        info
    });
    let mut event = row_event(hit, ix, entry_ix, facts.watch.swallow);
    // A primary click that started on the target text is a **copy**, not a select: the decode is the twisty's pattern (`interact_pointer_pos` is where the press began, and the span is the rect the painter drew the text into).
    //
    // Double-click keeps its `Activate` precedence inside `row_event`, and a drag out of the row keeps its grab — only the `Select` outcome is replaced, and only for that press.
    if let Some(span) = target_span
        && matches!(event, Some(RowEvent::Select { .. }))
        && hit
            .response
            .interact_pointer_pos()
            .is_some_and(|p| span.contains(p))
    {
        event = Some(RowEvent::CopyTarget {
            key: key.to_string(),
        });
    }
    event
}

/// The display string of a symlink row's resolved target, or `None` for every row that paints no target text: an archive tab (whose `row_abs` is the *container*, and whose cache the resolve pass never fills), a row without an absolute path, or a target whose read failed.
fn symlink_target_text(tab: &Tab, path: Option<&AbsPath>) -> Option<String> {
    let path = path?;
    if tab.path.store.is_archive() {
        return None;
    }
    tab.link_targets
        .get(path)
        .and_then(|target| target.as_ref())
        .map(AbsPath::to_string_lossy)
}

/// Draw one **Size Tree** row and read its click (`docs/size-tree-design.md` §10).
///
/// The row is painted from the cached [`TreeRow`] and, where it has one, from its entry; the events
/// are the interesting half, and they are read out of the row's *own* response rather than from a
/// second interaction rect, because in this egui fork "decoration that allocates a rect over an
/// interactive one steals the click" (see the band's note in [`show`]). The triangle is therefore
/// geometry, not a widget: [`entry_row::twisty_rect`] says where it is, and the press position the
/// row's response already reports says whether the click belonged to it.
fn paint_node_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    ix: usize,
    order: &RowOrder,
    tab: &Tab,
    facts: &RowFacts<'_>,
    tokens: &Tokens,
) -> Option<RowEvent> {
    let Some(VisualRowRef::Node(node)) = order.get(ix) else {
        return None;
    };
    if node.is_more {
        return paint_more_row(ui, hit, node, tokens);
    }
    let entry = order.entry_at(ix);
    let path = entry.and_then(|e| tab.row_abs(e));
    let sel = row_state(path.as_ref(), tab.sel.contains(&node.key), facts.cut);
    let twisty = entry_row::twisty_rect(hit.rect, node.depth, tokens);
    let hot = hit.response.hovered()
        && ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| twisty.contains(p));
    entry_row::paint_tree_row(
        ui,
        hit,
        entry_row::TreeSpec {
            row: node,
            entry,
            sel,
            twisty_hot: hot,
            // The keyed rename editor owns this row's name cell, indent and all — the same deal
            // [`is_renaming`] strikes with a list row (Step 4).
            renaming: entry.is_some_and(|entry| is_renaming(tab, entry)),
        },
        &hit.metrics.columns,
        tokens,
    );
    // One a11y node per row, labelled with the name and nothing about the indent — the same rule
    // the listing rows keep, and the reason `query_all_by_label("a1.txt")` still finds one node.
    let name = node.name.clone();
    hit.response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(name.as_str().into());
        info
    });
    // Where the press *started*, which is what `interact_pointer_pos` reports — the same read
    // [`hold_sight`] makes. A press that began on the triangle belongs to the fold and to nothing
    // else: it must not also select, open, or start a drag out of the row.
    //
    // `node.has_children` is the *painter's* question (`paint_twisty` returns at once without it),
    // and the hit test has to ask it too or the two disagree: the `tree_twisty_width` px a file
    // row, or a listed-empty folder, reserves at its indent hold no triangle at all, and a press
    // there was swallowed as a fold that folds nothing — a dead strip the width of the triangle
    // down the left of every childless row, which selected nothing and opened nothing.
    let on_twisty = node.has_children
        && hit
            .response
            .interact_pointer_pos()
            .is_some_and(|p| twisty.contains(p));
    if on_twisty {
        return hit.response.clicked().then(|| RowEvent::NodeToggle {
            key: node.key.clone(),
        });
    }
    node_row_event(hit, ix, order, facts.watch.swallow)
}

/// Draw one `… and N more items in <name>` row (§11) and read its click.
///
/// Its click is the *row's*, not a triangle's: the whole row is the target, because there is no
/// number to press. It carries the **node's** key (`TreeRow::parent`, the node whose listing the
/// engine truncated) rather than the row's own synthetic key, because that is the folder the shell
/// has to read.
fn paint_more_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    node: &TreeRow,
    tokens: &Tokens,
) -> Option<RowEvent> {
    entry_row::paint_more_row(ui, hit, node, &hit.metrics.columns, tokens);
    let name = node.name.clone();
    hit.response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(name.as_str().into());
        info
    });
    hit.response.clicked().then(|| RowEvent::LoadMoreNode {
        key: node.parent.clone(),
    })
}

/// A tree row's own click, in the two index spaces the pane speaks: [`RowEvent::Select`] carries
/// the **visual** row (which is what [`RowOrder::key_at`] and [`Selection::apply`] range over), and
/// the commands that address the page carry the **listing** index — which only a root child has.
///
/// A deep row's double-click, right-click and drag answer the **key-carrying** twins (design §6:
/// `OpenKey`, `ContextKey`, `BeginDragKey`), so a row the tree shows is a row the shell can act on;
/// the page rows keep the index forms untouched, because every other mode — and every existing
/// test — asserts on those.
fn node_row_event(
    hit: &RowHit<'_>,
    ix: usize,
    order: &RowOrder,
    swallow: bool,
) -> Option<RowEvent> {
    let listing = order.entry_ix(ix);
    // The row's own key, cheap to take only on the frames that need it: `entry_at` answers a deep
    // row's entry, and `row_key` of it is the string `row_by_key` resolves back.
    let deep_key = |order: &RowOrder| {
        order
            .entry_at(ix)
            .map(|entry| Tab::row_key(entry).to_string())
    };
    if hit.response.double_clicked() {
        return match listing {
            Some(ix) => Some(RowEvent::Activate { ix }),
            None => deep_key(order).map(|key| RowEvent::ActivateKey { key }),
        };
    }
    if hit.response.secondary_clicked() {
        if swallow {
            return None;
        }
        let at = hit.response.interact_pointer_pos().unwrap_or(hit.rect.min);
        return match listing {
            Some(ix) => Some(RowEvent::Context { ix: Some(ix), at }),
            None => deep_key(order).map(|key| RowEvent::ContextKey { key, at }),
        };
    }
    if hit.response.clicked() {
        return Some(RowEvent::Select {
            ix,
            kind: SelKind::from_modifiers(&hit.modifiers),
        });
    }
    if hit.response.drag_started_by(egui::PointerButton::Primary) {
        return match listing {
            Some(ix) => Some(RowEvent::DndGrab { ix }),
            None => deep_key(order).map(|key| RowEvent::DndGrabKey { key }),
        };
    }
    None
}

/// `true` when the rename editor is armed on this row.
///
/// It reads [`Tab::rename_target`] and not [`Tab::rename_editor`] on purpose: [`list`] takes the editor
/// out of the tab for the duration of the draw (the scroller borrows the tab immutably, and the field is
/// the one piece of pane state a draw mutates), so while the rows are being painted the editor lives
/// only in the closure's local. `rename_target` is the arming, and [`finish_editor`] keeps the two in
/// step, so it is the answer that cannot disagree with the field once the editor is back.
fn is_renaming(tab: &Tab, entry: &zenman_core::entry::FileEntry) -> bool {
    tab.rename_target.as_deref() == Some(Tab::row_key(entry))
}

/// The row's own click, before the pane interprets it.
///
/// `visual` is the row's index in the **visual** order and `listing` its index in the page; the two
/// differ the moment headers are interleaved (`Grouped`) or the tree owns the row. The split is not
/// cosmetic — it is the two consumers the pane has always had:
///
/// * [`RowEvent::Select`] carries the **visual** index, because `apply_events` feeds it straight to
///   [`Selection::apply`] with `RowOrder::key_at` — a visual-addressed lookup. It used to be handed
///   the listing index here, which is the same number only in a plain list: in `Grouped` every row
///   below a header resolved to the row *above* its headers' worth, so a click selected the wrong
///   row (or a header, which answers no key at all and selected nothing) by the number of headers
///   above it — a pre-existing bug the Size Tree work found, whose tree rows already passed the
///   visual index through [`node_row_event`].
/// * `Activate`/`Context`/`DndGrab` keep the **listing** index, because `PaneCommand::Open{ix}` and
///   friends address `tab.entries` with it.
///
/// `swallow` is the hold's answer to the click that ends a fired gesture: the row was held long
/// enough to be measured, so it must not also be the row whose menu pops up (§11.1).
#[must_use]
pub fn row_event(
    hit: &RowHit<'_>,
    visual: usize,
    listing: usize,
    swallow: bool,
) -> Option<RowEvent> {
    if hit.response.double_clicked() {
        return Some(RowEvent::Activate { ix: listing });
    }
    if hit.response.secondary_clicked() {
        if swallow {
            return None;
        }
        return Some(RowEvent::Context {
            ix: Some(listing),
            at: hit.response.interact_pointer_pos().unwrap_or(hit.rect.min),
        });
    }
    if hit.response.clicked() {
        return Some(RowEvent::Select {
            ix: visual,
            kind: SelKind::from_modifiers(&hit.modifiers),
        });
    }
    // **Primary only.** `Response::drag_started()` is button-agnostic (`response.rs:449`), so the
    // plain call made a right-button tremor during a hold start a file drag — which is exactly what
    // the hold does for 1.5 s while the hand is still. `drag_started_by` is the same flag with the
    // button asked (`response.rs:460`).
    if hit.response.drag_started_by(egui::PointerButton::Primary) {
        return Some(RowEvent::DndGrab { ix: listing });
    }
    None
}

/// Apply what the rows said: selection here (it is the pane's own state), commands to the caller.
fn apply_events(
    model: &mut PaneModel<'_>,
    events: Vec<RowEvent>,
    order: &RowOrder,
    out: &mut Vec<PaneCommand>,
) {
    let mut sel = std::mem::take(&mut model.tab.sel);
    for event in events {
        match event {
            RowEvent::Select { ix, kind } => sel.apply(kind, ix, order.len(), |i| order.key_at(i)),
            RowEvent::CopyTarget { key } => out.push(PaneCommand::CopyLinkTarget { key }),
            RowEvent::Activate { ix } => out.push(PaneCommand::Open { ix }),
            RowEvent::ActivateKey { key } => out.push(PaneCommand::OpenKey { key }),
            RowEvent::Context { ix, at } => out.push(PaneCommand::Context { ix, at }),
            RowEvent::ContextKey { key, at } => out.push(PaneCommand::ContextKey { key, at }),
            RowEvent::LoadMore => out.push(PaneCommand::LoadMore),
            RowEvent::GroupToggle { key } => {
                // A group header is pure view state: it toggles here, no command needed.
                if !model.tab.collapsed_groups.remove(&key) {
                    model.tab.collapsed_groups.insert(key);
                }
            }
            RowEvent::NodeToggle { key } => {
                // The fold is pure view state, exactly like a group's (§10): it toggles here, and the
                // folded order shows up next frame — `toggle` stamps the cached order dirty, and the
                // rebuild is on the stamp, not on the click.
                //
                // One case is not view state: opening a node whose children nobody has read yet.
                // Those children are a `read_dir` (§3's D1), and `apply_events` has a tab and no
                // `Session` — so the *fetch* leaves as a command and the fold rides along with it,
                // which is what makes one click one fold with children in the next frame. A node
                // that is already listed — which is every node after the first fold-out, and every
                // fold-back — takes the toggle below and costs the engine nothing.
                if needs_children(model.tab, &key) {
                    // The node has never been listed, so the click *opens* it — which is not what
                    // `toggle` would have done: such a row paints `▶` (§5.4's "unknown" buys a
                    // triangle and not a listing), so a literal toggle would have *folded* a node
                    // that had nothing to hide, and the user's first click on a folder would have
                    // done nothing at all. §14's test 5
                    // is the case: one click, one listing, children on screen next frame.
                    out.push(PaneCommand::FoldNode { key, expand: true });
                } else {
                    model.tab.tree.toggle(&key);
                }
            }
            RowEvent::LoadMoreNode { key } => out.push(PaneCommand::LoadMoreNode { key }),
            RowEvent::DndGrab { ix } => {
                // Which row the grab started on (the dock's own drag protocol still reads this), and
                // step 10c's file drag, whose payload the shell derives from the selection.
                model.tab.drag_row = Some(ix);
                out.push(PaneCommand::BeginDrag { ix });
            }
            RowEvent::DndGrabKey { key } => {
                // A deep row has no listing slot to record, and `drag_row` is a *page* hint the
                // dock reads; the payload comes from the selection, which is keyed (§6).
                out.push(PaneCommand::BeginDragKey { key });
            }
        }
    }
    model.tab.sel = sel;
}

/// Does opening this node need a listing the tab does not have?
///
/// The three refusals are the three ways a click that looks like a fold is not a fetch: the root
/// (its children *are* the page, §3), a node that has been listed before (fold-out, fold-back,
/// fold-out again — the second time costs **zero** engine calls, which is §14's test 5), and an
/// archive tab, whose members have no host path for `Session::page_dir` to list (§B.4: the triangle
/// never appears there, and this is the guard behind the triangle). A row that is not a directory
/// answers `false` because a file's triangle is never painted — checked anyway, so a geometry bug
/// cannot turn a file row into a `read_dir` on its own name.
fn needs_children(tab: &Tab, key: &str) -> bool {
    if key.is_empty() || tab.flat != FlatMode::SizeTree {
        return false;
    }
    if matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. }) {
        return false;
    }
    if tab.tree.kids(key).is_some() {
        return false;
    }
    tab.tree
        .shared()
        .rows
        .iter()
        .any(|row| row.key == key && row.is_dir && !row.is_more)
}

/// The `! Loading limited…` banner (`file-list.js:179-190`, `file-list.css:115-146`).
///
/// Go's marker is `⚠️`; the port paints `!` because the installed font stack (Ubuntu-Light,
/// egui-icons, Hack — plan §9.2 step-7c row) has **no glyph for U+26A0**, and this fork of egui
/// *panics* on a missing glyph rather than drawing tofu (`epaint/src/text/fonts.rs:825-851`). The
/// warning colour and stroke carry the meaning; `theme::fonts::tests` guards the glyph set.
fn banner(ui: &mut Ui, model: &PaneModel<'_>, tokens: &Tokens, out: &mut Vec<PaneCommand>) {
    let remaining = model.tab.rows_left();
    let loaded = model.tab.entries.entries.len();
    egui::Frame::new()
        .fill(tokens.banner_bg)
        .stroke(egui::Stroke::new(1.0, tokens.warning))
        .inner_margin(egui::Margin::symmetric(
            tokens.cell_padding as i8,
            tokens.row_pad_y as i8,
        ))
        .show(ui, |ui| {
            // 15c D7: the same band discipline the navigation bar uses — the message keeps the left half, the
            // two buttons the right half, so a narrow pane loses characters of the message instead of
            // the only way out of it.
            let whole = ui.available_rect_before_wrap();
            let (message, buttons) = band_at(whole, 0.6);
            crate::widgets::in_rect(
                ui,
                message,
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "! Loading limited to {loaded} items to prevent interface lag. \
                             {remaining} more are available."
                        ))
                        .color(tokens.warning)
                        .size(tokens.font_size - 1.0),
                    );
                },
            );
            crate::widgets::in_rect(
                ui,
                buttons,
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    if ui
                        .button("Load all items (may cause lag)")
                        .on_hover_text("Load every remaining row at once (may be slow)")
                        .clicked()
                    {
                        out.push(PaneCommand::LoadAll);
                    }
                    if ui
                        .button(format!("Load next {} items", model.tab.page_size))
                        .on_hover_text("Load one more page")
                        .clicked()
                    {
                        out.push(PaneCommand::LoadMore);
                    }
                },
            );
            ui.advance_cursor_after_rect(whole);
        });
}

/// §8.6's notice line: `measuring sizes…`, in [`banner`]'s shape and none of its alarm.
///
/// The banner's frame is the idiom the pane already owns — a `tokens.banner_bg` band under the rows —
/// and the two differences are the whole of "informational": no warning stroke, and
/// [`Tokens::text_muted`] ink instead of [`Tokens::warning`]. It is painted while a size job this tab
/// asked for is live, so a slow disk is explained instead of mysterious, and it goes away on its own
/// when the walk lands (`jobs_ui` clears [`crate::state::Tab::pending_size`] on the terminal event).
fn measuring_note(ui: &mut Ui, tokens: &Tokens) {
    egui::Frame::new()
        .fill(tokens.banner_bg)
        .inner_margin(egui::Margin::symmetric(
            tokens.cell_padding as i8,
            tokens.row_pad_y as i8,
        ))
        .show(ui, |ui| {
            let whole = ui.available_rect_before_wrap();
            crate::widgets::in_rect(ui, whole, egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.label(
                    egui::RichText::new("measuring sizes\u{2026}")
                        .color(tokens.text_muted)
                        .size(tokens.font_size - 1.0),
                );
            });
            ui.advance_cursor_after_rect(whole);
        });
}

/// The "Directory is empty" row (`file-list.js:104`).
fn empty_row(ui: &mut Ui, tokens: &Tokens, loading: bool) {
    let text = if loading {
        "Loading…"
    } else {
        "Directory is empty"
    };
    ui.add_space(tokens.empty_pane_space);
    ui.vertical_centered(|ui| {
        ui.label(egui::RichText::new(text).color(tokens.text_muted));
    });
}

/// The tab's error, shown *in this tab only* (plan §5.6: this tab only). `!`, not `⚠`: see
/// [`banner`] for why the warning triangle is not drawable here.
fn error_row(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.label(
        egui::RichText::new(format!("! {text}"))
            .color(tokens.danger)
            .size(tokens.font_size - 1.0),
    );
}

/// The row geometry, straight off the token table (the plan's "show the row-height token").
#[must_use]
pub fn row_metrics(tokens: &Tokens, flat: FlatMode) -> RowMetrics {
    RowMetrics {
        height: tokens.row_height,
        overscan: tokens.overscan_rows,
        columns: columns_of(flat),
    }
}

/// The scroll area's identity for one pane.
#[must_use]
pub fn pane_id(slot: PaneSlot) -> Id {
    Id::unique(("zenman-pane", slot as u8))
}

/// One row's identity: stable for a given listing position, and per pane, so two panes on one
/// directory cannot share a hover state.
#[must_use]
pub fn row_id(slot: PaneSlot, ix: usize) -> Id {
    Id::unique(("zenman-row", slot as u8, ix))
}

/// Move the scroll state out of the tab and back in, so the scroller can take `&mut ScrollState`
/// while the paint callback reads the tab.
fn take_scroll(tab: &mut Tab) -> ScrollState {
    std::mem::take(&mut tab.scroll)
}

// --------------------------------------------------------------------- step 10c overlays
//
// Both of these run *after* [`entry_row::paint`] and after the scroller's own `ui.interact` for the
// row, which is the whole point: in this egui fork the last-allocated overlapping rect wins hover and
// click (plan §9.2 step 8), so the in-cell editor is allocated last and therefore owns the pointer,
// while the drop highlight is *painted* and owns nothing.

/// The drop highlight for one directory row, and the release it claims.
fn drop_target(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    visual: usize,
    order: &RowOrder,
    tokens: &Tokens,
    out: &mut Vec<PaneCommand>,
) {
    if !order.entry_at(visual).is_some_and(|entry| entry.is_dir) {
        // Go's `dragover` accepts a directory row and nothing else (`file-list.js:309-313`).
        return;
    }
    if !hit.response.contains_pointer() {
        return;
    }
    crate::drag_drop::paint_drop_target(ui, tokens, hit.rect);
    if ui.input(|i| i.pointer.any_released()) {
        let copy = ui.input(|i| i.modifiers.ctrl);
        // A page directory answers the index form, exactly as it always did. A Size Tree directory
        // the page does not hold has no listing index to drop *into*, so it answers the
        // key-carrying twin (design §6): the shell resolves the key and pastes into **that**
        // folder. The `is_dir` gate is the call at the top of this function, which `entry_at`
        // already answers for deep rows.
        if let Some(ix) = order.entry_ix(visual) {
            out.push(PaneCommand::DropInto { ix, copy });
        } else if let Some(entry) = order.entry_at(visual) {
            out.push(PaneCommand::DropIntoKey {
                key: Tab::row_key(entry).to_string(),
                copy,
            });
        }
    }
}

/// What the rename editor addresses its row with: a page row by **listing index** (the command the
/// pane has always sent, unchanged), a Size Tree row the page does not hold by **key** (design §6).
#[derive(Clone, Debug)]
enum RenameTarget {
    /// `PaneCommand::CommitRename` — the row is in the page.
    Listing(usize),
    /// `PaneCommand::CommitRenameKey` — the row is a tree row, named by its `Tab::row_key`.
    Key(String),
}

/// The in-cell rename editor over the row's name cell, and the two keys it owns.
///
/// `indent_in_name` puts the field **on** the name the row painted — `0.0` for a list row,
/// [`entry_row::tree_name_offset`] for a Size Tree row — and `target` says how the commit addresses
/// the row (by listing index for a page row, by key for a deep one).
#[allow(clippy::too_many_arguments)] // same shape as `paint_row_overlay`, which it serves
fn rename_field(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    indent_in_name: f32,
    target: RenameTarget,
    editor: &mut RenameEditor,
    sel: SelectionState,
    tokens: &Tokens,
    out: &mut Vec<PaneCommand>,
) {
    // Read the decisive keys *before* the field exists, and consume them: a focused `TextEdit` would
    // otherwise eat <kbd>Enter</kbd> (and may eat <kbd>Escape</kbd>), and while the editor is open it
    // is the only thing on screen that may answer them.
    let enter = consume_key(ui, egui::Key::Enter);
    let escape = consume_key(ui, egui::Key::Escape);
    // The error line is painted in the size cell, which is a `column_rects` answer.
    let cells = entry_row::column_rects(hit.rect, &hit.metrics.columns, tokens);
    // The editor *is* the name text: the glyph box is the rect [`entry_row::paint_list_row`] painted
    // the name into, and the frame is that box's line height, starting right of the icon the row keeps
    // drawing (`entry_row::rename_rects`, and the test that measures it there).
    let rects = entry_row::rename_rects(hit.rect, &hit.metrics.columns, indent_in_name, tokens);
    let field = ui
        .put(
            rects.edit,
            egui::TextEdit::singleline(&mut editor.buf)
                .desired_width(rects.edit.width().max(1.0))
                .font(tokens.font())
                // The two knobs the seamless transition rests on. `LEFT_CENTER` is what makes the
                // baseline match: egui centres the edit's galley in the rect it is given, exactly as
                // `entry_row::paint_text` centres the static galley in the same rect, so the two land
                // on one line without this file knowing the font's row height. And egui's own frame
                // would inset the text by `button_padding` *and* fill an opaque background over the
                // row's selection tint, so the field has none — the accent stroke below is paint.
                .align(egui::Align2::LEFT_CENTER)
                .frame(egui::Frame::NONE)
                // The name's own colour, from the row's own state: the theme sets
                // `Visuals::override_text_color` to the *unselected* row text, and the row being
                // renamed is the selected one.
                .text_color(sel.text(tokens)),
        )
        .on_hover_text("New name: Enter commits, Escape cancels");
    if editor.fresh {
        // Once, not every frame: re-asking for focus each frame is a repaint that never settles
        // (plan §9.2 step-10b's "a losing hover claim repaints forever", from the other side).
        field.request_focus();
        let len = editor.select.min(editor.buf.chars().count());
        select_prefix(ui.ctx(), field.id, len);
        editor.fresh = false;
    }
    // The frame around the text is paint, so it cannot compete with the field for the pointer.
    let stroke = if editor.error.is_some() {
        egui::Stroke::new(1.0, tokens.danger)
    } else {
        egui::Stroke::new(1.0, tokens.accent)
    };
    ui.painter().rect_stroke(
        rects.frame,
        egui::CornerRadius::same(tokens.corner_radius),
        stroke,
        egui::StrokeKind::Inside,
    );
    if let Some(error) = &editor.error {
        // The refusal is *painted* text in the row's right-hand cells: an allocated label there would
        // claim hover from the row and the field alike (rule 10), and a painted one says the same thing.
        ui.painter().text(
            Pos2::new(cells[2].min.x, hit.rect.center().y),
            egui::Align2::LEFT_CENTER,
            error.as_str(),
            tokens.font(),
            tokens.danger,
        );
    }
    if enter {
        match target {
            RenameTarget::Listing(ix) => out.push(PaneCommand::CommitRename {
                ix,
                name: editor.buf.clone(),
            }),
            RenameTarget::Key(key) => out.push(PaneCommand::CommitRenameKey {
                key,
                name: editor.buf.clone(),
            }),
        }
    } else if escape {
        out.push(PaneCommand::CancelRename);
    }
}

/// Everything the row overlays need, in one call from the scroller's paint closure. `visual` is the
/// row's index in the *visual* order, which is what the scroller hands out; the listing index is
/// derived from it, because a grouped flat listing interleaves headers.
#[allow(clippy::too_many_arguments)]
fn paint_row_overlay(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    visual: usize,
    order: &RowOrder,
    tab: &Tab,
    facts: &RowFacts<'_>,
    tokens: &Tokens,
    drag: &Option<crate::drag_drop::DragPayload>,
    editor: &mut Option<RenameEditor>,
    out: &mut Vec<PaneCommand>,
) {
    if drag.is_some() {
        drop_target(ui, hit, visual, order, tokens, out);
    }
    let Some(editor) = editor.as_mut() else {
        return;
    };
    let Some(entry) = order.entry_at(visual) else {
        return;
    };
    if editor.key != Tab::row_key(entry) {
        return;
    }
    // The row's own state, because the field draws the name the row used to draw: same colour, same
    // dimming, or F2 repaints the word. This is why the overlay is handed [`RowFacts`] at all — the
    // cut queue is part of the answer.
    let path = tab.row_abs(entry);
    let sel = row_state(
        path.as_ref(),
        tab.sel.contains(Tab::row_key(entry)),
        facts.cut,
    );
    // Step 4: the editor is keyed, so it works on a tree row too. The commit addresses a page row by
    // its listing index (unchanged) and a deep row by its key, and the field lands **on** the
    // name: the same `tree_name_offset` the painter indented through, so the indent cannot push
    // the glyph box under the row's own prefix (`rename_rects` takes the offset from the same
    // [`entry_row::name_cells`] walk the painter used).
    let indent = match order.get(visual) {
        Some(VisualRowRef::Node(node)) => entry_row::tree_name_offset(node.depth, tokens),
        _ => 0.0,
    };
    let target = match order.entry_ix(visual) {
        Some(ix) => RenameTarget::Listing(ix),
        None => RenameTarget::Key(editor.key.clone()),
    };
    rename_field(ui, hit, indent, target, editor, sel, tokens, out);
}

/// Keep [`Tab::rename_target`] and the editor in step, and seed a freshly armed one.
fn finish_editor(tab: &mut Tab, editor: &mut Option<RenameEditor>) {
    let Some(key) = tab.rename_target.clone() else {
        // Disarmed (committed, cancelled, or the tab moved on): the editor goes with the arming.
        *editor = None;
        return;
    };
    if editor.as_ref().is_some_and(|e| e.key == key) {
        return;
    }
    // The row's name, wherever the tab can find it: the page for a listing row, the opened node
    // for a deep one (Step 4's keyed rename — `row_by_key` is design §6's resolver and answers
    // both). A key that names nothing is a stale arming, and the arming goes.
    let Some(name) = tab.row_by_key(&key).map(|entry| entry.name.clone()) else {
        tab.rename_target = None;
        *editor = None;
        return;
    };
    let taken: Vec<String> = tab
        .all_rows()
        .filter(|entry| Tab::row_key(entry) != key.as_str())
        .map(|entry| entry.name.clone())
        .collect();
    let mut fresh = RenameEditor::new(key, &name);
    fresh.taken = taken;
    *editor = Some(fresh);
}

/// Select `[0, len)` in a field that has just been shown (the base name, extension excluded).
fn select_prefix(ctx: &egui::Context, id: egui::Id, len: usize) {
    if let Some(mut state) = TextEditState::load(ctx, id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(len),
            )));
        state.store(ctx, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path, spelled the way [`Tab::row_abs`] spells a row's.
    fn abs(text: &str) -> AbsPath {
        AbsPath::from_path(text).expect("an absolute path")
    }

    /// The queue a cut put on the clipboard.
    fn queue(paths: &[&str]) -> HashSet<AbsPath> {
        paths.iter().map(|p| abs(p)).collect()
    }

    #[test]
    fn a_selected_row_outside_the_queue_is_selected_and_not_dimmed() {
        let rows = queue(&["/tree/queued.txt"]);
        let state = row_state(Some(&abs("/tree/a.txt")), true, Some(&rows));
        assert_eq!(state, SelectionState::Selected);
        assert!(state.is_selected(), "the selection still owns the row");
    }

    #[test]
    fn a_queued_row_is_dimmed_even_when_it_is_not_selected() {
        // The queue outlives the selection: Ctrl+C, click elsewhere, and the row is still a move
        // waiting to happen — which is what `.cut-state` said and what the pane now paints.
        let rows = queue(&["/tree/queued.txt"]);
        let state = row_state(Some(&abs("/tree/queued.txt")), false, Some(&rows));
        assert_eq!(state, SelectionState::Cut);
        assert!(!state.is_selected());
    }

    #[test]
    fn a_queued_and_selected_row_is_both() {
        let rows = queue(&["/tree/queued.txt"]);
        assert_eq!(
            row_state(Some(&abs("/tree/queued.txt")), true, Some(&rows)),
            SelectionState::SelectedCut,
            "the row keeps its selection fill and still dims"
        );
    }

    #[test]
    fn no_queue_and_a_copy_queue_both_dim_nothing() {
        // A *copy* clipboard never reaches this function as a set (`ZenApp::cut_paths` answers
        // `None` for it), so the two cases are the same argument — which is the point: a copy must
        // not dim, because its source survives the paste.
        let path = abs("/tree/a.txt");
        assert_eq!(row_state(Some(&path), false, None), SelectionState::Normal);
        assert_eq!(row_state(Some(&path), true, None), SelectionState::Selected);
        assert_eq!(
            row_state(Some(&path), false, Some(&HashSet::new())),
            SelectionState::Normal,
            "an empty queue dims nothing either"
        );
    }

    #[test]
    fn a_row_the_queue_does_not_name_is_not_dimmed() {
        // The pane shows a directory; the queue may hold rows of another pane entirely.
        let rows = queue(&["/other/b.txt", "/other/c.txt"]);
        assert_eq!(
            row_state(Some(&abs("/tree/a.txt")), false, Some(&rows)),
            SelectionState::Normal
        );
    }

    #[test]
    fn an_archive_row_is_never_cut() {
        // [`Tab::row_abs`] answers `None` inside an archive, and Go's class was path-keyed
        // (`file-list.js:437-449`): a row with no path cannot be in a queue of paths.
        let rows = queue(&["/tree/a.txt"]);
        assert_eq!(
            row_state(None, true, Some(&rows)),
            SelectionState::Selected,
            "an archive row keeps the selection colour and no dimming"
        );
        assert_eq!(row_state(None, false, Some(&rows)), SelectionState::Normal);
    }

    /// §7's cost, asserted where it can fail. The old version of this test compared two
    /// compile-time constants (`size_of::<VisualRow>() < size_of::<TreeRow>()`), which no code
    /// change could redden. The claim that matters is that **the frame allocates nothing per row**:
    /// [`RowOrder::build`] for a Tree tab must leave its own `rows` Vec empty — the visual order
    /// lives on the stamp, in [`crate::state::TreeShared::order`], written by `set_rows` beside the
    /// rows it indexes — and every accessor must still answer, borrowing the pair. If `build`
    /// ever grows a `collect()` back, the first assertion reddens; if `order` and `rows` drift,
    /// the `get(ix)` walk reddens.
    ///
    /// (A counting `GlobalAlloc` would measure the same claim end-to-end, but a global allocator
    /// is one per test binary and cargo runs these tests on threads that share it — the count
    /// would be every *other* test's allocations too, which is noise, not a gate. The empty-Vec
    /// assertion is the same fact without the cross-talk.)
    #[test]
    fn a_tree_frame_borrows_the_cached_order_and_builds_no_rows_vec() {
        let entry = |name: &str, is_dir: bool, size: i64| FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size,
            mod_time: None,
            mode: String::new(),
            rel_path: String::new(),
            depth: 0,
            files_count: None,
        };
        let mut tab = Tab::new(
            crate::state::TabId(1),
            FsPath::fs("/data/tree").expect("a fixture path parses"),
            "tree",
        );
        tab.flat = crate::state::FlatMode::SizeTree;
        tab.set_page(Arc::new(DirPage {
            entries: vec![
                entry("big.bin", false, 4000),
                entry("logs", true, 0),
                entry("notes.md", false, 20),
            ],
            ..crate::state::empty_page(tab.path.clone())
        }));
        // The stamp's write: the order the frames will read.
        crate::panels::size_tree::refresh(&mut tab);
        let shared = tab.tree.shared().clone();
        assert!(
            shared.rows.len() >= 4 && !shared.order.is_empty(),
            "refresh wrote rows ({}) and the frame order ({})",
            shared.rows.len(),
            shared.order.len()
        );
        // The frame's build: one `Arc` clone, no `Vec`.
        let order = RowOrder::build(&tab);
        assert_eq!(
            order.len(),
            shared.order.len(),
            "the Tree frame's length is the cached order's length"
        );
        assert!(
            order.rows.is_empty(),
            "a Tree frame built {} visual rows of its own: the per-frame allocation §7 forbids \
             is back (the order belongs on the stamp, in TreeShared::order)",
            order.rows.len()
        );
        // And borrowing still answers: every visual row resolves through `order[ix]` into
        // `rows[..]`, keys included, so selection, entry lookup and paint see the same rows the
        // stamp built.
        for ix in 0..order.len() {
            let node = shared.order[ix] as usize;
            match order.get(ix) {
                Some(crate::panels::file_pane::VisualRowRef::Node(row)) => {
                    assert_eq!(row.key, shared.rows[node].key, "visual row {ix}");
                }
                other => panic!("visual row {ix} is not a borrowed tree row: {other:?}"),
            }
            assert_eq!(
                order.key_at(ix),
                (!shared.rows[node].key.is_empty() && !shared.rows[node].is_more)
                    .then_some(shared.rows[node].key.as_str()),
                "key_at borrows the cached row's key at visual {ix}"
            );
        }
        // A plain and a Grouped tab are untouched by the caching: `Plain` already built no Vec,
        // and `Grouped` still builds its bounded one.
        let mut plain = tab.clone();
        plain.flat = crate::state::FlatMode::Off;
        let plain = RowOrder::build(&plain);
        assert_eq!(plain.len(), 3, "one row per page entry");
        assert!(plain.rows.is_empty(), "and no Vec for that either");
    }

    #[test]
    fn only_the_armed_row_gives_up_its_name_text() {
        // The row that is being renamed stops painting its name, because the in-cell editor paints it
        // over the same rect (`entry_row::rename_rects`) — and only that row.
        let row = |name: &str| zenman_core::entry::FileEntry {
            name: name.into(),
            is_dir: false,
            is_symlink: false,
            size: 1,
            mod_time: zenman_core::entry::unix_to_datetime(0),
            mode: "-rw-r--r--".into(),
            rel_path: String::new(),
            depth: 0,
            files_count: None,
        };
        let mut tab = Tab::new(TabId(1), FsPath::ROOT, "/");
        assert!(!is_renaming(&tab, &row("a.txt")), "no arming, no editor");
        tab.rename_target = Some("a.txt".into());
        assert!(
            is_renaming(&tab, &row("a.txt")),
            "the armed row yields its name text to the field"
        );
        assert!(
            !is_renaming(&tab, &row("b.txt")),
            "every other row keeps painting its name"
        );
    }

    // --------------------------------------------------------------------- the size hold (§11.1)
    //
    // The 1.5 s is tested against the clock the decision actually runs on — egui's frame time, fed
    // in by the caller — so no test here sleeps, and none of them can drift with machine load.

    /// A list row's rect: 400 × 40 at the origin, the shape [`RowMetrics`] gives one.
    fn row_rect() -> Rect {
        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(400.0, 40.0))
    }

    /// What a directory row reports while the right button is down on it, at `at`.
    fn sight(key: &str, at: Pos2) -> HoldSight {
        HoldSight {
            key: key.to_string(),
            rect: row_rect(),
            at,
            is_dir: true,
            is_link: false,
        }
    }

    /// …and what a **file** row reports: the same press, on a row with nothing to walk (§1.7).
    fn file_sight(key: &str, at: Pos2) -> HoldSight {
        HoldSight {
            is_dir: false,
            is_link: false,
            ..sight(key, at)
        }
    }

    /// …and what a **symlink** row reports: the press that arms the timer for the reveal, whether the link points at a directory or not (the priority rule's other half).
    fn link_sight(key: &str, at: Pos2, is_dir: bool) -> HoldSight {
        HoldSight {
            is_dir,
            is_link: true,
            ..sight(key, at)
        }
    }

    /// The middle of the row, i.e. a pointer that has not moved.
    fn centre() -> Pos2 {
        row_rect().center()
    }

    /// One frame: the sight (or nothing), egui's clock, and whether the button is still held.
    fn frame<'a>(sight: Option<&'a HoldSight>, now: f64, down: bool) -> HoldFrame<'a> {
        HoldFrame {
            sight,
            tab: TabId(1),
            now,
            down,
            pressed: false,
            slack: 6.0,
        }
    }

    /// …and one that also says a secondary button went down in it, which is the shape of a release
    /// and a re-press inside a single pass.
    fn pressed_frame<'a>(sight: Option<&'a HoldSight>, now: f64, down: bool) -> HoldFrame<'a> {
        HoldFrame {
            pressed: true,
            ..frame(sight, now, down)
        }
    }

    #[test]
    fn a_press_on_a_directory_row_arms_then_fires_at_the_timer() {
        let mut hold = Hold::default();
        let press = sight("docs", centre());
        // The press frame arms the hold; nothing before the timer is owed anything.
        assert_eq!(hold.tick(&frame(Some(&press), 0.0, true)), HoldStep::Armed);
        assert_eq!(
            hold.tick(&frame(Some(&press), 1.49, true)),
            HoldStep::Armed,
            "a hair short of the timer is still a hold, not a walk"
        );
        assert_eq!(
            hold.tick(&frame(Some(&press), 1.5, true)),
            HoldStep::Fired,
            "the reference's 1 500 ms, to the millisecond"
        );
        assert!(hold.armed.is_none(), "a fired hold is over, not armed");
        assert!(
            hold.consumed,
            "and the click that ends the press is now the gesture's own"
        );
    }

    #[test]
    fn a_release_before_the_timer_cancels_and_owes_the_menu() {
        let mut hold = Hold::default();
        let press = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&press), 0.0, true)), HoldStep::Armed);
        // The button comes up at 0.5 s: the next frame reports no press at all, and the hold is
        // cancelled — with `consumed` false, so `row_event` lets the following `secondary_clicked`
        // through as the menu (§1.3: a quick right-click must still open the menu).
        assert_eq!(
            hold.tick(&frame(None, 0.5, false)),
            HoldStep::Cancelled,
            "released early: the hold is cancelled"
        );
        assert!(!hold.consumed, "and nothing may swallow the menu");
        // …and the row is owed one either way: a press short enough for egui to still call the
        // release a click gets its menu from `row_event`, and `show` only pays the debt when no
        // `Context` command arrived. The debt names the row and where the pointer was last seen.
        let owed = hold
            .owed
            .clone()
            .expect("a release-while-armed owes a menu");
        assert_eq!(
            owed.key.as_deref(),
            Some("docs"),
            "the row the press was on"
        );
        assert_eq!(owed.at, centre(), "the position the row reported");
    }

    #[test]
    fn a_release_in_egui_s_click_dead_zone_still_owes_the_menu() {
        // The defect this state exists for: 1.0 s is past `InputOptions::max_click_duration`
        // (0.8 s) and short of [`HOLD_DURATION`], so the release is neither a click to egui nor a
        // fired hold. Legacy opened the menu on that release (`app.js:145-164`); the pane has to,
        // because egui will not.
        let mut hold = Hold::default();
        let press = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&press), 0.0, true)), HoldStep::Armed);
        assert_eq!(
            hold.tick(&frame(Some(&press), 1.0, true)),
            HoldStep::Armed,
            "1.0 s is a hold: past egui's click window, short of the timer"
        );
        assert_eq!(
            hold.tick(&frame(None, 1.1, false)),
            HoldStep::Cancelled,
            "released at 1.1 s: no walk, and no click to make a menu"
        );
        assert!(
            hold.owed.is_some(),
            "so the debt is what stands between the row and no menu at all"
        );
    }

    #[test]
    fn a_leave_cancels_and_owes_nothing_even_after_the_release() {
        // "Leave the row cancels and owes nothing", proved across the two frames: the leave is one
        // cancellation, and the release that follows it must not turn into a second one that pays
        // out a menu for a row the cursor left.
        let mut hold = Hold::default();
        let on = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&on), 0.0, true)), HoldStep::Armed);
        let off = sight("docs", Pos2::new(200.0, row_rect().max.y + 40.0));
        assert_eq!(
            hold.tick(&frame(Some(&off), 1.0, true)),
            HoldStep::Cancelled,
            "the pointer left the row"
        );
        assert!(hold.owed.is_none(), "a leave owes no menu");
        // The button then comes up, somewhere past the row.
        assert_eq!(
            hold.tick(&frame(None, 1.2, false)),
            HoldStep::Nothing,
            "nothing was armed by the time the press ended"
        );
        assert!(
            hold.owed.is_none(),
            "and the release cannot revive a debt for the row that was left"
        );
    }

    #[test]
    fn a_pointer_that_left_the_row_cancels_the_hold() {
        let mut hold = Hold::default();
        let on = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&on), 0.0, true)), HoldStep::Armed);
        // egui keeps the press claimed by the widget it started on, so the rect test is the only
        // honest leave check: 40 px past the row's bottom edge is off the row.
        let off = sight("docs", Pos2::new(200.0, row_rect().max.y + 40.0));
        assert_eq!(
            hold.tick(&frame(Some(&off), 1.0, true)),
            HoldStep::Cancelled,
            "the cursor left the row: legacy measured it anyway, this shell does not"
        );
    }

    #[test]
    fn a_press_the_cursor_left_does_not_re_arm_on_the_press_it_keeps() {
        // The leave test's twin. egui will not give the press back: `is_pointer_button_down_on`
        // stays set on the widget the press started on however far the pointer wanders
        // (`response.rs:640-652`), so an abandoned row goes on reporting the press every frame.
        // Arming on that report would re-arm, cancel, re-arm — a flicker that repaints the ring for
        // a dead gesture and leaves a hold armed on the frame the button comes up, which is the row
        // owing a menu it was not owed. The arm therefore asks the same geometry the continue asks.
        let mut hold = Hold::default();
        let off = sight("docs", Pos2::new(200.0, row_rect().max.y + 40.0));
        assert_eq!(
            hold.tick(&frame(Some(&off), 0.0, true)),
            HoldStep::Nothing,
            "a press whose cursor is already off the row arms nothing"
        );
        assert!(hold.armed.is_none(), "and stays unarmed");
        // Come back to the row and the hold is a fresh one, on this frame's clock.
        let on = sight("docs", centre());
        assert_eq!(
            hold.tick(&frame(Some(&on), 1.0, true)),
            HoldStep::Armed,
            "the row under the cursor arms, and inherits nothing"
        );
        assert_eq!(
            hold.tick(&frame(Some(&on), 2.4, true)),
            HoldStep::Armed,
            "1.4 s of its own: short"
        );
        assert_eq!(
            hold.tick(&frame(Some(&on), 2.5, true)),
            HoldStep::Fired,
            "1.5 s of its own: the walk"
        );
    }

    #[test]
    fn the_slack_forgives_a_few_points_and_no_more() {
        let mut hold = Hold::default();
        let on = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&on), 0.0, true)), HoldStep::Armed);
        // Three points past the edge is a tremor, and `hold_slack` is exactly the width of the
        // forgiveness egui itself allows a click (`Tokens::hold_slack`).
        let tremor = sight("docs", Pos2::new(200.0, row_rect().max.y + 3.0));
        assert_eq!(
            hold.tick(&frame(Some(&tremor), 1.0, true)),
            HoldStep::Armed,
            "inside the slack, still holding"
        );
        // Ten points past it is a leave.
        let away = sight("docs", Pos2::new(200.0, row_rect().max.y + 10.0));
        assert_eq!(
            hold.tick(&frame(Some(&away), 1.2, true)),
            HoldStep::Cancelled,
            "outside the slack, cancelled"
        );
    }

    #[test]
    fn a_row_that_slides_away_cancels_because_the_hold_is_keyed() {
        // The test the index could not pass: a scroll hands the *painted position* to another
        // entry, and a hold armed on `docs` must not become a walk of `reports`.
        let mut hold = Hold::default();
        let docs = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&docs), 0.0, true)), HoldStep::Armed);
        // The row is gone from the listing (the key resolves to nothing painted this frame).
        assert_eq!(
            hold.tick(&frame(None, 1.0, true)),
            HoldStep::Cancelled,
            "a row that is not painted cannot hold a hold"
        );
        // What *was* under the cursor is now another directory: the old hold is gone, and the new
        // one starts on this frame's clock rather than inheriting 1.0 s of someone else's wait.
        let reports = sight("reports", centre());
        assert_eq!(
            hold.tick(&frame(Some(&reports), 1.4, true)),
            HoldStep::Armed
        );
        assert_eq!(
            hold.tick(&frame(Some(&reports), 1.5, true)),
            HoldStep::Armed,
            "0.1 s into the new row's own hold: nothing has fired"
        );
        assert_eq!(
            hold.tick(&frame(Some(&reports), 2.9, true)),
            HoldStep::Fired,
            "and it fires on its own 1.5 s"
        );
    }

    #[test]
    fn a_fired_hold_swallows_one_click_and_nothing_after_it() {
        let mut hold = Hold::default();
        let docs = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&docs), 0.0, true)), HoldStep::Armed);
        assert_eq!(
            hold.tick(&frame(Some(&docs), 1.5, true)),
            HoldStep::Fired,
            "the walk starts while the button is still down"
        );
        // The press continues (a real hand lifts a beat later). The fired hold must not arm a
        // second hold on the same gesture — the `isHoldTriggered` of `app.js:150-160`, which is
        // reset there by the very event it suppresses.
        assert_eq!(
            hold.tick(&frame(Some(&docs), 1.6, true)),
            HoldStep::Nothing,
            "a continued press after the fire is not a new hold"
        );
        assert!(hold.consumed, "the release is still owed to the gesture");
        // The release frame: the rows read `consumed` during the draw (and swallow the click), and
        // this tick — which runs after the draw — is what clears the flag again.
        assert_eq!(
            hold.tick(&frame(None, 1.7, false)),
            HoldStep::Nothing,
            "nothing was armed, so nothing was cancelled"
        );
        assert!(
            !hold.consumed,
            "and the next right-click is an ordinary right-click"
        );
        assert!(
            hold.owed.is_none(),
            "a walk was already paid for: this release owes no menu"
        );
    }

    #[test]
    fn a_press_on_a_file_row_arms_nothing_and_still_owes_its_menu() {
        // Review finding 4: the debt was keyed to the *hold*, and only a directory can hold, so a
        // file row's release inside egui's click dead zone opened nothing at all. The timer is the
        // part a file row cannot start (§1.7); the press record, and the menu it buys, are its row
        // just as much as a directory's.
        let mut hold = Hold::default();
        let file = file_sight("a.txt", centre());
        assert_eq!(
            hold.tick(&frame(Some(&file), 0.0, true)),
            HoldStep::Nothing,
            "a file row arms no timer"
        );
        assert!(
            hold.armed.is_none(),
            "…and says so in the state, not only in the step"
        );
        assert_eq!(
            hold.tick(&frame(Some(&file), 1.0, true)),
            HoldStep::Nothing,
            "1.0 s of holding a file is still not a walk"
        );
        let owed = hold.press.clone().expect("…but the press is its row's");
        assert_eq!(owed.key.as_deref(), Some("a.txt"));
        assert_eq!(
            hold.tick(&frame(None, 1.1, false)),
            HoldStep::Nothing,
            "nothing armed, so nothing to cancel"
        );
        let owed = hold
            .owed
            .clone()
            .expect("the release owes the file row its menu");
        assert_eq!(
            owed.key.as_deref(),
            Some("a.txt"),
            "paid to the row the press was on, at the position it reported"
        );
        assert_eq!(owed.at, centre());
    }

    #[test]
    fn a_symlink_row_arms_the_timer_even_when_the_link_is_not_a_directory() {
        // The link half of the gate: a plain file row arms nothing (§1.7), but a symlink's hold is the reveal gesture, so the timer starts on `is_link` alone — and a symlink-to-dir arms for the reveal too (the priority rule's other half lives in `show`'s Fired branch, which picks the verb off the same flag).
        let mut hold = Hold::default();
        let link = link_sight("link-to-file", centre(), false);
        assert_eq!(
            hold.tick(&frame(Some(&link), 0.0, true)),
            HoldStep::Armed,
            "a symlink row arms even though the link is not a directory"
        );
        assert_eq!(
            hold.tick(&frame(Some(&link), hold_seconds() - 0.1, true)),
            HoldStep::Armed,
            "…and stays armed until the timer"
        );
        assert_eq!(
            hold.tick(&frame(Some(&link), hold_seconds(), true)),
            HoldStep::Fired,
            "the link hold fires at HOLD_DURATION like a walk does"
        );
        assert!(hold.consumed, "…and eats its own release's menu");
        let mut hold = Hold::default();
        let dir_link = link_sight("link-to-dir", centre(), true);
        assert_eq!(
            hold.tick(&frame(Some(&dir_link), 0.0, true)),
            HoldStep::Armed,
            "a symlink-to-dir row arms as well"
        );
    }

    #[test]
    fn a_fresh_press_is_not_the_previous_gesture_s_release() {
        // Review finding 5: a release and a re-press can share one frame, and the frame that
        // re-pressed still read `down == true`. The swallow flag therefore survived into the *next*
        // row, whose menu `row_event` then ate (the flag is what `hold_watch` reads), and whose
        // hold could not arm either. Two rows, one frame: the new press owns the state from here.
        let mut hold = Hold::default();
        let docs = sight("docs", centre());
        assert_eq!(hold.tick(&frame(Some(&docs), 0.0, true)), HoldStep::Armed);
        assert_eq!(hold.tick(&frame(Some(&docs), 1.5, true)), HoldStep::Fired);
        assert!(
            hold.consumed,
            "the fire owns the release it is still waiting for"
        );
        // The release of `docs` and the press of `reports` in one pass: the button is down, and a
        // new press arrived, which is only meaningful about the *new* one.
        let reports = sight("reports", centre());
        assert_eq!(
            hold.tick(&pressed_frame(Some(&reports), 1.6, true)),
            HoldStep::Armed,
            "the new row arms on its own press, not on the old gesture's tail"
        );
        assert!(
            !hold.consumed,
            "and nothing is left to swallow the click this row will get"
        );
        assert_eq!(
            hold.armed.as_ref().map(|armed| armed.started),
            Some(1.6),
            "on this frame's clock, so its 1.5 s is its own"
        );
    }

    #[test]
    fn the_ring_arc_and_the_fire_share_one_clock() {
        let mut hold = Hold::default();
        let docs = sight("docs", centre());
        assert_eq!(hold.progress(0.0), None, "an idle pane paints no ring");
        assert_eq!(hold.tick(&frame(Some(&docs), 0.0, true)), HoldStep::Armed);
        assert_eq!(
            hold.progress(0.0),
            Some(0.0),
            "the press frame is the arc's zero"
        );
        assert_eq!(hold.progress(0.75), Some(0.5), "half held, half round");
        assert_eq!(
            hold.remaining(0.75),
            Some(Duration::from_millis(750)),
            "and the frame loop is asked to wait exactly the rest"
        );
        assert_eq!(
            hold.tick(&frame(Some(&docs), 1.5, true)),
            HoldStep::Fired,
            "the fire is the same clock the arc ran on"
        );
        assert_eq!(hold.progress(1.6), None, "a fired hold stops painting");
    }
}

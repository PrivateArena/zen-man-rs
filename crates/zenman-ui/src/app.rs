//! `ZenApp` — the shell (plan §5.7 `app.rs` row).
//!
//! The plan's struct names fields owned by later steps (`dialogs`, `menus`, `keymap`, `origins`);
//! they arrive with their steps (10) and this struct is the one place they get added. What step 7
//! really means — "the app opens with an empty dock + 2 panes; header, drawers and tab strip are
//! visible; jobs tick; the layout persists" — is all here.
//!
//! `Session` is held **by value**, not `Arc<Session>` as the plan writes: `Session` is already an
//! `Arc<Inner>` handle (it is `Clone`), and `Session::poll` takes `&mut self` — an `Arc` would force
//! `Arc::get_mut` gymnastics for no shared-ownership benefit (the UI is the only holder). Recorded
//! as a plan correction.

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use egui::{CentralPanel, Panel, Ui};

use std::sync::Arc;

use zenman_core::error::CoreError;
use zenman_core::events::ChangeCause;
use zenman_core::jobs::{JobId, JobKind};
use zenman_core::mode::ModeBits;
use zenman_core::ops::ConflictPolicy;
use zenman_core::ops::chmod::ChmodReq;
use zenman_core::ops::clipboard::{ClipOp, ClipScope, ClipboardStore};
use zenman_core::ops::create_file::CreateFileReq;
use zenman_core::ops::delete::{DeleteMode, DeleteReq, SizeHint};
use zenman_core::ops::first_suffixed_free;
use zenman_core::ops::mkdir::MkdirReq;
use zenman_core::ops::paste::{Collision, PasteMode, PasteReq};
use zenman_core::ops::rename::RenameReq;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::services::actions::ActionContext;
use zenman_core::services::dirs::ListDir;
use zenman_core::services::places::Places;
use zenman_core::session::Origin;
use zenman_core::session::{Receipt, Session, StartupNote};
use zenman_core::store::config::{LayoutMode, PaneSlot, QuickLaunch, ThemeMode};

use crate::dialogs::{
    self, Answer, Choice, Confirm, ConfirmButton, Dialog, DialogKind, Prompt, QuickLaunchEditor,
    Validation,
};
use crate::dock::{self, Dock};
use crate::jobs_ui::JobsUi;
use crate::keymap::{Command, KeyMap};
use crate::menus::{self, MenuAction, MenuContext, MenuSpec, MenuTarget};
use crate::panels::{
    self,
    file_pane::{PaneCommand, RowOrder},
    header::HeaderCommand,
    switcher::{Step, SwitchKind, SwitchPointer, SwitchRow, SwitchTarget, Switcher},
};
use crate::persist::Persisted;
use crate::sidebars::Sidebar;
use crate::state::{
    AppModel, DrawerSection, DropTarget, FlatMode, GroupId, GroupTarget, GroupVerb, RowKey,
    SidebarMode, Tab, TabId, TabSelKind, TreeKids, base_name_len, panes_for, quad_slots,
};
use crate::theme::{self, Tokens};
use crate::widgets::toast;

/// The context menu a pane asked for, and the state that keeps it open across frames.
///
/// The plan's `menus::Registry` seam, as one option: at most one menu is open at a time (Go had one
/// `#context-menu` div, `index.html:623`), and it records *where* it was opened, not what it shows —
/// the rows are rebuilt from live state every frame, which is what lets a greyed `Paste` light up the
/// moment a `Copy` is clicked elsewhere in the same menu.
#[derive(Clone, Debug)]
pub struct OpenMenu {
    /// The pane it belongs to; the menu closes when that pane is gone (plan §4.3's ownership rule).
    pub slot: PaneSlot,
    /// Row or background, and for a row whether it was a directory (Go's `isDir`).
    pub target: MenuTarget,
    /// Set only when [`Self::target`] is [`MenuTarget::Folder`]: the folder the menu acts on, which is
    /// Go's `data-target-path` (`context-menu.js:148`) — the breadcrumb chip's path, *never* the pane's
    /// selection. One field per live variant, so a folder menu cannot be drawn with row semantics.
    pub folder: Option<FsPath>,
    /// Where its top-left was asked to sit, in screen points.
    pub at: egui::Pos2,
    /// The menu layer's id. It is **stable** across openings — this fork's [`egui::Id::unique`] hashes
    /// its source with fixed seeds, so it answers the same id every time. That is why
    /// [`crate::menus::show`] pins the area with `fixed_pos`: an `Area` remembers the position of a
    /// known id, and one right-click elsewhere used to redraw at the first one's spot.
    pub id: egui::Id,
}

/// What a context menu was opened over — the half of a [`MenuRequest`] that says *which* thing the
/// rows act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuSubject {
    /// The pane's listing: one row (`Some(ix)`, Go's `isItem`) or its empty space (`None`).
    Listing(Option<usize>),
    /// A listing row named by its `Tab::row_key` — the form a Size Tree row the page does not hold
    /// has to use (design §6). Resolved through `Tab::row_by_key` when the menu is adopted, which
    /// is also when the listing form resolves its index, so the two cannot disagree about timing.
    Row(String),
    /// A folder that is not a row — a breadcrumb chip (Go's `showFolderContextMenu` + `data-path`).
    Folder(FsPath),
    /// One tab of the pane: Go's `showTabContextMenu` (`tabs.js:351`), named by its [`TabId`] — the
    /// strip index the click landed on is already stale by the time the menu is adopted one frame
    /// later, which is the reason [`MenuRequest`] waits a frame at all.
    Tab { id: TabId },
    /// One tab group: the menu of its chip, which acts on the whole run. `Copy`-friendly because a
    /// [`GroupId`](crate::state::GroupId) is one.
    Group { id: GroupId },
}

/// A tab drag in flight: the pane that owns it, and the tab it carries. The *target* is not stored —
/// it is recomputed from the strip's layout every frame, because that is the only geometry both the
/// pointer and the tabs agree on (design §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabDrag {
    /// The pane whose strip started the drag. A drop into another pane is out of scope.
    pub slot: PaneSlot,
    /// The tab under the pointer when the drag began.
    pub id: TabId,
}

/// A drawer-row drag in flight: the row a grip is carrying (`docs/quick-launch-plan.md` §12).
///
/// [`TabDrag`]'s shape for the same reason: the panel does not own the drag, the shell does — both
/// drawers can be on screen at once (docked and floating), only one of them holds the row a given
/// grip grabbed, and the row has to outlive the frame that drew it. As in the strip, the **target is
/// not stored**: `panels::side_panel::show_drag` recomputes it from the rects the drawer laid out
/// this very frame, so a fold, a scroll or a reorder cannot leave the drop pointing at a gap that no
/// longer exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowDrag {
    /// The row under the grip when the drag began.
    pub key: RowKey,
}

/// The size-hold ring the pane asked the shell to draw (design §11.1).
///
/// The two halves come from different places on purpose: **where** the ring goes is a row fact only
/// the painted row knows (the cursor, as the arm request carried it), and **how far round** it has
/// gone is the pane's own timer — the same reading [`Hold::tick`](crate::panels::file_pane::Hold::tick)
/// decides the fire from, so the arc can never promise a moment the decision does not honour.
#[derive(Clone, Debug, PartialEq)]
pub struct SizeRing {
    /// The listing row the hold is armed on (its [`crate::state::Tab::row_key`]).
    pub key: String,
    /// The cursor, as the arm request carried it.
    pub at: egui::Pos2,
}

/// The flyout that lists a collapsed group's tabs (Firefox's answer to "folded, but still usable").
///
/// `chip` and `popup` are both remembered because the popup *covers* the chip: the moment the pointer
/// moves into the list, `Response::hovered` on the chip is false, and a keep-alive built on it closes the
/// flyout before it can be read. So the test is the raw pointer position against the union of the two
/// rects, and `popup` is last frame's rect (this frame's does not exist until it has been painted).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabGroupHover {
    /// The pane the chip belongs to.
    pub slot: PaneSlot,
    /// The group whose members are listed.
    pub id: GroupId,
    /// The chip's rect, as the strip reported it.
    pub chip: egui::Rect,
    /// When the pointer landed on the chip (`ctx.input(|i| i.time)`, seconds).
    pub since: f64,
    /// Last frame's popup rect, if it was drawn at all.
    pub popup: Option<egui::Rect>,
    /// When the pointer left both rects, `None` while it is inside either.
    pub left: Option<f64>,
}

/// A context menu a panel asked for, waiting one frame to be drawn (see
/// [`ZenApp::open_requested_menu`] for why the frame matters).
#[derive(Clone, Debug, PartialEq)]
pub struct MenuRequest {
    /// The pane the request came from.
    pub slot: PaneSlot,
    /// Rows, background, or one explicit folder path.
    pub subject: MenuSubject,
    /// Where to open it.
    pub at: egui::Pos2,
}

/// The whole shell.
pub struct ZenApp {
    /// The engine handle (plan §4.1's `Session`).
    pub session: Session,
    /// UI-owned state (plan §4.3).
    pub model: AppModel,
    /// The pane grid.
    pub dock: Dock,
    /// Toast queue (plan: `notices::State`).
    pub notices: toast::State,
    /// Job correlation state.
    pub jobs: JobsUi,
    /// Settings/dock store (`craft-settings`; no `std::fs` anywhere).
    pub persist: Persisted,
    /// The theme choice (mirrored to `ShellSettings` on save).
    pub theme: ThemeMode,
    /// The design tokens for the current theme.
    pub tokens: Tokens,
    /// The UI zoom (`zoom.rs`): the parent menu's `− | 100% | +` row, egui's scale factor, and
    /// `config.json`'s `zoomPercent`.
    pub zoom: crate::zoom::Zoom,
    /// The boot report lines (GPU profile, startup notes): the first one is the status bar's note.
    pub boot_lines: Vec<String>,
    /// The context menu a panel asked for last frame, waiting to be adopted by
    /// [`Self::open_requested_menu`].
    pub context_request: Option<MenuRequest>,
    /// The menu that is open *now* — the drawn half of `context_request` (step 10b).
    pub menu: Option<OpenMenu>,
    /// The keymap — **the** single source of truth for dispatch and for the menu hints 10b draws
    /// (plan D7).
    pub keys: KeyMap,
    /// The pane whose <kbd>Ctrl+Shift+N</kbd> — or whose `New file` menu row — armed the name
    /// prompt. It stays set while the prompt is up, which is what lets a second
    /// <kbd>Ctrl+Shift+N</kbd> be an honest no-op instead of a second dialog; one field serves both
    /// prompts because only one of them can ever be up.
    pub name_prompt_slot: Option<PaneSlot>,
    /// The modal stack (step 10c): one prompt or one confirm, and its answer is a command.
    pub dialogs: dialogs::Dialogs,
    /// The extractions this shell started (step 13b): one modeless progress panel each, polled from
    /// the shell's tick, kept after they finish so the summary can be read (and closed).
    pub extracts: Vec<crate::dialogs::extract::ExtractProgress>,
    /// The pastes this shell started (Transfer Center plan §3.3 M0): one modeless progress panel
    /// each, opened from the event fan-out, polled from the shell's tick, kept after they finish
    /// so the summary can be read (and closed).
    pub transfers: Vec<crate::panels::transfer::TransferPanel>,
    /// Has this session opened an archive store at all? The teardown pair (13a's handover) is worth
    /// running once a frame only while the answer is yes — an archive-free shell frame does not
    /// touch either cache.
    pub archives_touched: bool,
    /// The file drag in flight (step 10c, `drag_drop`): `None` when the pointer is not dragging rows.
    pub drag: Option<crate::drag_drop::DragPayload>,
    /// The tab a strip drag is carrying, and which pane's strip is carrying it: the tab list is *not*
    /// reordered while the pointer is down (design §8), so this is the whole drag state — the target is
    /// recomputed from the layout every frame.
    pub tab_drag: Option<TabDrag>,
    /// The row a drawer grip is carrying: `None` when no row is in flight. `RowDrag`'s doc says why
    /// the shell owns it, and why the drop *target* is deliberately not part of it.
    pub row_drag: Option<RowDrag>,
    /// The size-hold ring: the row the pane says the right button is held on, and the cursor the
    /// arm request carried (`docs/size-cache-design.md` §11.1). Filled by `SizeHold` during the dock
    /// draw and **dropped at the top of every `ui` pass**, so a hold that stops reporting stops
    /// painting in the same frame — the one-frame mailbox `tab_group_reports` uses, in the other
    /// direction.
    pub size_ring: Option<SizeRing>,
    /// The clipboard text a `CopyLinkTarget` command left for the frame to write: `run_command` has no [`egui::Context`], so the copy is a mailbox like [`Self::size_ring`] and [`Self::context_request`], flushed right after the dock draw (`ZenApp::ui`) — the same frame the command ran in, which is what keeps `Harness::output`'s `CopyText` on the click's own frame.
    pub pending_copy: Option<String>,
    /// The collapsed chip whose tab list is flown out (`docs/tab-groups-design.md` §7). One at a time,
    /// like `menu`, and for the same reason: it is a layer of its own with a keep-alive of its own.
    pub tab_group_hover: Option<TabGroupHover>,
    /// The switcher panel that is open (`docs/tab-switcher-design.md` §5). One at a time, like `menu`,
    /// and for the same reason: it is a layer of its own — and while it is up, it owns the keyboard.
    pub switcher: Option<Switcher>,
    /// The chips the strips reported hovered this frame, consumed by [`Self::logic`].
    pub tab_group_reports: Vec<(PaneSlot, GroupId, egui::Rect)>,
    /// The workspace control of a pane's tab row: the popup, its verbs, the `✓ Saved` chip and the
    /// autosave clock (plan §5.8 `panels/header.rs`, step 14b).
    pub workspaces: crate::panels::header::WorkspaceBar,
    /// The action-log panel's state (plan §5.8 `panels/action_log.rs`, step 14b).
    pub log: crate::panels::action_log::LogPanel,
    /// The auto-hidden sidebars: which one is out this frame, how far the slide has got, and where the
    /// hot markers are (`sidebars.rs`).
    pub sidebars: crate::sidebars::Sidebars,
    /// The shell's copy of `config.json`'s `autoHide` block, taken at boot: the hot edge, the grace
    /// margin and the slide time. Read once, like the zoom — a hand-edit lands on the next run.
    pub sidebar_cfg: zenman_core::store::config::AutoHideConfig,
    /// When the next debounced persist is due (plan §5.7 `persist_at`).
    pub persist_at: Option<Instant>,
    /// The last frame's start, for the step-8 `perf_frame` budget check.
    pub last_frame: Instant,
    /// Whether the action list's user-icon names still need handing to [`crate::icons::prime`].
    ///
    /// The list can only change through [`Self::save_action`] / [`Self::delete_action`] (and a config
    /// read at boot, which is why this starts `true`), so one pass per change replaces a per-frame
    /// `Session::config()` clone: the engine hands back the whole config, not just its actions.
    /// A missed invalidation costs a fallback glyph until the next change, never a crash.
    icons_stale: bool,
    /// What the session's queue means for this frame: the rows a **cut** moves (the panes dim them)
    /// and what the status bar says about it. Refreshed at the top of [`Self::ui`]
    /// ([`Self::refresh_clip`]), so the four panes share one build and a cleared clipboard dims
    /// nothing the very next frame.
    clip: ClipView,
    /// The left drawer's last full `Places` answer, with the instant it was taken.
    ///
    /// `Session::places()` stats user places, every bookmark, and every visible mount's free space.
    /// That is too much work to repeat on every painted frame, and a spun-down external mount makes it
    /// a per-frame freeze. TTL is short enough for hot-plug recovery, and mutations invalidate it.
    places_cache: Option<(Instant, Places)>,
    /// The root filesystem's last disk-space answer, with its age. Used by the dock's free-space line.
    disk_space_cache: Option<(Instant, Option<(u64, u64)>)>,
    /// A row a reveal has promised to put on screen, waiting for the listing that holds it
    /// ([`Self::reveal_in_parent`]).
    reveal: Option<Reveal>,
    /// The file/folder picker that is open, if any — a card of the shell's own, deliberately **not**
    /// a [`Dialog`], so it can float over one (`.scratch/PLAN_file-picker.md` step 3a; the why is
    /// `dialogs::file_picker`'s module doc).
    pub file_picker: Option<crate::dialogs::file_picker::FilePicker>,
    /// A picker's answer, waiting for the owner it was addressed to
    /// ([`Self::take_pending_pick`]).
    pub pending_pick: Option<crate::dialogs::file_picker::Picked>,
    /// Why the open picker was opened — which surface its answer belongs to. Written at open
    /// ([`Self::open_file_picker`]) and cleared when the answer is delivered or the picker goes away
    /// without one; `None` while no pick is in flight. Private because only this module routes
    /// answers; a surface asks for one by passing a [`PickOwner`].
    pick_owner: Option<PickOwner>,
}

/// Why a file/folder picker was opened: who the answer belongs to.
///
/// The picker's answer is **addressed**, not left on a counter for whoever notices it. A surface
/// that can take its own answer (nothing in the shell today) opens the picker with no owner and
/// reads [`ZenApp::take_pending_pick`]; a surface that cannot — a dialog card, which has no pass of
/// its own — names itself here and has the shell run its verb (`ZenApp::deliver_picks`). `pub`
/// only because [`ZenApp::open_file_picker`] is a public
/// entry point and the picker's integration suite drives it directly; nothing outside the shell
/// has a reason to name a variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickOwner {
    /// The action editor's Icon popup `Browse…` row. The answer is copied into the engine's icon
    /// store and the stored name lands in the open editor's `draft.icon` — a preview, not a save.
    ActionIcon,
    /// The Quick Launch card's Path `Browse…`. The answer is **not** copied anywhere: the picked
    /// path is the value the config keeps, so it lands in the open card's `draft.path` as a string
    /// (`docs/quick-launch-plan.md` §6).
    QuickLaunchPath,
    /// The Quick Launch card's Icon `Browse…`. Same verb as [`Self::ActionIcon`] — copy, keep the
    /// stored name — and the name lands in the open card's `draft.icon` instead.
    QuickLaunchIcon,
}

impl PickOwner {
    /// The owner's word for itself, which is the prefix of every toast its verb posts: an answer
    /// refused while picking an icon for a Quick Launch row must not read like an action's refusal.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ActionIcon => "action",
            Self::QuickLaunchPath | Self::QuickLaunchIcon => "quick launch",
        }
    }
}

/// A reveal in flight: the navigation has been asked for, the selection cannot happen yet.
///
/// Go could do both in one function because its listing was already in memory (`navigateTo`, then
/// `selectedPaths.add` and `scrollIntoView` on a 150 ms timer, `quick-find.js:405-421`). Here the
/// parent directory may never have been listed, so the promise is kept in the shell and discharged
/// by [`ZenApp::apply_reveal`] on the frame the row exists — which is also the frame the scroller
/// is told to move.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Reveal {
    /// The pane being navigated.
    slot: PaneSlot,
    /// The item to select and scroll onto, once its directory is on screen.
    path: AbsPath,
    /// The page has already been widened once to reach it (Go never paged; the port does).
    widened: bool,
}

/// What one frame knows about the session's copy/cut queue, derived once for the four panes and the
/// status bar ([`ZenApp::refresh_clip`]).
///
/// The two halves answer the same question from two ends — *which rows did the user put in a queue*
/// and *what should the bar say about it* — so they are built together and cached together. The
/// queue itself is kept only to notice a change: comparing whole `Clipboard`s is exact where a
/// `(op, len)` fingerprint would not be, since a same-sized re-selection must still repaint.
#[derive(Clone, Default)]
struct ClipView {
    /// The queue the two projections came from.
    source: Option<zenman_core::ops::clipboard::Clipboard>,
    /// The paths a **cut** queues, which the panes dim; `None` for a copy or nothing queued.
    cut: Option<Arc<HashSet<AbsPath>>>,
    /// The status bar's `N items in action` indicator; `None` when nothing is queued.
    brief: Option<panels::status_bar::ClipStatus>,
}

/// What [`ZenApp::fetch_node`] did with the listing it was asked for — the three answers a
/// **re**-read caller has to tell apart, which a "was a listing written?" bool collapses wrongly.
enum FetchOutcome {
    /// The listing was read **cleanly** and written into `kids`: it is the engine's report of what
    /// the directory contains, so a re-read may forget the children it no longer names.
    Listed,
    /// The read failed; §B.4 wrote an EMPTY listing so the node stops asking, but that emptiness
    /// is the shell's rendering of "could not read" and not a claim about the directory — a
    /// re-read must keep the grandchildren listings it already has (size-cache §8.2's
    /// "prune only on a clean row", at the listing layer).
    ReadFailed,
    /// Nothing was written at all (no request could be built, or the impossible `Running`).
    NotWritten,
}

impl ZenApp {
    /// Build the shell over a live session, restoring the persisted dock (plan F17: validated
    /// before first paint, with a report — never silently).
    #[must_use]
    pub fn new(session: Session, boot_lines: Vec<String>) -> Self {
        let theme = session.config().theme;
        let zoom = crate::zoom::Zoom::from_config(session.config().zoom_percent);
        let autohide = session.config().autohide;
        let persist = Persisted::memory();
        let layout = persist.settings.get().layout;
        Self {
            dock: dock::default_workspace(layout),
            model: AppModel::new(layout),
            session,
            notices: toast::State::default(),
            jobs: JobsUi::default(),
            persist,
            theme,
            tokens: Tokens::default(),
            zoom,
            boot_lines,
            context_request: None,
            menu: None,
            keys: KeyMap::default(),
            name_prompt_slot: None,
            dialogs: dialogs::Dialogs::default(),
            extracts: Vec::new(),
            transfers: Vec::new(),
            archives_touched: false,
            drag: None,
            tab_drag: None,
            size_ring: None,
            row_drag: None,
            tab_group_hover: None,
            switcher: None,
            tab_group_reports: Vec::new(),
            workspaces: crate::panels::header::WorkspaceBar::default(),
            log: crate::panels::action_log::LogPanel::default(),
            sidebars: crate::sidebars::Sidebars::default(),
            sidebar_cfg: autohide,
            persist_at: None,
            last_frame: Instant::now(),
            icons_stale: true,
            clip: ClipView::default(),
            places_cache: None,
            disk_space_cache: None,
            reveal: None,
            file_picker: None,
            pending_pick: None,
            pick_owner: None,
            pending_copy: None,
        }
    }

    /// Build with an already-open persisted store (the binary's path; tests use [`Self::new`]).
    #[must_use]
    pub fn with_persist(session: Session, boot_lines: Vec<String>, persist: Persisted) -> Self {
        let theme = session.config().theme;
        let zoom = crate::zoom::Zoom::from_config(session.config().zoom_percent);
        let autohide = session.config().autohide;
        let layout = persist.settings.get().layout;
        let mut app = Self {
            dock: dock::default_workspace(layout),
            model: AppModel::new(layout),
            session,
            notices: toast::State::default(),
            jobs: JobsUi::default(),
            persist,
            theme,
            tokens: Tokens::default(),
            zoom,
            boot_lines,
            context_request: None,
            menu: None,
            keys: KeyMap::default(),
            name_prompt_slot: None,
            dialogs: dialogs::Dialogs::default(),
            extracts: Vec::new(),
            transfers: Vec::new(),
            archives_touched: false,
            drag: None,
            tab_drag: None,
            size_ring: None,
            row_drag: None,
            tab_group_hover: None,
            switcher: None,
            tab_group_reports: Vec::new(),
            workspaces: crate::panels::header::WorkspaceBar::default(),
            log: crate::panels::action_log::LogPanel::default(),
            sidebars: crate::sidebars::Sidebars::default(),
            sidebar_cfg: autohide,
            persist_at: None,
            last_frame: Instant::now(),
            icons_stale: true,
            clip: ClipView::default(),
            places_cache: None,
            disk_space_cache: None,
            reveal: None,
            file_picker: None,
            pending_pick: None,
            pick_owner: None,
            pending_copy: None,
        };
        // `restore` needs the store and the app apart (the store lives *in* the app), so lift it
        // out, restore, and put it back.
        let store = std::mem::replace(&mut app.persist, Persisted::memory());
        let report = store.restore(&mut app, &is_registered);
        app.persist = store;
        match report {
            dock::ApplyReport::Applied => {}
            dock::ApplyReport::NewerVersion { found } => app.notices.post(
                toast::Level::Warning,
                format!("saved layout is from a newer zenman (dock v{found}); using the default"),
            ),
            dock::ApplyReport::Invalid => app.notices.post(
                toast::Level::Warning,
                "saved layout was unreadable; using the default",
            ),
        }
        app
    }

    /// Queue the engine's startup notes as toasts (plan F1: "degrade and say so" — the notes come
    /// from `Session::open` and must reach the user, not the log).
    pub fn post_startup_notes(&mut self, notes: &[StartupNote]) {
        for note in notes {
            self.notices.post(toast::Level::Warning, note.message());
        }
    }

    /// The left drawer's places list, rebuilt at most once every five seconds.
    ///
    /// Use this in paint paths. Direct `Session::places()` calls remain for picker snapshots and tests
    /// that need a live answer.
    pub fn places_cached(&mut self) -> Places {
        let now = Instant::now();
        if let Some((at, cached)) = &self.places_cache
            && at.elapsed().as_secs() < 5
        {
            return cached.clone();
        }
        let fresh = self.session.places();
        self.places_cache = Some((now, fresh.clone()));
        fresh
    }

    /// Forget cached filesystem facts after a mutation that changes the drawer or root disk line.
    pub fn invalidate_filesystem_caches(&mut self) {
        self.places_cache = None;
        self.disk_space_cache = None;
    }

    /// Root free/total bytes for the dock's disk line, cached briefly for the same reason as
    /// [`Self::places_cached`].
    pub fn root_disk_space_cached(&mut self) -> Option<(u64, u64)> {
        let now = Instant::now();
        if let Some((at, cached)) = &self.disk_space_cache
            && at.elapsed().as_secs() < 10
        {
            return *cached;
        }
        let answer = zenman_core::path::AbsPath::from_path("/")
            .ok()
            .and_then(|root| self.session.env().disk_space(&root).ok())
            .map(|space| (space.free, space.total));
        self.disk_space_cache = Some((now, answer));
        answer
    }

    /// Open a tab on `path` in `slot` and list it — the entry point step 8 exists for, and the
    /// reason the panes are no longer empty (plan §7 row 8).
    pub fn open_tab(&mut self, slot: PaneSlot, path: FsPath) -> TabId {
        let title = tab_title(&path);
        let id = self.model.next_tab_id();
        {
            let pane = self.model.pane_mut(slot);
            pane.tabs.push(crate::state::Tab::new(id, path, title));
            // The new tab is shown, and the tab it replaces loses the selection it owned by being
            // shown: the strip edges a selected tab that is not the shown one, so the residue of the
            // last activation would read as "this tab is still focused".
            pane.show_clearing_residue(id);
            id
        };
        self.list(slot, false, false);
        id
    }

    /// List the shown tab, replacing or appending its page.
    ///
    /// The read goes through `Session::page_dir`, which answers `Done` when the directory cache has
    /// it and `Running` when it must be read (plan §4.1); either way the frame that asked is the
    /// frame that paints, because nothing here waits.
    pub fn list(&mut self, slot: PaneSlot, append: bool, all: bool) {
        let Some(ix) = self
            .model
            .panes
            .get(&slot)
            .map(|pane| pane.active.min(pane.tabs.len().saturating_sub(1)))
        else {
            return;
        };
        self.list_at(slot, ix, append, all);
    }

    /// [`Self::list`] addressed to **one tab** rather than to the pane's shown one. Step 9d needs it:
    /// a `DirChanged` invalidates every tab that lists the changed directory, including the ones the
    /// user is not looking at (plan §4.3's correlation rule — a tab, not a pane, owns a listing).
    pub fn list_at(&mut self, slot: PaneSlot, ix: usize, append: bool, all: bool) {
        self.list_at_inner(slot, ix, append, all, false);
    }

    /// [`Self::list_at`] for boot/session restore: cold host pages become jobs instead of blocking the
    /// first frame. Cached pages still land synchronously, so a warm restore keeps its old feel.
    pub fn list_at_deferred(&mut self, slot: PaneSlot, ix: usize) {
        self.list_at_inner(slot, ix, false, false, true);
    }

    fn list_at_inner(&mut self, slot: PaneSlot, ix: usize, append: bool, all: bool, defer: bool) {
        let Some(tab) = self.model.tab_at_mut((slot, ix)) else {
            return;
        };
        let origin = self.session.next_origin();
        let limit = if all {
            tab.total.max(tab.page_size)
        } else {
            tab.page_size
        };
        let cursor = if append {
            Some(tab.entries.cursor)
        } else {
            None
        };
        let req = ListDir {
            path: tab.path.clone(),
            cursor,
            limit,
            sort: tab.sort,
            // Step 9d: the tab's own flat mode, mapped to the engine's (`Grouped` walks `Mixed`).
            flat: tab.flat.to_core(),
        };
        tab.loading_more = append;
        // Step 13b: an archive listing does not go through the directory cache. The manifest is the
        // listing (`Session::archive_list`, cached per host mtime inside core), it is whole — no
        // cursor, no `has_more`, no page job — and its failures are typed, so they become an inline
        // pane state *and* a toast rather than an empty pane (§7 row 13).
        if matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. }) {
            self.archives_touched = true;
            let path = tab.path.clone();
            match self.session.archive_list(&path) {
                Ok(entries) => {
                    let total = entries.len();
                    let page = std::sync::Arc::new(zenman_core::entry::DirPage {
                        path,
                        entries,
                        cursor: zenman_core::cursor::Cursor(0),
                        has_more: false,
                        total_count: total,
                        loaded_so_far: total,
                    });
                    if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                        if append {
                            tab.append_page(page);
                        } else {
                            tab.set_page_keeping_selection(page);
                        }
                        tab.error = None;
                        tab.loading_more = false;
                    }
                }
                Err(e) => {
                    let text = e.user_message();
                    if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                        let empty = std::sync::Arc::new(crate::state::empty_page(tab.path.clone()));
                        tab.entries = empty;
                        tab.error = Some(std::sync::Arc::new(e));
                        tab.loading_more = false;
                    }
                    self.notices.post(toast::Level::Error, text);
                }
            }
            return;
        }
        let receipt = if defer {
            self.session.page_dir_deferred(&req, origin)
        } else {
            self.session.page_dir(&req, origin)
        };
        match receipt {
            Ok(Receipt::Done(page)) => {
                {
                    let Some(tab) = self.model.tab_at_mut((slot, ix)) else {
                        return;
                    };
                    if append {
                        tab.append_page(page);
                    } else {
                        tab.set_page_keeping_selection(page);
                    }
                    tab.loading_more = false;
                }
                // §10.2: the page's directory rows get their sizes from ONE cache read, here, on
                // the landing — not from a closure each row calls each frame. The async branch
                // below cannot do it (the page has not arrived), so it marks the tab and
                // `refresh_stale_sizes` runs the same call from the next logic pass.
                self.resolve_tab_sizes(slot, ix);
            }
            Ok(Receipt::Running { job, origin }) => {
                if let Some(info) = self.session.job_info(job) {
                    let tab_id = self.model.tab_at((slot, ix)).map(|tab| tab.id);
                    self.jobs.track(info, Some(slot), tab_id);
                }
                if let Some(pane) = self.model.panes.get_mut(&slot)
                    && let Some(tab) = pane.tabs.get_mut(ix)
                {
                    pane.loading.insert(origin);
                    tab.pending.insert(origin);
                }
            }
            Err(e) => {
                if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                    tab.error = Some(Arc::new(e));
                    tab.loading_more = false;
                }
            }
        }
    }

    /// Read the size cache once for the directory rows of one tab's page (§10.2), and put the
    /// answers in [`crate::state::Tab::sizes`] — which afterwards says what the engine believes,
    /// nothing more and nothing less.
    ///
    /// The batch is the point: the rows are asked about together, a row the engine does not know is
    /// **absent** (never zero — `entry_row::size_cell` renders the absence as `--`), and a page with
    /// no directory row asks nothing at all.
    ///
    /// Two batches, because two moments ask two different questions. A page that has just landed
    /// has an empty map — every swap clears it ([`Tab::set_page`], `jobs_ui`'s `DirPageReady`) — so
    /// "what does it not know" and "what does it show" are the same list, and the cheap
    /// [`Tab::unresolved_dir_rows`] is all of it. A tab that already believes numbers is being
    /// *corrected*, and then the question has to be [`Tab::loaded_dir_rows`]: the row the engine
    /// deleted is precisely the row the map already has, and an insert-only pass over the rows it
    /// lacks cannot report a deletion — which is how a tab came to paint a total the walk next door
    /// had just thrown away, for the rest of the session (review finding 1, and §10.4's "a landing
    /// walk refreshes what is on screen" being a no-op for anything already on screen). The refresh
    /// therefore **replaces** the map with the answer: a `None` deletes the key, because §2's rule
    /// is that `--` beats a stale number in every layer that paints one.
    ///
    /// The re-ask is gated on [`SizeService::is_ready`](zenman_core::services::sizes::SizeService):
    /// while the file is still opening every answer is a miss, and blanking the screen on that is a
    /// flicker rather than an honesty (§14's startup). A still-opening cache keeps the cheap path.
    ///
    /// Cost, measured on this checkout (release, `Session::dir_sizes` over 10 000 directory keys,
    /// a session whose mirror starts empty): **6.2 ms cold**, **3.1 ms warm**, and one store
    /// transaction either way — [`lookup_many`](zenman_core::services::sizes::SizeService::lookup_many)
    /// counts its `begin_read` once per batch (`services/sizes.rs:692`, pinned by
    /// `lookup_many_answers_a_whole_batch_from_one_store_transaction`), so a re-resolve is 10 000
    /// B-tree descents inside one snapshot and not 10 000 transactions. A 1 000-row page is a tenth
    /// of that, on the logic pass, once per refresh — never per frame.
    fn resolve_tab_sizes(&mut self, slot: PaneSlot, ix: usize) {
        let Some(tab) = self.model.tab_at((slot, ix)) else {
            return;
        };
        // The map being empty *is* the page-landing case, so the gate needs no third flag: a tab
        // with nothing to re-check asks the cheap question by construction.
        let recheck = !tab.sizes.is_empty() && self.session.size_cache().is_ready();
        let keys = if recheck {
            tab.loaded_dir_rows()
        } else {
            tab.unresolved_dir_rows()
        };
        if keys.is_empty() {
            if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                tab.sizes_stale = false;
                if recheck {
                    // Not one directory row left to ask about, and a map full of numbers: they are
                    // rows this page no longer shows, and the refresh is what notices.
                    tab.sizes.clear();
                    tab.sizes_partial.clear();
                }
                tab.note_sizes_changed();
            }
            return;
        }
        let refs: Vec<&AbsPath> = keys.iter().collect();
        // The `SizeRecord` batch and not the `FileSizes` one, because §10's `~` is a flag and the
        // projection loses it (`size-cache` §12/D10). Every other mode reads the same `sizes()` pair
        // it read before, so nothing about them changes.
        let answers = self.session.dir_size_records(&refs);
        // §8.5's re-arm, part 1: what the tab *believed* before this batch replaced it. Only the
        // recheck pass can hold anything — a landing page cleared the map — so this clone is paid
        // on refreshes, never on arrivals.
        let held: Vec<AbsPath> = if recheck {
            self.model
                .tab_at((slot, ix))
                .map(|tab| tab.sizes.keys().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let Some(tab) = self.model.tab_at_mut((slot, ix)) else {
            return;
        };
        tab.sizes_stale = false;
        if recheck {
            // The answer covers every row the tab shows, so the map starts from it rather than
            // from what it held: a key the engine has is a number no row may paint.
            tab.sizes.clear();
            tab.sizes_partial.clear();
        }
        for (path, record) in keys.into_iter().zip(answers) {
            if let Some(record) = record {
                // §10.7's rule for the flag map is the rule for the number map: it is refilled from
                // the engine's answer and never kept across a refresh, so `sizes_partial` is a
                // subset of `sizes` and not a memory of a total the engine deleted.
                if record.has_flag(zenman_core::store::sizes::F_PARTIAL) {
                    tab.sizes_partial.insert(path.clone());
                }
                tab.sizes.insert(path, record.sizes());
            }
        }
        // §8.5's re-arm, part 2: **a deletion, never an arrival, is the loop-proof.** A key the tab
        // held on the last pass that the engine no longer answers is the size cache's own report
        // that something under the tree was deleted (§9.2's rule takes the subject and every
        // ancestor row with it) — which is exactly the event §8.5 says must get the numbers back
        // without the user asking. A *landing* walk only ever ADDS keys (the fan-out writes rows
        // for everything it read; it cannot un-answer a row that was answered a frame ago), so
        // this cannot fire on the pass that a re-armed walk itself triggers, and the one-shot latch
        // (`finish_root_walk`) re-closes behind it: one deletion, one walk. In a tree containing an
        // unreadable directory `satisfied` can never become true, so without this the *first*
        // delete latched the tab forever; a non-tree tab just gets two bool writes on its dead
        // `SizeTree`. `sizes_partial` stays consistent for free: it was refilled from the same
        // answers as `sizes`, and this touches neither map.
        if recheck
            && tab.flat == FlatMode::SizeTree
            && held.iter().any(|path| !tab.sizes.contains_key(path))
        {
            tab.tree.allow_remeasure();
        }
        // §7's *sizes* stamp, for every mode: the cached tree rows are built out of the map that just
        // changed. On a tab that is not a tree this is one bool write, which is the point of making
        // the stamp unconditional (§7's note on the same rule in `Tab::set_page`).
        tab.note_sizes_changed();
    }

    /// §8's pass: rebuild the Size Tree orders, and ask for the one walk that sizes each tree tab.
    ///
    /// It runs on the logic pass, right after [`Self::refresh_stale_sizes`], for one reason: that is
    /// the beat on which "what the tree paints a number from" changes, and §7's rule is that the
    /// order is built on a stamp and *read* per frame. The paint path's own `size_tree::refresh`
    /// call is gone, so this is the only caller and `RowOrder` stays a pure reader.
    ///
    /// The ask is §8.1's whole design in one line — **one** `dir_size(root)` per tab, because the
    /// fan-out walk writes a row for every descendant directory and a per-node walk would ask the
    /// same question 20 000 times — and §8.4's loop-proof is the reason it does not run away:
    ///
    /// * a tab that is not a Size Tree, an archive listing, or a tree with no host path asks nothing;
    /// * a root with a job already in `Tab::pending_size` asks nothing (that is the same map the
    ///   `Folder size` gesture uses, so the two cannot double-ask);
    /// * `size_subtree_known(root)` **and** a row for the root in `Tab::sizes` means the picture is
    ///   complete, and nothing is asked;
    /// * a walk that came back without making the picture complete latches `walk_failed`, which is
    ///   what turns "the mode measures the folder" into anything other than "the mode starts a job
    ///   every frame". A folder that is only *temporarily* unreadable is not wedged by the latch:
    ///   `Refresh`, re-entering the mode and an explicit `Folder size` on the root all clear it, and
    ///   the case the latch refuses is one the engine itself says it cannot answer.
    ///
    /// The latch is kept here and not in `jobs_ui::route`, which is where the job is dropped from
    /// `pending_size`: `route` has no `Session` to ask whether the walk left a row behind, and the
    /// pass that owns the asking is the one that can answer it one frame later — `Tab::tree`'s
    /// `asked` flag is the "a walk is outstanding" memory `route` would otherwise have to hand over.
    fn tick_size_trees(&mut self) {
        let slots: Vec<PaneSlot> = self.model.panes.keys().copied().collect();
        for slot in slots {
            let Some(ix) = self.shown_tab_index(slot) else {
                continue;
            };
            // (a) the rebuild, on the stamp (§7). `refresh` returns at once when nothing changed, so
            // the cost of this line on the 59 frames in which nothing did is a bool read.
            if let Some(tab) = self.model.tab_at_mut((slot, ix))
                && tab.flat == FlatMode::SizeTree
            {
                crate::panels::size_tree::refresh(tab);
            }
            // (b) the gate. Every question is answered into copies first: the ask at the bottom
            // takes `&mut self`, and a tab borrowed across a `Session` call is a borrow the borrow
            // checker is right to refuse.
            let Some(tab) = self.model.tab_at((slot, ix)) else {
                continue;
            };
            if tab.flat != FlatMode::SizeTree {
                continue;
            }
            let Some(root) = tab.path.host_abs() else {
                continue;
            };
            // §1.8 of the size-cache design, twice over: an archive tab is refused the mode at all
            // (`SetFlat`'s guard), and its `Tab::sizes` is empty by `dir_rows`' rule, so a walk of
            // the *container* would size the zip and paint it on every member row.
            let archive = matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. });
            let measured = tab.sizes.contains_key(&root);
            let asking = tab.pending_size.values().any(|waiting| waiting == &root);
            let asked = tab.tree.root_walk_asked();
            let latched = tab.tree.walk_failed;
            // A still-opening size cache answers every question "no", and latching on that would
            // spend the tab's one ask on the cache's startup (`size-cache` §14's same rule as
            // `resolve_tab_sizes`' `is_ready` gate). Wait for it.
            if !self.session.size_cache().is_ready() {
                continue;
            }
            // The store question comes *after* the cheap flags, not before them, and on exactly
            // the frames whose answer is used. `size_subtree_known` is a mirror read when the root
            // has a row and a **store read transaction** when it does not (`SizeService::lookup`
            // falls through to `reader.read_many` on a miss, and a miss is never memoised) — and
            // the root has no row for the whole window a walk is in flight, because the fan-out
            // records the root at the *end* of the walk. Asking it on every frame was therefore
            // one `begin_read` per frame per shown tree tab while a walk ran, and forever for a
            // latched tab whose root never got a row.
            //
            // The reordering is semantics-preserving, branch for branch:
            // * `asking` — the finish arm needs `!asking` and the ask arm needs `!asking`, so on a
            //   frame with a walk out, `known` could only be computed and dropped. Skip it.
            // * `latched && !asked` — the finish arm needs `asked` and the ask arm needs
            //   `!latched`; nothing this frame can happen. Skip it.
            // * `asked && !asking` — the finish arm below. After it, the ask arm cannot fire in
            //   the same pass whatever `satisfied` says (satisfied ⇒ `!satisfied` is false;
            //   unsatisfied ⇒ the fresh latch is), so the `continue` changes nothing but borrows.
            if asking {
                continue;
            }
            if latched && !asked {
                continue;
            }
            // The entry stamp is consumed here, after the two `continue`s that can happen on a
            // frame where no ask is possible at all (a walk out, a latched tab), so an entry
            // cannot lose its fresh scan to a frame that was never going to ask — and before the
            // store question, so the flag can never loop (§8.4's loop-proof, size-tree §8.5's
            // re-seed-on-entry rule).
            let rescan = self
                .model
                .tab_at_mut((slot, ix))
                .is_some_and(|tab| tab.tree.take_rescan());
            let known = !archive && self.session.size_subtree_known(&root);
            let satisfied = known && measured;
            if asked {
                // The walk this tab started has finished (its job left `pending_size` with the
                // terminal event, `jobs_ui.rs`). Either it made the picture what the gate wants —
                // in which case the tab is *not* latched, so §8.5's self-healing can ask again
                // after a delete takes the root's row away — or it did not, and asking again this
                // frame is the loop §8.4 exists to stop.
                if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                    tab.tree.finish_root_walk(satisfied);
                }
                continue;
            }
            if !archive && !latched && (rescan || !satisfied) {
                // A fresh entry asks the forget-and-re-walk verb regardless of `satisfied` — a
                // complete cache still re-seeds, that is the product rule (§8.5); the ordinary
                // unsatisfied ask keeps the cached shortcut.
                if rescan {
                    self.measure_size_fresh(slot, &root);
                } else {
                    self.measure_size(slot, &root);
                }
            }
        }
    }

    /// Read one Size Tree node's children (§3's decision D1: the rows of the tree come from one
    /// plain listing per opened node, and a node's first fold-out is the moment its listing is
    /// asked for).
    ///
    /// The request is the one a tab change makes for the same folder: [`Session::page_dir`] with a
    /// **non-flat** [`ListDir`], which answers `Receipt::Done` synchronously — `page_dir` only turns
    /// a *flat* miss into a job (`session.rs`, "a flat request that is not cached … becomes a
    /// `JobKind::List` job"), so this cannot hang the frame any longer than listing a folder in a tab
    /// can, and it lands in the same directory-cache entry `This folder` uses, TTL and all. That is
    /// the whole reason D1 is cheap.
    ///
    /// A node already in `kids` is not read again: the caller asks before the fold, and the fold
    /// back costs nothing (§14's test 5).
    fn open_node(&mut self, slot: PaneSlot, key: &str) {
        // A fold click is a *shown* tab's gesture, so the index is resolved here and carried down:
        // every helper below takes the address rather than re-deriving "the active tab", which is
        // exactly the assumption §15 step 5's re-read pass had to give up (see
        // [`Self::refresh_stale_tree_nodes`]).
        if let Some(ix) = self.shown_tab_index(slot) {
            // The outcome is the *re*-read caller's question (was the directory believed, or did
            // the read fail?); a first fold has no cached grandchildren to weigh against it.
            let _outcome = self.fetch_node(slot, ix, key);
        }
    }

    /// The listing behind [`Self::open_node`], answered with the fact the caller cannot get any
    /// other way — and there are now **three** of them, because the caller of a *re*-read has to
    /// tell "the directory says these are its children" apart from "the read failed": see
    /// [`FetchOutcome`].
    fn fetch_node(&mut self, slot: PaneSlot, ix: usize, key: &str) -> FetchOutcome {
        let Some((path, limit)) = self.node_request(slot, ix, key) else {
            return FetchOutcome::NotWritten;
        };
        let origin = self.session.next_origin();
        let req = ListDir {
            path,
            cursor: None,
            limit,
            // §9: the tree sorts its own rows on the stamp, so the *engine* is asked for the
            // listing's ordinary order and never for a sort that would have to stat a directory.
            // It is also the order the tab's own page was read in, so the cache key matches.
            sort: zenman_core::store::config::SortSpec::DEFAULT_SORT,
            flat: zenman_core::services::dirs::FlatMode::Off,
        };
        match self.session.page_dir(&req, origin) {
            Ok(Receipt::Done(page)) => {
                let total = page.total_count;
                // §11: this cursor is what the `… and N more` row fetches with, and it is `None`
                // exactly when the node is fully loaded — which is when that row goes away.
                let next = page.has_more.then_some(page.cursor);
                let entries = Arc::new(page.entries.clone());
                if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                    // `note_kids` is the one place §5.2's `rel_path` rewrite happens, so a fetch site
                    // cannot forget it and a deep row keys, resolves and deletes like a page row.
                    tab.tree
                        .note_kids(key.to_string(), TreeKids::new(entries, total, next));
                    // The fold-out just ADDED rows — and `Tab::sizes` was resolved over the rows
                    // that existed before them. `dir_rows` unions in every opened node's children,
                    // so one stale stamp and the next `refresh_stale_sizes` asks the engine for the
                    // fresh directory rows too; `note_sizes_changed` at the end of that pass re-stamps
                    // the order, and `tick_size_trees` — which runs *after* the refresh in the same
                    // logic pass (`logic`'s own order) — rebuilds it with the numbers, not a `--`.
                    // A fold-out made during the draw (the triangle's `run_command`) arrives at the
                    // next pass's refresh the same way; one made by the arrow chord runs inside
                    // `handle_keys`, the FIRST arm of the pass, so it too is resolved before the
                    // rebuild on that same pass. No reorder of `logic` is needed either way.
                    tab.sizes_stale = true;
                }
                FetchOutcome::Listed
            }
            // A non-flat request cannot answer `Running` (see the method's own doc). Treating it as
            // the empty answer rather than, say, a retry is the safe half of a case that does not
            // exist: the origin was never filed anywhere, so a page that did arrive would have no
            // tab to land in, and a node that keeps its triangle would invite the click again. And
            // *nothing was written*, which is what the re-read caller needs to know.
            Ok(Receipt::Running { .. }) => FetchOutcome::NotWritten,
            Err(e) => {
                // §B.4: an unreadable node gets an *empty* listing rather than a missing one, which
                // answers §5.4's "unknown" with "listed, and empty": the triangle goes away, and the
                // click that just failed cannot become a retry storm. The reason is not the pane's
                // `error` field — that belongs to the tab's own listing, and a node that will not
                // read is not the folder's failure. (No logger in this crate; the action log is for
                // user actions, and this is not one.)
                let _ = e;
                if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                    tab.tree.note_kids(
                        key.to_string(),
                        TreeKids::new(Arc::new(Vec::new()), 0, None),
                    );
                }
                FetchOutcome::ReadFailed
            }
        }
    }

    /// Re-read an **opened** node because something inside it changed (§15 step 5). The listing is
    /// [`Self::open_node`]'s — the same `node_request`, the same non-flat [`Session::page_dir`], the
    /// same `note_kids` write, which is a *replacement* and not an append: the whole point is that
    /// the row of the deleted file leaves the screen rather than staying on it.
    ///
    /// A re-read has two obligations a first read does not, and they are the reason this is a
    /// method of its own rather than a call to `open_node`:
    ///
    /// * the children of a node the new listing **no longer names** go with it
    ///   ([`SizeTree::forget_gone_children`]) — the order builder's orphan rule re-attaches a
    ///   vanished node's children one level up, which is right for a page that truncated and wrong
    ///   for a folder the disk no longer has; and
    /// * a selection holding a row that just left the listing has to leave too
    ///   ([`Tab::prune_selection`], which measures against [`Tab::all_rows`] and so sees the new
    ///   node listing), or `Delete` would name a file the tree no longer shows.
    ///
    /// **A failed read is not a statement about what the directory contains**, so it earns
    /// neither obligation in full: `forget_gone_children` is skipped, because the empty listing
    /// §B.4 wrote is the shell's rendering of "could not read", not the engine's report that the
    /// children are gone — throwing away every opened grandchild's listing (and its sizes) over a
    /// transient `EACCES` would punish state the disk never disputed. This is the size cache's
    /// §8.2 rule — *prune only on a clean row* — at the listing layer. The selection prune still
    /// runs, because the empty listing really did replace the rows on screen: a selection holding
    /// one of them would name a row the tree no longer paints.
    fn refetch_node(&mut self, slot: PaneSlot, ix: usize, key: &str) {
        let prune_only = match self.fetch_node(slot, ix, key) {
            FetchOutcome::Listed => false,
            FetchOutcome::ReadFailed => true,
            // Nothing was written, so nothing changed: neither the forget nor the prune has a
            // fact to act on.
            FetchOutcome::NotWritten => return,
        };
        if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
            if !prune_only {
                tab.tree.forget_gone_children(key);
            }
            tab.prune_selection();
        }
    }

    /// §15 step 5: re-read the opened nodes a `DirChanged` just made wrong.
    ///
    /// [`jobs_ui::route`] queues every directory the engine reported changed; this decides which of
    /// them the **tabs of every pane** have *open*, and re-reads exactly those. The three answers:
    ///
    /// * the tab's **own directory** → nothing. [`SizeTree::node_key_for`] answers `None` for it,
    ///   because the root's children are the page and [`Self::reload_stale`] has re-listed it
    ///   already, on the frame above this one;
    /// * a directory that is an **opened node** → [`Self::refetch_node`], the fold's own door;
    /// * a directory nobody opened → nothing. A node with no rows on screen has no rows to
    ///   correct, and reading it would be IO whose result nobody can see.
    ///
    /// **Every tab, not every shown tab.** The queue is drained once per frame and the drain is
    /// global, so a pass that only consulted the shown tab of each pane *threw the answer away*:
    /// a Size Tree tab sitting behind another tab in its pane (or behind a sibling pane's focus)
    /// never got to claim the directory it shows as a node, and its rows kept naming a file the
    /// engine had already deleted — §2's forbidden state, and one the user could only clear by
    /// folding the node and reopening it. Two ways out, and the second is the one taken:
    ///
    /// * re-queue what no shown tab claimed. Rejected: a directory nobody has open would then sit
    ///   in the queue forever (nothing ever claims it), so the "queue is a set, drained each pass"
    ///   invariant the rest of the file relies on would become a slow leak with no bound;
    /// * scan every tab of every pane. Taken: the scan is *questions*, not IO — see the cost note
    ///   below — and it makes the pass's answer independent of what the mouse happens to be on,
    ///   which is the property the mode's own promise ("a row painted is a row believed") asks for.
    ///
    /// Cost, bounded: the per-tab work is one `node_key_for` (a component-wise path compare) and
    /// one `kids` map lookup per queued directory, so a frame with T tabs and Q queued directories
    /// costs T × Q map lookups and allocates nothing unless a node actually matches. The IO is
    /// `page_dir` with `FlatMode::Off` **once per matching OPENED node** — never per tab, and a tab
    /// that is not a Size Tree answers at its `flat` test before any of that.
    ///
    /// One re-fetch per node per frame, from two directions: the queue is a *set* (three events
    /// naming `beta` are one entry, and an event that arrives while this pass is running is queued
    /// for the next one), and the keys are collected into a `BTreeSet` before the first read, so
    /// one node cannot be read twice for two spellings of the same directory. Nothing this pass
    /// does can be its own cause: the read is `page_dir` with `FlatMode::Off`, which is a listing
    /// and not a mutation — it never queues a `DirChanged`, and its origin is never filed in
    /// [`Tab::pending`] (the shell's record of "an origin of ours is still answering"), so an
    /// event naming the node it just read cannot exist. The ordering is the other half of the
    /// guard: `logic` runs before the pane's commands, so a fold click in the same frame finds the
    /// listing this pass wrote already in `kids`, and `needs_children` keeps it shut.
    fn refresh_stale_tree_nodes(&mut self) {
        let changed = self.model.take_tree_stale();
        if changed.is_empty() {
            return;
        }
        // (pane, tab, node) — the address `refetch_node` needs, decided on a borrow and read after
        // it is gone, which is the same reason `tick_size_trees` asks its questions of copies.
        let mut work: Vec<(PaneSlot, usize, String)> = Vec::new();
        let slots: Vec<PaneSlot> = self.model.panes.keys().copied().collect();
        for slot in slots {
            let count = self
                .model
                .panes
                .get(&slot)
                .map_or(0, |pane| pane.tabs.len());
            for ix in 0..count {
                let Some(tab) = self.model.tab_at((slot, ix)) else {
                    continue;
                };
                if tab.flat != FlatMode::SizeTree {
                    continue;
                }
                let Some(root) = tab.path.host_abs() else {
                    continue;
                };
                let keys: BTreeSet<String> = changed
                    .iter()
                    .filter_map(|abs| tab.tree.node_key_for(abs, &root))
                    // Only a node the user has opened has rows to correct (§15 step 5), and on a
                    // background tab that is also the whole question: an order it is not painting
                    // is rebuilt from `kids` the moment the tab is shown.
                    .filter(|key| tab.tree.kids(key).is_some())
                    .collect();
                work.extend(keys.into_iter().map(|key| (slot, ix, key)));
            }
        }
        for (slot, ix, key) in work {
            self.refetch_node(slot, ix, &key);
        }
    }

    /// Append a node's next page (§11's `… and N more` click). The row that asked is the row that
    /// disappears when the engine stops handing back a cursor, so a fully loaded node has no way to
    /// ask again and no button left to press.
    fn load_more_node(&mut self, slot: PaneSlot, key: &str) {
        let Some(ix) = self.shown_tab_index(slot) else {
            return;
        };
        let Some((path, limit)) = self.node_request(slot, ix, key) else {
            return;
        };
        let Some(cursor) = self
            .model
            .tab_at((slot, ix))
            .and_then(|tab| tab.tree.kids(key))
            .and_then(|kids| kids.next)
        else {
            return;
        };
        let origin = self.session.next_origin();
        let req = ListDir {
            path,
            cursor: Some(cursor),
            limit,
            sort: zenman_core::store::config::SortSpec::DEFAULT_SORT,
            flat: zenman_core::services::dirs::FlatMode::Off,
        };
        if let Ok(Receipt::Done(page)) = self.session.page_dir(&req, origin) {
            let next = page.has_more.then_some(page.cursor);
            if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                tab.tree
                    .append_kids(key, &page.entries, next, page.total_count);
            }
        }
        // A failed read leaves the cursor where it was: the row stays on screen, and the user's
        // next click is the retry. Silently dropping the row would hide rows that are still there.
    }

    /// The node's own listing request, in the tab's coordinates: the tab's folder joined to the
    /// node's key (§5.1's grammar *is* a relative path), and the page size the tab itself pages at.
    /// `None` for a tab that is not a Size Tree, or a key that will not parse as a path.
    ///
    /// `limit` is the tab's page size and not `0`: `Limits::page_size` clamps a request into
    /// `[1, dir_page_max]`, so a literal `0` would mean "one row" and not "the default" — the spec
    /// §15's "0 ⇒ default" is wrong about that clamp, and the tab's own number is the default the
    /// root page was read at.
    fn node_request(&self, slot: PaneSlot, ix: usize, key: &str) -> Option<(FsPath, usize)> {
        let tab = self.model.tab_at((slot, ix))?;
        if tab.flat != FlatMode::SizeTree || key.is_empty() {
            return None;
        }
        let path = tab.path.join_rel(key).ok()?;
        Some((path, tab.page_size))
    }

    /// The §10.4 pass: every tab a page landed in, or a walk finished under, reads its sizes back
    /// from the engine here — in the logic pass, so the paint pass only ever reads the map.
    fn refresh_stale_sizes(&mut self) {
        let mut todo: Vec<(PaneSlot, usize)> = Vec::new();
        for (slot, pane) in &self.model.panes {
            for (ix, tab) in pane.tabs.iter().enumerate() {
                if tab.sizes_stale {
                    todo.push((*slot, ix));
                }
            }
        }
        for (slot, ix) in todo {
            self.resolve_tab_sizes(slot, ix);
        }
    }

    /// The budget of [`Self::resolve_link_targets`]: at most this many `read_link` syscalls per pass per tab, so a page of thousands of links resolves over a few logic passes instead of freezing one — the same "bounded work on the logic pass" rule the size batch follows.
    const LINK_TARGET_BUDGET: usize = 256;

    /// The link-target pass, on the same "the rows are here" beat as the sizes: every tab's loaded page rows that are symlinks and whose target [`crate::state::Tab::link_targets`] does not know yet get one [`Session::symlink_target`] read here, on the logic pass, so the paint pass only ever reads the map.
    fn refresh_link_targets(&mut self) {
        let mut todo: Vec<(PaneSlot, usize)> = Vec::new();
        for (slot, pane) in &self.model.panes {
            for (ix, tab) in pane.tabs.iter().enumerate() {
                if tab.entries.entries.iter().any(|e| e.is_symlink) {
                    todo.push((*slot, ix));
                }
            }
        }
        for (slot, ix) in todo {
            self.resolve_link_targets(slot, ix);
        }
    }

    /// One tab's half of [`Self::refresh_link_targets`]: collect the symlink rows whose key the cache does not have yet, resolve each within the budget, and insert the answer.
    ///
    /// Archive tabs are skipped whole — their `row_abs` is the *container*, and a member's target is not the container's — and a `None` answer (a read that failed) is an answer too: it is what keeps a dangling link from being re-read on every pass.
    fn resolve_link_targets(&mut self, slot: PaneSlot, ix: usize) {
        let keys: Vec<AbsPath> = match self.model.tab_at((slot, ix)) {
            Some(tab) if !tab.path.store.is_archive() => tab
                .entries
                .entries
                .iter()
                .filter(|e| e.is_symlink)
                .filter_map(|e| tab.row_abs(e))
                .filter(|p| !tab.link_targets.contains_key(p))
                .take(Self::LINK_TARGET_BUDGET)
                .collect(),
            _ => Vec::new(),
        };
        if keys.is_empty() {
            return;
        }
        let Some(tab) = self.model.tab_at_mut((slot, ix)) else {
            return;
        };
        for key in keys {
            let target = self.session.symlink_target(&key);
            tab.link_targets.insert(key, target);
        }
    }

    fn tab_mut_of(&mut self, slot: PaneSlot) -> Option<&mut crate::state::Tab> {
        self.model.panes.get_mut(&slot)?.active_tab_mut()
    }

    /// Carry out one pane command (plan §4.1's bus, from `dock_content`'s draw).
    pub fn run_command(&mut self, slot: PaneSlot, command: PaneCommand) {
        match command {
            PaneCommand::Navigate(path) => {
                // A pane with no tab has nothing to navigate: Go's `navigateTo` returned silently
                // (`navigation.js:55-58`), which is what made a fresh pane feel unresponsive. The
                // click is unambiguous about intent, so the port opens the tab instead.
                if self.tab_mut_of(slot).is_none() {
                    self.open_tab(slot, path);
                    return;
                }
                self.remember_selection(slot);
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.navigate_to(path.clone(), tab_title(&path));
                }
                self.list(slot, false, false);
            }
            PaneCommand::Back | PaneCommand::Forward => {
                let path = {
                    let Some(tab) = self.tab_mut_of(slot) else {
                        return;
                    };
                    let path = if matches!(command, PaneCommand::Back) {
                        tab.go_back()
                    } else {
                        tab.go_forward()
                    };
                    tab.sel.reset();
                    path
                };
                if let Some(path) = path {
                    if let Some(tab) = self.tab_mut_of(slot) {
                        tab.path = path;
                        // §12's reset, on the door `navigate_to` does not guard: a new root is a new
                        // tree, and every key in `kids` and every fold is spelled for the folder the
                        // tab is leaving. Without this, Back re-attached the previous folder's opened
                        // nodes under the new root's rows — same spelling, different directory.
                        tab.tree.reset();
                    }
                    self.list(slot, false, false);
                }
            }
            PaneCommand::Up => {
                // `..` at the store root has nowhere to go: `FsPath::parent` is the honest guard
                // (it answers `None` at `/`), so no extra filter is needed here — and a filter
                // that is always true would be a comment pretending to be a check.
                let parent = self.tab_mut_of(slot).and_then(|tab| tab.path.parent());
                if let Some(parent) = parent {
                    self.remember_selection(slot);
                    if let Some(tab) = self.tab_mut_of(slot) {
                        tab.navigate_to(parent.clone(), tab_title(&parent));
                    }
                    self.list(slot, false, false);
                }
            }
            PaneCommand::BadAddress(text) => {
                self.notices
                    .post(crate::widgets::toast::Level::Warning, text);
            }
            PaneCommand::Open { ix } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.entries.entries.get(ix).cloned());
                let Some(entry) = entry else { return };
                self.open_row(slot, entry);
            }
            // Design §6's rule, in its most visible arm: a row the tree shows is a row the shell
            // can open. Resolved through [`Tab::row_by_key`] — the page first, then the opened
            // node — and then the *same* body the index form runs, store ladder included: a
            // directory navigates the tab (which resets the tree and re-measures the new root,
            // §12), a file does whatever the page's same-named row would do.
            PaneCommand::OpenKey { key } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.row_by_key(&key).cloned());
                let Some(entry) = entry else { return };
                self.open_row(slot, entry);
            }
            PaneCommand::FolderContext { path, at } => {
                // Go's breadcrumb `contextmenu` handler passed the chip's `data-path` to
                // `showFolderContextMenu` and stopped propagation (`navigation.js:211-215`). The
                // selection stays as it was: a chip is not a row.
                self.context_request = Some(MenuRequest {
                    slot,
                    subject: MenuSubject::Folder(path),
                    at,
                });
            }
            PaneCommand::TabContext { id, at } => {
                // The selection is folded **before** the request is recorded, because the menu is adopted
                // next frame and its rows are enabled off the selection: without the fold, a
                // `New Tab Group` greyed (or lit) for a stale set of tabs would fire on that set
                // (`Pane::right_click_selection`). What the right-click does *not* do is switch tabs:
                // Go's `showTabContextMenu` (`tabs.js:351-386`) never called `switchTab`.
                if let Some(pane) = self.model.panes.get_mut(&slot) {
                    pane.right_click_selection(id);
                }
                self.context_request = Some(MenuRequest {
                    slot,
                    subject: MenuSubject::Tab { id },
                    at,
                });
            }
            PaneCommand::Context { ix, at } => {
                // Recorded, not drawn: the menu is adopted next frame (`open_requested_menu`), and a
                // right-click that selects its row is already half the behaviour (Go's
                // `handlePaneContextMenu:19-27`) — but only *half*: Go selected the row **unless it was
                // already selected**, so right-clicking into a multi-selection keeps it and the menu acts
                // on the whole set. `Selection::fold_right_click` is that rule.
                self.context_request = Some(MenuRequest {
                    slot,
                    subject: MenuSubject::Listing(ix),
                    at,
                });
                if let Some(ix) = ix
                    && let Some(tab) = self.tab_mut_of(slot)
                {
                    tab.sel
                        .fold_right_click(ix, |i| tab.entries.entries.get(i).map(Tab::row_key));
                }
            }
            // The key-carrying twin: same fold rule (an unselected deep row is selected by its
            // right-click; a row already inside the selection leaves the set alone), same
            // record-don't-draw timing; only the resolver differs — the menu names the row by key
            // and `open_requested_menu` resolves it through `row_by_key`.
            PaneCommand::ContextKey { key, at } => {
                self.context_request = Some(MenuRequest {
                    slot,
                    subject: MenuSubject::Row(key.clone()),
                    at,
                });
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.sel.fold_right_click_key(&key);
                }
            }
            // The size hold's arm request (§11.1): the pane owns the row, the timer and the
            // decision; the shell owns the pixels the gesture is made of, and this is the frame's
            // report of where to put them. Cheap by construction — one small struct per frame,
            // and only while a hold is in flight.
            PaneCommand::SizeHold { key, at } => {
                self.size_ring = Some(SizeRing { key, at });
            }
            // …and the verb the hold fires into, or a `Folder size` menu row asks for.
            PaneCommand::FolderSize { key } => self.measure_row_size(slot, &key),
            // The link half of the hold gesture and the target-text click: both resolve the row's key again when the command runs — the row may have moved, or gone, between the press and the fire — the same rule `FolderSize` follows.
            PaneCommand::CopyLinkTarget { key } => self.copy_link_target(slot, &key),
            PaneCommand::RevealLinkTarget { key } => self.reveal_link_target(slot, &key),
            PaneCommand::Sort(column) => {
                if let Some(tab) = self.tab_mut_of(slot) {
                    // Go's own rule (`api/dir.go:121-124`): a fresh column starts *ascending*, and
                    // only a second click on the column already in play reverses it — the same rule
                    // [`SizeTree::set_sort`] applies to the tree's own sort, so the header behaves
                    // identically whichever order it is describing.
                    //
                    // §9: in a Size Tree the click changes **the tree's** sort and not the tab's.
                    // `Tab::sort` is what `list_at` sends to the engine and what `resort` re-reads
                    // the page with; the tree's rows are neither, and §9's whole point is that no
                    // engine call may be needed to re-order them. Everything else — every other
                    // mode, every other click — keeps the old path untouched.
                    if tab.flat == FlatMode::SizeTree {
                        tab.tree.set_sort(column);
                    } else {
                        let descending = tab.sort.column == column && !tab.sort.descending;
                        tab.resort(zenman_core::store::config::SortSpec { column, descending });
                    }
                }
            }
            PaneCommand::ToggleGrid => {
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.view = match tab.view {
                        zenman_core::store::config::ViewMode::Grid => {
                            zenman_core::store::config::ViewMode::List
                        }
                        _ => zenman_core::store::config::ViewMode::Grid,
                    };
                }
            }
            PaneCommand::SetFlat(flat) => self.run_set_flat(slot, flat),
            PaneCommand::LoadMore => self.list(slot, true, false),
            PaneCommand::FoldNode { key, expand } => {
                // One click, one fold, one listing read: fetch first (a no-op when the node is
                // already listed, which `apply_events` has just checked) and then put the fold where
                // the click asked for it, so the children are in `kids` before the order is rebuilt
                // and the very next frame shows them.
                if expand {
                    self.open_node(slot, &key);
                }
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.tree.set_folded(&key, !expand);
                }
            }
            PaneCommand::LoadMoreNode { key } => self.load_more_node(slot, &key),
            PaneCommand::LoadAll => self.list(slot, true, true),
            PaneCommand::Refresh => {
                // §12's `Refresh` row, for a Size Tree: re-list the root (below), drop the opened
                // nodes' listings, keep the folds, and unlatch the walk — the user just said the
                // picture may be wrong, which is exactly the fact the latch assumed it was not.
                if let Some(tab) = self.tab_mut_of(slot)
                    && tab.flat == FlatMode::SizeTree
                {
                    tab.tree.forget_listed();
                }
                self.list(slot, false, false);
            }
            PaneCommand::NewTab => {
                let path = self
                    .tab_mut_of(slot)
                    .map(|tab| tab.path.clone())
                    .unwrap_or(FsPath::ROOT);
                self.open_tab(slot, path);
            }
            PaneCommand::SelectTab { id, kind } => {
                // Resolved now, not when the command was queued: a stale command is dropped, never
                // clamped onto another tab. The click kind goes first, so the run a <kbd>Shift</kbd>
                // click takes is the run of the anchor it left behind, and `activate` then follows the
                // click — the pane shows what was clicked whatever the selection ended up as.
                if let Some(pane) = self.model.panes.get_mut(&slot) {
                    // Order matters: the range's anchor is whatever the *previous* click left, so the
                    // selection is taken before `select_tab` moves it, and the pane then shows the tab
                    // the click landed on (`show` does not touch the set it just built).
                    if kind == TabSelKind::Replace {
                        pane.activate(id);
                    } else {
                        pane.select_tab(id, kind);
                        pane.show(id);
                    }
                }
                // A restored hidden tab is lazy until the user actually asks for it. Listing the shown
                // tab here keeps click/keyboard tab switching honest without making boot read every
                // saved tab. Cached pages return immediately; cold ones become jobs.
                if let Some(ix) = self
                    .model
                    .panes
                    .get(&slot)
                    .and_then(|pane| pane.tabs.iter().position(|tab| tab.id == id))
                {
                    self.list_at_deferred(slot, ix);
                }
            }
            PaneCommand::BeginTabDrag(id) => {
                self.tab_drag = Some(TabDrag { slot, id });
            }
            PaneCommand::EndTabDrag(target) => self.end_tab_drag(slot, target),
            PaneCommand::CloseTab(id) => self.close_tabs(slot, &[id]),
            PaneCommand::CloseTabs(ids) => self.close_tabs(slot, &ids),
            PaneCommand::TabGroup { target, verb } => self.run_group_command(slot, target, verb),
            PaneCommand::GroupContext { id, at } => {
                // Recorded like any other menu request, and likewise without selecting anything: the
                // chip is not a tab, and a right-click that folded the run would be a surprise.
                self.context_request = Some(MenuRequest {
                    slot,
                    subject: MenuSubject::Group { id },
                    at,
                });
            }
            PaneCommand::BeginDrag { ix } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.entries.entries.get(ix).cloned());
                let Some(entry) = entry else { return };
                self.begin_drag_row(slot, &entry);
            }
            PaneCommand::BeginDragKey { key } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.row_by_key(&key).cloned());
                let Some(entry) = entry else { return };
                self.begin_drag_row(slot, &entry);
            }
            PaneCommand::DropInto { ix, copy } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.entries.entries.get(ix).cloned());
                let Some(entry) = entry else { return };
                self.drop_into_entry(slot, entry, copy);
            }
            PaneCommand::DropIntoKey { key, copy } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.row_by_key(&key).cloned());
                let Some(entry) = entry else { return };
                self.drop_into_entry(slot, entry, copy);
            }
            PaneCommand::DropOnBackground { copy } => self.drop_into_pane(slot, copy),
            PaneCommand::CommitRename { ix, name } => {
                let tab = self.tab_mut_of(slot);
                let entry = tab.and_then(|tab| tab.entries.entries.get(ix).cloned());
                match entry {
                    Some(entry) => self.commit_rename_row(slot, &entry, name),
                    // The row the editor was drawn over is gone: disarm, exactly as the old body
                    // did when its index answered `None`.
                    None => {
                        if let Some(tab) = self.tab_mut_of(slot) {
                            tab.rename_target = None;
                            tab.rename_editor = None;
                        }
                    }
                }
            }
            PaneCommand::CommitRenameKey { key, name } => {
                let entry = self
                    .tab_mut_of(slot)
                    .and_then(|tab| tab.row_by_key(&key).cloned());
                match entry {
                    Some(entry) => self.commit_rename_row(slot, &entry, name),
                    None => {
                        if let Some(tab) = self.tab_mut_of(slot) {
                            tab.rename_target = None;
                            tab.rename_editor = None;
                        }
                    }
                }
            }
            // Arm the in-cell rename on a named row — the keyed twin of what <kbd>F2</kbd>'s
            // `start_rename` does with the selection's one key. `finish_editor` seeds the buffer
            // through `row_by_key`, so a deep row gets its field like any other.
            PaneCommand::BeginRenameKey { key } => {
                let found = self
                    .tab_mut_of(slot)
                    .is_some_and(|tab| tab.row_by_key(&key).is_some());
                if !found {
                    self.notices.post(
                        crate::widgets::toast::Level::Warning,
                        format!("rename: no row {key:?}"),
                    );
                    return;
                }
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.rename_target = Some(key);
                }
            }
            PaneCommand::CancelRename => {
                if let Some(tab) = self.tab_mut_of(slot) {
                    tab.rename_target = None;
                    tab.rename_editor = None;
                }
            }
            PaneCommand::SelectAll | PaneCommand::SelectNone => {
                if let Some(tab) = self.tab_mut_of(slot) {
                    let keys: Vec<String> = tab
                        .entries
                        .entries
                        .iter()
                        .map(|e| crate::state::Tab::row_key(e).to_string())
                        .collect();
                    if matches!(command, PaneCommand::SelectAll) {
                        tab.sel
                            .select_all(keys.len(), |i| keys.get(i).map(String::as_str));
                    } else {
                        tab.sel.select_none();
                    }
                }
            }
        }
        // Whatever the command did, the tab strip's invariants (`docs/tab-groups-design.md` §2) are the
        // pane's business, and this is the one point every command passes through: a verb that folds a
        // run it just emptied, or closes a tab out from under the selection, fails here in the suite that
        // exercised it instead of painting something impossible later.
        if let Some(pane) = self.model.panes.get(&slot) {
            pane.debug_assert_invariants();
        }
    }

    /// The `PaneCommand::SetFlat` arm, body and all (Transfer Center M0's drive-by: the arm
    /// is where [`ZenApp::run_command`]'s cognitive complexity lived once the size-tree guards
    /// stacked up, and the crate's `cognitive_complexity = "deny"` budget wants one verb per body).
    /// The one textual change: the arm's early `return` on the archive refusal became this body's
    /// own exit, so `run_command`'s trailing `debug_assert_invariants` now runs on that path too —
    /// nothing was mutated there, so the assertion is vacuously true there.
    fn run_set_flat(&mut self, slot: PaneSlot, flat: FlatMode) {
        // The mode is *listing* state, not just paint state: it changes which rows the engine
        // walks (`ListDir::flat`) and which cache entry answers (`DirCacheKey::flat`), so the
        // click re-lists instead of re-painting. Go's toolbar did the same — the dropdown
        // called `loadDirectory` again (`navigation.js:92-97`).
        // §15 step 3's archive guard. An archive's members have **no size cache to read**:
        // `size-cache` §17.2 — nothing ever writes an `ar:` row, so every directory row would
        // read `--` forever — and `Session::page_dir`, the call a per-node fold-out makes, is
        // a host-path call (`require_local`), so a fold-out inside an archive could only fail
        // (§B.4). A mode that cannot show a number and cannot open a folder is not a mode, so
        // the click is refused and the reason is said out loud.
        if flat == FlatMode::SizeTree
            && self.tab_mut_of(slot).is_some_and(|tab| {
                matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. })
            })
        {
            self.notices.post(
                toast::Level::Warning,
                "size tree: an archive's members have no size cache",
            );
            return;
        }
        if let Some(tab) = self.tab_mut_of(slot) {
            tab.flat = flat;
            // The rows the new mode still has keep their selection (keys are listing-relative
            // paths, and a root row's rel path *is* its name); [`Tab::set_page_keeping_selection`]
            // prunes the rest when the page lands.
            tab.collapsed_groups.clear();
            // §12: the tree's state belongs to the mode the way the group folds belong to the
            // flat modes — leaving it drops it, entering it starts from nothing (and from the
            // tree's own biggest-first default, §9). `Tab::sort` is left alone on purpose: it
            // is the order the *listing* is in, and the mode the tab comes back to must come
            // back the way the user left it. Entering `SizeTree` additionally stamps the
            // fresh-scan-on-entry flag (`size-tree` §8.5, product rule D2): the delta-
            // maintained cache is trusted only until the next entry.
            tab.tree.reset_for_flat(flat == FlatMode::SizeTree);
        }
        self.list(slot, false, false);
    }

    /// The body both `PaneCommand::Open{ix}` and its keyed twin run (Step 4's extraction: one
    /// behaviour, two addressing forms — plan **D7**'s rule read from the command side).
    fn open_row(&mut self, slot: PaneSlot, entry: zenman_core::entry::FileEntry) {
        // Step 13b: entering a row can change **store**. `FsPath::enter`/`as_store` own the
        // rule (an archive-named row opens its container), and the cap is structural:
        // `MAX_NEST_DEPTH` is 2, so at depth 2 an archive-named member is a member and the
        // row activates as a file — "a third level does not open" (§7 row 13).
        let depth = self
            .tab_mut_of(slot)
            .map(|tab| tab.path.store_depth())
            .unwrap_or_default();
        let opens_store = entry.is_dir
            || (zenman_core::path::is_archive_name(&entry.name)
                && depth < zenman_core::archive::MAX_NEST_DEPTH);
        let child = {
            let Some(tab) = self.tab_mut_of(slot) else {
                return;
            };
            let joined = if entry.rel_path.is_empty() {
                tab.path.enter(&entry.name).ok()
            } else {
                // The row's own path — which for an archive row means "resolved against the
                // store root", because a member's `rel_path` is its whole internal path
                // (`Tab::row_fs`). Joining that on the listed directory would double it and
                // open a path that does not exist.
                tab.row_fs(&entry)
            };
            let joined = joined.or_else(|| tab.path.enter(&entry.name).ok());
            joined.map(|joined| {
                // `as_store` is the store switch; anything it refuses (a plain file, a
                // depth-2 member) stays the plain joined path.
                if opens_store {
                    joined.as_store().unwrap_or(joined)
                } else {
                    joined
                }
            })
        };
        let Some(child) = child else { return };
        if opens_store {
            self.remember_selection(slot);
            if let Some(tab) = self.tab_mut_of(slot) {
                tab.navigate_to(child, entry.name.clone());
            }
            self.list(slot, false, false);
        } else {
            // A file row (or a member past the store cap): hand it to the desktop. This is
            // the same behaviour the menu's `Open` row runs — `Command::Open` and this arm
            // are two front ends on one action (plan **D7**) — and until now this arm only
            // *said* the row was opened. The path is the row's own `row_abs`, because a
            // double-click owes nothing to what the first click of the pair selected.
            let Some(abs) = self.shown_tab(slot).and_then(|tab| tab.row_abs(&entry)) else {
                self.notices.post(
                    crate::widgets::toast::Level::Warning,
                    format!("open {}: this tab lists no local path", entry.name),
                );
                return;
            };
            self.run_open(slot, vec![abs], Some(child));
        }
    }

    // ------------------------------------------------------------------------ drag & drop (10c)

    /// Go's `dragstart` (`file-list.js:299-306`): a row outside the selection *replaces* it, and the
    /// payload is the selection, not the row. The mode is the clipboard's own op, which is what makes
    /// a Go drag "paste the clipboard into that folder" rather than a copy of what was grabbed.
    ///
    /// One body for both addressing forms (Step 4): `BeginDrag{ix}` resolves its row out of the
    /// page, `BeginDragKey{key}` through [`Tab::row_by_key`], and the payload rule — a grabbed row
    /// inside the selection drags the whole selection, one outside it drags only itself — is
    /// identical. The selection side is [`Self::selection_fs`], which walks [`Tab::all_rows`], so a
    /// selection of deep rows drags deep paths.
    fn begin_drag_row(&mut self, slot: PaneSlot, entry: &zenman_core::entry::FileEntry) {
        let paths = {
            let Some(tab) = self.shown_tab(slot) else {
                return;
            };
            let key = Tab::row_key(entry);
            if tab.sel.contains(key) {
                self.selection_fs(slot)
            } else {
                tab.row_fs(entry).map(|path| vec![path]).unwrap_or_default()
            }
        };
        if paths.is_empty() {
            return;
        }
        // A drag out of an archive is a read: the store is read-only, so a *move* would ask core
        // for `PasteMode::Cut` of members, which `Session::paste` refuses with `VfsReadOnly`.
        // Grab a copy instead — pasting members into a host directory extracts them.
        let mode = if self.in_archive(slot) {
            crate::drag_drop::DragMode::Copy
        } else {
            crate::drag_drop::grab_mode(self.session.clipboard().as_ref())
        };
        self.drag = Some(crate::drag_drop::DragPayload {
            source: slot,
            paths,
            mode,
        });
    }

    /// The payload the release means, taken out of the app before the frame's end clears it.
    fn take_drag(&mut self, copy: bool) -> Option<crate::drag_drop::DragPayload> {
        let mut payload = self.drag.take()?;
        if copy {
            payload.mode = crate::drag_drop::DragMode::Copy;
        }
        Some(payload)
    }

    /// A drop on a directory row: Go's `executeFileOp('paste', sources, path)` (`file-list.js:320-330`).
    ///
    /// Both addressing forms land here (Step 4): the caller resolves the row — by listing index for
    /// `DropInto{ix}`, by [`Tab::row_by_key`] for `DropIntoKey{key}` — and the paste below is the
    /// same one, into the row's own `row_abs`, which for a deep folder row is the folder the
    /// pointer sits on and not the tab's page next door.
    fn drop_into_entry(
        &mut self,
        slot: PaneSlot,
        entry: zenman_core::entry::FileEntry,
        copy: bool,
    ) {
        // An archive pane is not a writable destination: its rows' `row_abs` answers the
        // *container*, so without this gate a drop on a member row would paste next to the zip.
        // Same refusal (and same words) as the keyboard ladder's [`Self::READ_ONLY_REFUSED`].
        if self.in_archive(slot) {
            self.drag = None;
            self.notices.post(
                toast::Level::Warning,
                "drop: an archive listing is read-only — extract it first",
            );
            return;
        }
        let Some(payload) = self.take_drag(copy) else {
            return;
        };
        if !entry.is_dir {
            // Unreachable through the pane, which only offers directory rows — but `PaneCommand` is a
            // public seam, and a drop on a file must be refused out loud, not pasted next to it.
            self.notices.post(
                toast::Level::Warning,
                format!("drop: {} is not a folder", entry.name),
            );
            return;
        }
        let Some(dest) = self.shown_tab(slot).and_then(|tab| tab.row_abs(&entry)) else {
            return;
        };
        self.drop_paste(&payload, slot, dest, payload.mode);
    }

    /// A drop on a pane's own background — `DropIntent::PasteInto{pane}`, into the directory it shows.
    fn drop_into_pane(&mut self, slot: PaneSlot, copy: bool) {
        // The background of an archive listing is not a directory: `shown_dir_abs` would answer the
        // *container* itself, so the drop would target `/a/b.zip`. Refused, like the keyboard
        // `Paste` in the same pane.
        if self.in_archive(slot) {
            self.drag = None;
            self.notices.post(
                toast::Level::Warning,
                "drop: an archive listing is read-only — extract it first",
            );
            return;
        }
        let Some(payload) = self.take_drag(copy) else {
            return;
        };
        let Some(dest) = self.shown_dir_abs(slot) else {
            self.no_directory(Command::Paste);
            return;
        };
        self.drop_paste(&payload, slot, dest, payload.mode);
    }

    /// A drop the *dock* routed at a pane body rather than the pane's own rows (`DockContent`'s half of
    /// the seam, which the file drag does not normally reach).
    pub fn drop_from_dock(&mut self, slot: PaneSlot) {
        self.drop_into_pane(slot, false);
    }

    /// The drop's paste, behind the same collision pre-flight the clipboard chords run — so a drop can
    /// never clobber silently either.
    pub fn drop_paste(
        &mut self,
        payload: &crate::drag_drop::DragPayload,
        slot: PaneSlot,
        dest: AbsPath,
        mode: crate::drag_drop::DragMode,
    ) {
        let conflicts = self.paste_conflicts(&dest, &payload.paths);
        let same_dir = payload
            .paths
            .first()
            .and_then(|path| path.parent())
            .is_some_and(|parent| parent == FsPath::from_abs(dest.clone()));
        if same_dir && conflicts.is_empty() {
            // Dropping rows back into their own directory: Go performed the no-op happily, core refuses
            // it (plan F11), and the refusal is worth hearing rather than watching nothing happen.
            self.notices.post(
                toast::Level::Info,
                format!("{}: already there", mode.word().to_lowercase()),
            );
            return;
        }
        if !conflicts.is_empty() {
            self.open_paste_conflict_confirm(
                slot,
                dest,
                Some(mode.paste_mode()),
                payload.paths.clone(),
                conflicts,
            );
            return;
        }
        self.run_paste_with(
            slot,
            dest,
            Some(mode.paste_mode()),
            &payload.paths,
            ConflictPolicy::SkipExisting,
        );
    }

    /// File the active tab's selection under its directory (plan §4.3's `sel_by_path`).
    fn remember_selection(&mut self, slot: PaneSlot) {
        let Some(tab) = self.tab_mut_of(slot) else {
            return;
        };
        let key = tab.path.to_string();
        let sel = tab.sel.clone();
        tab.sel_by_path.insert(key, sel);
    }

    /// Re-apply the theme after a change (settings load, `F5`-adjacent toggles from step 10).
    pub fn set_theme(&mut self, ctx: &egui::Context, choice: ThemeMode) {
        self.theme = choice;
        theme::apply(ctx, choice);
        self.tokens = theme::tokens(&ctx.global_style());
    }

    /// Change the grid (plan §5.7 `set_layout`: the only way the grid changes shape).
    pub fn set_layout(&mut self, slots: Vec<zenman_core::store::config::PaneSlot>) {
        let keep_mode = if slots.len() >= 2 {
            LayoutMode::Split
        } else {
            LayoutMode::Single
        };
        self.model.layout = keep_mode;
        dock::set_layout(&mut self.model, &mut self.dock, slots);
        // Go's `updateLayout` seeds every new pane with a tab; without it a 2/4-pane grid opens
        // panels the user cannot drive at all.
        self.fill_empty_panes();
    }

    /// Give every pane of the current grid that has no tab a tab on the directory the user was
    /// looking at — Go's `updateLayout` (`split-view.js:47-57`, `68-74`), which is why a fresh split
    /// or quad pane in the original was never blank.
    ///
    /// Without it the new pane has no address bar to type in, nothing to list, and every
    /// tab-dependent command (sidebar navigation, `Up`, the ribbon) bails on its `active_tab()`, so
    /// the pane reads as dead. The source is the directory in view (any pane's shown tab, since the
    /// active one may itself be empty); the active pane is not moved, so focus stays where the user
    /// left it, and panes that already have tabs are left alone — a toggle back and forth preserves
    /// them.
    ///
    /// A grid where **nothing** has a tab is left alone too: that is the start-of-run case, and the
    /// caller (apps/zenman) answers it with the home directory rather than Go's `/` fallback — the
    /// same reason the port refuses to open on the server's cwd. Returns the number of panes seeded.
    pub fn fill_empty_panes(&mut self) -> usize {
        let source = match self
            .model
            .panes
            .iter()
            .find(|(_, pane)| !pane.tabs.is_empty())
            .and_then(|(_, pane)| pane.active_tab())
        {
            // Any tabbed pane, not necessarily the active one: the source is only "the directory the
            // user was looking at", and an active pane that is itself empty has nothing to offer.
            Some(tab) => tab.path.clone(),
            None => return 0,
        };
        let empty: Vec<PaneSlot> = self
            .model
            .panes
            .iter()
            .filter(|(_, pane)| pane.tabs.is_empty())
            .map(|(slot, _)| *slot)
            .collect();
        for slot in &empty {
            self.open_tab(*slot, source.clone());
        }
        empty.len()
    }

    /// Per-frame non-drawing work (plan §5.7: poll jobs, drain events, request repaint while
    /// busy). The `logic` half of the fork's `eframe::App` contract, spelled without the `Frame`
    /// parameter so `egui_kittest` can drive it (the Harness has no logic/ui pair — plan §2.2
    /// correction, see the step-7 §9.2 row).
    pub fn logic(&mut self, ctx: &egui::Context) {
        self.handle_keys(ctx);
        // The switcher's tick, **immediately after** the keys and before anything else
        // (`docs/tab-switcher-design.md` §5): a chord press and its release that land in one frame
        // must still open *and* commit the panel (feature 3's quick tap), so nothing that can prune,
        // commit or cancel may run later in the pass than this.
        self.tick_switcher(ctx);
        JobsUi::tick(self, ctx);
        // Step 13b: the two archive polls, once per frame each (`Dialog::show` never touches the
        // engine, so the size answer and the extract progress are collected here).
        crate::dialogs::properties::tick(self);
        crate::dialogs::extract::tick(self);
        // The paste-rename card's "is this name taken?" list, re-asked of the engine once per
        // frame and before the draw pass that validates the field (the card may not stat).
        self.refresh_paste_rename_taken();
        // Transfer Center M0: the paste panels poll the slots `JobsUi::tick` just refreshed, in
        // the same beat the extract panels poll theirs.
        crate::panels::transfer::tick(self, ctx);
        // 13a's teardown handover: collect finished extractions past the retention window and drop
        // stale manifests. Bounded work (both caches are capped by `Limits`), and only once the
        // session has actually opened a store.
        if self.archives_touched {
            self.session.archive_gc();
            self.session.archives().store().cache().evict_stale();
        }
        // The quick-find dialog's keystroke → engine seam (plan §5.8's `tick`), *after* the event
        // drain so a `SearchReady` never races the request that supersedes it in the same frame.
        crate::dialogs::quick_find::tick(self, ctx);
        // The Search Manager's poll/debounce (plan §5.8's `tick`, step 12c), same place for the same
        // reason: after the event drain, so an answer never races the request that superseded it.
        crate::dialogs::search_manager::tick(self, ctx);
        self.reload_stale();
        // §15 step 5: the Size Tree's *rows*, on the same beat as its re-list. A `DirChanged`
        // inside an opened node names a directory the tab does not list (it lists the parent), so
        // `reload_stale` cannot reach it and the node's listing on screen is the one the engine
        // just changed. Queued by `jobs_ui::route`, drained here, before the size pass and the
        // order rebuild so the corrected rows are the ones the frame stamps and paints.
        self.refresh_stale_tree_nodes();
        // The size map, after the reloads: a page that landed this frame (a `DirPageReady`, or a
        // `DirChanged` that queued a re-list) has its directory rows resolved here, once, before
        // any painter asks for a cell (§10.4).
        self.refresh_stale_sizes();
        // The symlink targets, on the same beat: a page's symlink rows get their `read_link` here, once, before any painter asks for the `> target` text or a click asks for the copy.
        self.refresh_link_targets();
        // §8's pass, on the same "the engine's answers changed" beat: the Size Tree orders are
        // rebuilt on their stamps (the paint path is a reader, §7), and the one walk that sizes a
        // tree tab is asked for, once, behind §8.4's gate.
        self.tick_size_trees();
        // The user-icon prime (`.scratch/PLAN_file-picker.md` step 2, widened to Quick Launch by
        // `docs/quick-launch-plan.md` §4): the stored icon names of the action list *and* the quick
        // rows reach `icons::prime` from the frame's logic pass, before any painter can ask for a
        // glyph — and only on the frames after one of those lists changed.
        self.prime_user_icons();
        // The reveal's second half: a row can only be selected and scrolled onto once its directory
        // is on screen, which is a frame later when the pane has never listed it.
        self.apply_reveal();
        let now = Instant::now();
        self.last_frame = now;
        // The zoom's frame tick: hand egui the level the row or the chord asked for, and write it to
        // `config.json` once its own debounce has elapsed (`zoom.rs`).
        if let Some(percent) = self.zoom.tick(ctx, now)
            && let Err(e) = self.session.set_zoom_percent(percent)
        {
            self.notices.post(
                toast::Level::Error,
                format!("could not save the zoom: {}", e.user_message()),
            );
        }
        let dock_moved = dock::persist_pending(ctx, now);
        if dock_moved {
            let snap = self.snapshot();
            self.persist.autosave(&snap, now);
        }
        // Step 14b: the two 14a-backed clocks, on the same frame tick as `Persisted::autosave` —
        // the log panel's event-driven/poll refresh, and the workspace autosave + `✓ Saved` chip.
        crate::panels::action_log::tick(self);
        self.tick_workspaces(now, dock_moved);
        self.tick_group_hover(ctx);
        // The auto-hidden sidebars: whose hot edge the pointer is on, and how far each slide has got.
        // The decision reads copies of the three modes, so the frame's state is not held borrowed while
        // the layer is updated.
        let decision = crate::sidebars::Decision {
            modes: crate::sidebars::Modes::of(&self.model),
            cfg: self.sidebar_cfg,
            tokens: self.tokens,
            menu: self.menu.as_ref().map(|open| open.at),
            locked: self.dialogs.is_open(),
        };
        self.sidebars.tick(ctx, &decision);
    }

    /// The hover flyout's frame tick (`docs/tab-groups-design.md` §7): decide whether a collapsed chip
    /// is being *looked at*, and keep the list alive while the pointer travels from the chip into it.
    ///
    /// Two things make this a state machine rather than one `hovered()` test. The strips report their
    /// chips during the draw, so what is read here is last frame's report — the same hand-over
    /// [`Self::context_request`] uses for the same reason. And once the popup exists it *covers* the
    /// chip, so `Response::hovered` on the chip goes false exactly when the user reaches for a row: the
    /// keep-alive therefore tests the raw pointer against the union of the two rects.
    fn tick_group_hover(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let reported = self.tab_group_reports.drain(..).next();
        if let Some((slot, id, chip)) = reported {
            match &mut self.tab_group_hover {
                // Same chip, newer rect: the strip may have re-laid itself (another tab folded away).
                Some(hover) if hover.slot == slot && hover.id == id => hover.chip = chip,
                other => {
                    *other = Some(TabGroupHover {
                        slot,
                        id,
                        chip,
                        since: now,
                        popup: None,
                        left: None,
                    });
                }
            }
        }
        // A menu, a modal, a tab drag or the switcher panel is a different kind of attention: the
        // flyout steps aside (`docs/tab-switcher-design.md` §5's mutual exclusion).
        if self.menu.is_some()
            || self.dialogs.is_open()
            || self.tab_drag.is_some()
            || self.switcher.is_some()
        {
            self.tab_group_hover = None;
            return;
        }
        let Some(hover) = self.tab_group_hover.as_mut() else {
            return;
        };
        // The group may have been closed, renamed or re-coloured since it was reported: an id that no
        // longer names a group is not a flyout.
        if !self
            .model
            .panes
            .get(&hover.slot)
            .is_some_and(|pane| pane.group(hover.id).is_some_and(|group| group.collapsed))
        {
            self.tab_group_hover = None;
            return;
        }
        let inside = pointer.is_some_and(|at| {
            hover
                .chip
                .union(hover.popup.unwrap_or(hover.chip))
                .expand(self.tokens.group_hover_bridge)
                .contains(at)
        });
        if inside {
            hover.left = None;
        } else if hover.left.is_none() {
            hover.left = Some(now);
        }
        // A pointer that left the window is not "on its way to the list" — it is gone.
        if pointer.is_none() {
            hover.left = Some(now - self.tokens.group_hover_grace);
        }
        if hover
            .left
            .is_some_and(|left| now - left >= self.tokens.group_hover_grace)
        {
            self.tab_group_hover = None;
            return;
        }
        // Nothing repaints an idle shell, so the two timers have to ask for the frames they need: the
        // open delay if the hover has not reached it, the grace if the pointer is on its way out.
        let wait = if inside && now - hover.since < self.tokens.group_hover_open {
            Some(self.tokens.group_hover_open - (now - hover.since))
        } else if !inside {
            hover
                .left
                .map(|left| (self.tokens.group_hover_grace - (now - left)).max(0.0))
        } else {
            None
        };
        if let Some(secs) = wait {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(secs.max(0.01)));
        }
    }

    /// The list a collapsed group flies out (`docs/tab-groups-design.md` §7): one row per member tab,
    /// drawn over the chip in the shell's own menu frame.
    ///
    /// Picking a row shows that tab and **leaves the group folded** — that is the point of the flyout,
    /// and it is why the row is a plain `SelectTab` rather than an unfold plus a select.
    fn show_group_hover(&mut self, ctx: &egui::Context) {
        let Some(hover) = self.tab_group_hover else {
            return;
        };
        if ctx.input(|i| i.time) - hover.since < self.tokens.group_hover_open {
            return;
        }
        let Some(pane) = self.model.panes.get(&hover.slot) else {
            return;
        };
        let shown = pane.active_id();
        let rows: Vec<(TabId, String)> = pane
            .member_ids(hover.id)
            .iter()
            .filter_map(|id| pane.tabs.iter().find(|tab| tab.id == *id))
            .map(|tab| (tab.id, tab.title.clone()))
            .collect();
        if rows.is_empty() {
            return;
        }
        let tokens = self.tokens;
        let mut picked: Option<TabId> = None;
        let area = egui::Area::new(egui::Id::unique(("zenman-group-hover", hover.id)))
            .order(egui::Order::Foreground)
            .movable(false)
            .fixed_pos(hover.chip.left_bottom())
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(tokens.bg_sidebar)
                    .stroke(egui::Stroke::new(1.0, tokens.border))
                    .corner_radius(egui::CornerRadius::same(tokens.menu_corner_radius))
                    .inner_margin(egui::Margin::symmetric(0, tokens.menu_frame_pad_y as i8))
                    .shadow(egui::Shadow {
                        offset: [0, tokens.menu_shadow_offset_y],
                        blur: tokens.menu_shadow_blur,
                        spread: 0,
                        color: tokens.menu_shadow,
                    })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                        ui.set_min_width(hover.chip.width().max(tokens.tab_min_width));
                        egui::ScrollArea::vertical()
                            .max_height(tokens.group_hover_max_height)
                            .show(ui, |ui| {
                                for (id, title) in &rows {
                                    let row =
                                        ui.selectable_label(Some(*id) == shown, title.as_str());
                                    if row.clicked() {
                                        picked = Some(*id);
                                    }
                                }
                            });
                    });
            });
        if let Some(hover) = self.tab_group_hover.as_mut() {
            hover.popup = Some(area.response.rect);
        }
        if let Some(id) = picked {
            self.run_command(
                hover.slot,
                crate::panels::file_pane::PaneCommand::SelectTab {
                    id,
                    kind: crate::state::TabSelKind::Replace,
                },
            );
        }
    }

    /// The hold's progress ring (design §11.1): the arc the reference drew beside the cursor
    /// (`app.js:319-350`'s `ProgressIndicator`), grown amber→green across
    /// [`HOLD_DURATION`](crate::panels::file_pane::HOLD_DURATION) and gone the frame the pane stops
    /// reporting a hold. Legacy's ring is the only reason anybody ever found the gesture, which is
    /// why it is not decoration.
    ///
    /// Painted and never allocated: like [`crate::drag_drop::paint_ghost`] it must not claim a
    /// click from the row under the pointer, so it goes on the foreground layer through
    /// [`egui::Context::layer_painter`], the idiom the auto-hide markers already use
    /// (`sidebars.rs`). It is a polyline because this pinned epaint has **no arc primitive**
    /// (`epaint/src/shapes/`: circle, ellipse, path, rect, text, mesh, bezier).
    fn show_size_ring(&self, ctx: &egui::Context, tokens: &Tokens) {
        /// The arc's segment count: a 40 px circle is ~125 px around, so this is well under one
        /// point per pixel at the reference's own size.
        const SEGMENTS: usize = 96;
        let Some(ring) = &self.size_ring else {
            return;
        };
        let now = ctx.input(|i| i.time);
        // The arc is drawn from the pane's timer — the very reading `Hold::tick` decides the fire
        // from — so the ring can never show a moment the decision does not honour.
        let Some(progress) = self
            .model
            .panes
            .values()
            .find(|pane| {
                pane.hold
                    .armed
                    .as_ref()
                    .is_some_and(|armed| armed.key == ring.key)
            })
            .and_then(|pane| pane.hold.progress(now))
        else {
            return;
        };
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("zenman-size-ring"),
        ));
        // `radius = size / 2 - strokeWidth`, the reference's own arithmetic (`app.js:322`).
        let radius = (tokens.hold_ring_diameter - tokens.hold_ring_stroke) / 2.0;
        let at = ring.at;
        // The track first (legacy's `rgba(255, 255, 255, 0.2)` circle, `loading.css:6`) …
        painter.circle_stroke(
            at,
            radius,
            egui::Stroke::new(tokens.hold_ring_stroke, tokens.hold_ring_track),
        );
        // …then the part of it the hold has earned, lerped towards the finished green.
        let steps = ((progress * SEGMENTS as f32).round() as usize).max(2);
        let points: Vec<egui::Pos2> = (0..=steps)
            .map(|step| {
                // Twelve o'clock, clockwise: the `rotate(-90 …)` the reference puts on its circle.
                let angle = -std::f32::consts::FRAC_PI_2
                    + progress * std::f32::consts::TAU * step as f32 / steps as f32;
                egui::pos2(at.x + angle.cos() * radius, at.y + angle.sin() * radius)
            })
            .collect();
        let colour = tokens
            .hold_ring_start
            .lerp_to_gamma(tokens.hold_ring_done, progress);
        // `Painter::line` takes an `Into<PathStroke>`, which `Stroke` answers — egui does not
        // re-export `PathStroke` at this rev.
        painter.line(points, egui::Stroke::new(tokens.hold_ring_stroke, colour));
    }

    /// Hand every distinct user-icon name the action list **and** the Quick Launch list carry to
    /// [`crate::icons::prime`].
    ///
    /// Runs on the frame after either list changed ([`Self::icons_stale`]), not on every frame: reading
    /// the names costs a config clone, and the engine has no cheaper accessor. Built-in registry names
    /// never reach the engine: a stored name always carries its extension and a registry name never
    /// does, so the two namespaces cannot collide and a built-in is skipped outright. The per-name
    /// guard is `icons::prime`'s own cache — one read per name for the process, hit or miss — which is
    /// also why a repeated name across the two lists needs no dedupe here.
    fn prime_user_icons(&mut self) {
        if !self.icons_stale {
            return;
        }
        // The per-name guard is `icons::prime`'s own cache, so neither loop needs to mind whether
        // the other already asked about the same name.
        for action in self.session.custom_actions() {
            let name = action.icon.trim();
            if name.is_empty() || crate::icons::KNOWN_ICONS.contains(&name) {
                continue;
            }
            crate::icons::prime(&self.session, name);
        }
        // The Quick Launch rows (`docs/quick-launch-plan.md` §4): the same stored-name rule, so a
        // row's `icon` reaches the cache exactly like an action's — and `mark_icons_stale`, which
        // `save_quick_launch` already raises on a changed icon, finally has a pass that reads these
        // rows.
        for entry in self.session.quick_launch() {
            let name = entry.icon.trim();
            if name.is_empty() || crate::icons::KNOWN_ICONS.contains(&name) {
                continue;
            }
            crate::icons::prime(&self.session, name);
        }
        self.icons_stale = false;
    }

    /// The action list changed, so its user-icon names need priming again (see
    /// [`Self::prime_user_icons`]). Called by the verbs that can introduce or remove a stored
    /// icon name — the action editor's save and delete (`dialogs::action_editor`) and
    /// [`Self::save_quick_launch`], which raises it when a Quick Launch row's `icon` changed; a
    /// name whose bytes were *just* installed needs none of this because the caller hands them to
    /// [`crate::icons::remember`] directly and does not wait for a read. Crate-internal: every
    /// caller is in this crate; there is no external reader.
    pub(crate) fn mark_icons_stale(&mut self) {
        self.icons_stale = true;
    }

    /// Re-list the tabs the engine's `DirChanged` events invalidated (plan §4.1/F2: coalesced by
    /// core into one event per directory, coalesced *here* into one reload per tab).
    ///
    /// The queue is drained before the first reload runs, so an event that lands while a reload is in
    /// flight is carried to the next pass instead of doubling up. Nothing here resets scroll or the
    /// selection: the reload replaces the page, the selection is path-keyed (step 8), and only the
    /// rows that genuinely vanished leave it — which is the "quietly" half of plan §4.1's note, and
    /// why every [`ChangeCause`](zenman_core::events::ChangeCause) takes the same path.
    fn reload_stale(&mut self) {
        for id in self.model.take_stale() {
            // A tab closed between the event and this pass simply is not there to reload.
            let Some((slot, ix)) = self.model.tab_index(id) else {
                continue;
            };
            self.list_at_deferred(slot, ix);
        }
    }

    // ---------------------------------------------------------------- Quick Launch (plan §5, §6)

    /// Open the Quick Launch card for a new row (`id` is `None`) or for the stored row with this
    /// `id`, seeded with `entry`. The drawer's `+` and `edit` rows both come here.
    ///
    /// The id is the card's whole address (plan §9): the drawer hands over the row it drew, and
    /// every later write goes to that row wherever the list has put it — after a reorder by the
    /// drag of plan §12, or after a row above it was removed.
    ///
    /// Like [`Self::open_action_editor`](crate::dialogs::action_editor::ZenApp::open_action_editor):
    /// the card is one of the modal stack, so a second one is refused with a toast rather than
    /// replacing the first — and the entry is handed over as it stands, because the id (when there
    /// is one) is the only fact the card cannot read out of a draft.
    pub fn open_quick_launch_editor(&mut self, id: Option<String>, entry: QuickLaunch) {
        let slot = self.model.active_pane;
        let card = QuickLaunchEditor::new(slot, id, entry);
        if !self.open_dialog(Dialog::QuickLaunchEditor(Box::new(card))) {
            self.notices.post(
                toast::Level::Warning,
                "quick launch editor: a dialog is already open",
            );
        }
    }

    /// `Session::add_quick_launch` / `Session::update_quick_launch`, chosen by whether the card
    /// already has a row, and back with the **row's id and the stored row** — the draft as the
    /// engine kept it. `None` when the write was refused, in a toast, with no byte changed.
    ///
    /// The trim is the shell's, not the engine's: the card's own [`stored_form`](crate::dialogs::quick_launch_editor::QuickLaunchEditor::stored_form)
    /// trims for the same reason, and [`ZenConfig::validate`](zenman_core::store::config::ZenConfig::validate)
    /// now refuses a *blank* one outright — a field of spaces is empty to the drawer that has to
    /// draw it and to the launcher that has to run it. Trimming here is also what makes the stored
    /// row the honest answer to hand back — the card adopts it as its `origin`, so the state word
    /// reads *saved* under exactly the words the config holds.
    ///
    /// # Why there is no guard on the write
    ///
    /// Part 1 addressed rows by position, so it needed one: the card is only modal for the
    /// keyboard (the backdrop takes no clicks), the drawer behind it kept answering them, and a
    /// card holding a stale index wrote its draft into whichever row had slid into that slot. The
    /// id *is* the guard. `update_quick_launch(id)` writes the row `id` names or answers
    /// [`CoreError::NotFound`] with no byte changed, so the two failures the index guard existed to
    /// catch — a row removed, a row reordered by plan §12's drag — cannot land on a neighbour: the
    /// row a card was opened on is the row it can overwrite, wherever the list has since put it,
    /// and a row that has left the list is refused in the engine's own words.
    pub fn save_quick_launch(
        &mut self,
        id: Option<&str>,
        draft: QuickLaunch,
    ) -> Option<(String, QuickLaunch)> {
        // The glyph name the row carried before this write, for the staleness check below.
        let before = id
            .and_then(|id| self.session.quick_launch_by_id(id))
            .map(|row| row.icon)
            .unwrap_or_default();
        let entry = QuickLaunch {
            // The address is not the draft's to invent. A create has none yet — `id: None` *is* that
            // fact — and `add_quick_launch` mints one and answers with it; an update takes it from
            // the argument, which is what the engine writes into the row (the draft's own id is
            // content the user typed, not an authority — plan §9). Nothing reads this field back as
            // an address, and no path here can hand the shell a `Quick("")` key: an id that never
            // got minted is a write that never happened, which is the `Err` arm below.
            id: id.map_or_else(String::new, ToString::to_string),
            name: draft.name.trim().to_string(),
            path: draft.path.trim().to_string(),
            icon: draft.icon,
        };
        let written = match id {
            // `add` answers with the id it stored (plan §9), which is the card's new address. There
            // is nothing to read back out of the list and nothing to default to: an id the engine
            // did not hand over is a row nobody can address, and the `Err` arm below is where a
            // failed write belongs.
            None => self.session.add_quick_launch(entry.clone()),
            Some(id) => self
                .session
                .update_quick_launch(id, entry.clone())
                .map(|()| id.to_string()),
        };
        match written {
            Ok(written) => {
                self.invalidate_filesystem_caches();
                if before != entry.icon.as_str() {
                    // The same invalidation `save_action` posts: a name that has never been read
                    // needs a prime before anything can paint it, and `prime_user_icons` now walks
                    // these rows, so the flag lands on the next frame's logic pass.
                    self.mark_icons_stale();
                }
                // A row the user just saved is a row they want to *see*: unfold the section, for
                // the same reason the `+` does (a save into a folded section used to toast
                // “saved” while drawing nothing).
                self.model
                    .left_sections
                    .set_folded(DrawerSection::QuickLaunch, false);
                let stored = self.session.quick_launch_by_id(&written).unwrap_or(entry);
                self.notices.post(
                    toast::Level::Success,
                    format!(
                        "quick launch saved ({total} total)",
                        total = self.session.quick_launch().len()
                    ),
                );
                Some((written, stored))
            }
            Err(e) => {
                self.toast_error("quick launch", e);
                None
            }
        }
    }

    /// Run the program the Quick Launch row with this `id` names (`docs/quick-launch-plan.md` §4) —
    /// the row click's answer, the launch sibling of [`Self::run_launch`]'s selection verb.
    ///
    /// The stored text is resolved by [`Session::resolve_program`] — the engine's one answer for
    /// "which program does this row mean" (plan §11): an absolute path as given, a `~`-prefixed one
    /// against the home directory, and a **bare name** looked up on `PATH`. What it refuses is a
    /// value with a separator that is neither of those (`bin/x`, `../x`), which the row can only
    /// have got by a hand-edit: guessing a directory for it would run a different program than the
    /// one the row shows, so the refusal is toasted with the engine's own words instead.
    ///
    /// The launch is `Session::launch(_, false)` — detached, `cwd` = the program's parent. A
    /// path the launcher refused *before spawning* gets one more chance through
    /// `Session::open_paths`, the desktop opener: [`launch::classify`](zenman_core::ops::launch::classify)
    /// is one `stat` plus one magic read and refuses, correctly for its own question, both a
    /// `.desktop` file and a program without the exec bit — and those are exactly the two shapes
    /// the desktop *does* know how to start. A directory is refused the same way, and the opener
    /// answers it with `navigated`: the row then shows its folder, the way `run_open` acts on a
    /// directory in a selection. A refusal the fallback does not take is toasted with the
    /// launcher's own [`CoreError::detail`] (the phrasing `run_launch` uses for the same reason:
    /// the typed error is the only thing that says *why*).
    ///
    /// [`Session::resolve_program`]: zenman_core::session::Session::resolve_program
    pub fn run_quick_launch(&mut self, id: &str) {
        // An id the drawer did not just draw is a caller bug, not user input — said, not panicked
        // on, because a stale frame must not take the shell down. It is also the ordinary answer
        // when the row was removed from under a click that was already on its way.
        let Some(entry) = self.session.quick_launch_by_id(id) else {
            self.notices
                .post(toast::Level::Error, format!("quick launch: no row {id}"));
            return;
        };
        let path = entry.path.clone();
        // The engine's rule, not the shell's: absolute / `~` / bare-on-PATH, and a typed refusal
        // for everything else.
        let abs = match self.session.resolve_program(&path) {
            Ok(abs) => abs,
            Err(e) => {
                // The refusal's own words already name the reason (`Invalid path: …`), which is what
                // the user needs to fix the row. One arm of them is a lie for this feature:
                // `CoreError::NotFound`'s Display is Go's "Path not found: {}", and the row that got
                // that answer named **no path** — it named a program, and the `PATH` walk came back
                // empty. "Path not found: firefox" invites the user to go and look at a file; a row
                // whose whole content is a name is answered in the words the row itself used.
                let name = path.trim();
                let named_a_program = matches!(e, CoreError::NotFound { .. })
                    && !name.contains(std::path::is_separator);
                let why = if named_a_program {
                    format!("no program named {name} on PATH")
                } else {
                    e.detail()
                };
                self.notices
                    .post(toast::Level::Error, format!("quick launch: {why}"));
                return;
            }
        };
        match self.session.launch(&[abs], false) {
            Ok(report) => {
                // Success is silent, like `run_launch`'s. A failed path falls back **only when the
                // launcher refused it before spawning anything** — `CoreError::Unsupported`, the
                // answer `build` gives for a `classify` `NotRunnable` (directory, `.desktop`, no
                // exec bit). A failure of a request that *ran* must never reach the opener: on a
                // host without `setsid` the request is the program itself and `exec_program` waits
                // for it (`platform::linux` only nulls the pipes, not the wait), so a program that
                // exited non-zero *after running* lands here as `Shell`, and handing the same path
                // to `open_paths` would start a second instance of it.
                for (path, e) in &report.failed {
                    if !matches!(**e, CoreError::Unsupported { .. }) {
                        self.notices.post(
                            toast::Level::Error,
                            format!("quick launch {}: {}", path.as_path().display(), e.detail()),
                        );
                        continue;
                    }
                    let opened = self.session.open_paths(std::slice::from_ref(path));
                    match opened {
                        // The opener's own routing: a directory is *reported*, never opened —
                        // `run_open` navigates the asking pane for it (`ops::open`'s contract:
                        // only the caller knows which pane asked), and a Quick Launch row is
                        // asked by the active one. Until this arm existed the row simply did
                        // nothing at all.
                        Ok(opened) => {
                            if let Some(dir) = opened.navigated.first() {
                                let slot = self.model.active_pane;
                                self.navigate_shown(slot, FsPath::from_abs(dir.clone()));
                            }
                            if !opened.failed.is_empty() {
                                // Both verbs refused: the launcher's `detail` is the truer words.
                                self.notices.post(
                                    toast::Level::Error,
                                    format!(
                                        "quick launch {}: {}",
                                        path.as_path().display(),
                                        e.detail()
                                    ),
                                );
                            }
                        }
                        // The whole batch refused — the row really did not start.
                        Err(_) => self.notices.post(
                            toast::Level::Error,
                            format!("quick launch {}: {}", path.as_path().display(), e.detail()),
                        ),
                    }
                }
            }
            Err(e) => self.toast_error("quick launch", e),
        }
    }

    // ------------------------------------------------------------------- the file/folder picker (3a)

    /// Open the file/folder picker for `owner` (see [`PickOwner`]), over `initial` (the active
    /// pane's folder when the caller has no better idea), aimed at `target`.
    ///
    /// The picker is **not** a [`Dialog`]: `Dialogs::open` holds one card and refuses a second, and the
    /// point of this card is that it opens over the action editor's Icon popup without touching the
    /// draft in it (`dialogs::file_picker`'s module doc).
    ///
    /// `owner` says who the answer belongs to: `None` means the code calling this takes it back with
    /// [`Self::take_pending_pick`] on its next pass, and a [`PickOwner`] means the shell runs that
    /// surface's verb for it (`Self::deliver_picks`, which is how a dialog card — which has no pass
    /// of its own — gets an answer at all).
    pub fn open_file_picker(
        &mut self,
        owner: Option<PickOwner>,
        target: crate::widgets::file_browser::PickerTarget,
        initial: Option<zenman_core::path::FsPath>,
    ) {
        let start = initial.or_else(|| {
            let slot = self.model.active_pane;
            self.shown_tab(slot).map(|tab| tab.path.clone())
        });
        let mut picker = crate::dialogs::file_picker::FilePicker::open(target, start);
        picker
            .body_mut()
            .set_places(self.session.places().favourites);
        // …and the recents ring, loaded at startup with the rest of the persisted shell state and
        // handed to the body as a snapshot, exactly like the favourites
        // (`.scratch/PLAN_file-picker.md` step 3).
        picker.body_mut().set_recents(self.persist.recents());
        // An answer the last opening's owner never came back for is not this opening's answer — and
        // neither is that opening's owner.
        self.pending_pick = None;
        self.pick_owner = owner;
        self.file_picker = Some(picker);
    }

    /// The picker's answer, for the owner it was addressed to. `None` in [`Self::open_file_picker`]
    /// means the caller is that owner and takes it here; a pick opened for a [`PickOwner`] never
    /// reaches a caller — the shell consumed it in `Self::deliver_picks` on the frame the card
    /// answered, which is why an `ActionIcon` answer reads `None` from here.
    pub fn take_pending_pick(&mut self) -> Option<crate::dialogs::file_picker::Picked> {
        self.pending_pick.take()
    }

    /// Run the verb the open pick was asked for, on the pass that drew the card
    /// ([`Self::show_file_picker`], i.e. right here in [`Self::ui`] — a dialog has no pass of its
    /// own, so the shell answers for it). A pick whose owner is `None` is left in
    /// [`Self::pending_pick`] for that owner, and an owner whose card closed while the picker was up
    /// owes nothing: its answer is dropped, and no copy is made for nobody.
    fn deliver_picks(&mut self, ctx: &egui::Context) {
        // The owner is only owed an answer while there is something to answer: a card that went away
        // without one (`escape_first` takes the picker out whole, never through
        // `show_file_picker`) is the pick's end, not a debt.
        if self.file_picker.is_none() && self.pending_pick.is_none() {
            self.pick_owner = None;
        }
        let Some(owner) = self.pick_owner else {
            return;
        };
        let Some(picked) = self.take_pending_pick() else {
            return;
        };
        self.pick_owner = None;
        // The card the answer belongs to has to be there to receive it — decided **before** the
        // engine is asked for a copy, so a pick whose card closed mid-flight copies nothing.
        if !self.pick_card_is_open(owner) {
            return;
        }
        let delivered = match owner {
            // Both icon owners take the same verb — copy, remember, keep the stored name — and
            // differ only in whose draft the name lands in.
            PickOwner::ActionIcon | PickOwner::QuickLaunchIcon => self
                .install_picked_icon(&picked, owner)
                .is_some_and(|name| self.write_picked_icon(owner, &name)),
            // The path owner copies nothing: the config field is a plain path string, so the pick
            // is the answer (`docs/quick-launch-plan.md` §6).
            PickOwner::QuickLaunchPath => self.write_picked_path(&picked),
        };
        if delivered {
            // The card was drawn **before** the answer existed this frame, so its preview is one
            // frame stale; without this it waits for the next event to show the new glyph.
            ctx.request_repaint();
        }
    }

    /// Is the card `owner` asked for still the one on screen? The two icon owners want their own
    /// card in particular: a name written into the wrong draft is a defect no test would catch,
    /// and a copy made for a card that closed is IO for nobody.
    fn pick_card_is_open(&self, owner: PickOwner) -> bool {
        match owner {
            PickOwner::ActionIcon => matches!(self.dialogs.active(), Some(Dialog::ActionEditor(_))),
            PickOwner::QuickLaunchPath | PickOwner::QuickLaunchIcon => {
                matches!(self.dialogs.active(), Some(Dialog::QuickLaunchEditor(_)))
            }
        }
    }

    /// The Icon `Browse…` answer: hand the picked file to the engine's icon store and put its bytes
    /// in the paint cache, answering with the **stored name** the engine returned — which each
    /// owner then writes where it belongs ([`Self::write_picked_icon`]). `None` when the store
    /// refused, which is already a toast in the owner's own words.
    ///
    /// This is **not a save** — the user still presses Save, and the pick only makes the preview (and
    /// so the menu, or the drawer, after a save) draw the glyph. None of it lifts the card out of
    /// [`Dialogs`], which is the one thing the placement exists to avoid (`dialogs::mod`'s `put` is
    /// a silent no-op while a card is up).
    fn install_picked_icon(
        &mut self,
        picked: &crate::dialogs::file_picker::Picked,
        owner: PickOwner,
    ) -> Option<String> {
        let label = owner.label();
        let Some(host) = Self::picked_host_path(picked) else {
            self.notices.post(
                toast::Level::Error,
                format!(
                    "{label}: {}",
                    CoreError::Unsupported {
                        what: "icon source"
                    }
                    .user_message()
                ),
            );
            return None;
        };
        let name = match self.session.install_icon(host.as_path()) {
            Ok(name) => name,
            Err(e) => {
                self.toast_error(label, e);
                return None;
            }
        };
        match self.session.read_icon(&name) {
            Ok(bytes) => crate::icons::remember(&name, bytes),
            // Copied but unreadable is a bug-level surprise, not a user error: say so, and still
            // take the name (the glyph falls back until a later read succeeds).
            Err(e) => self.toast_error(label, e),
        }
        Some(name)
    }

    /// Write the stored icon name into the open card's `draft.icon`. `true` when a draft moved.
    fn write_picked_icon(&mut self, owner: PickOwner, name: &str) -> bool {
        match self.dialogs.active_mut() {
            Some(Dialog::ActionEditor(editor)) if owner == PickOwner::ActionIcon => {
                editor.draft.icon = name.to_string();
                true
            }
            Some(Dialog::QuickLaunchEditor(card)) if owner == PickOwner::QuickLaunchIcon => {
                card.draft.icon = name.to_string();
                true
            }
            // The card went away between the guard and the write — the answer is dropped, and the
            // copy the engine already made costs a stored file and no draft.
            _ => false,
        }
    }

    /// The Path `Browse…` answer: the picked file's own path, as the string the config keeps (like
    /// [`Bookmark::path`](zenman_core::store::config::Bookmark::path)), in the open card's
    /// `draft.path`. `true` when the draft moved; an archive member is refused, the same answer the
    /// icon owners get, because a member has no path to run from.
    fn write_picked_path(&mut self, picked: &crate::dialogs::file_picker::Picked) -> bool {
        let Some(host) = Self::picked_host_path(picked) else {
            self.notices.post(
                toast::Level::Error,
                format!(
                    "{}: {}",
                    PickOwner::QuickLaunchPath.label(),
                    CoreError::Unsupported {
                        what: "program path"
                    }
                    .user_message()
                ),
            );
            return false;
        };
        if let Some(Dialog::QuickLaunchEditor(card)) = self.dialogs.active_mut() {
            card.draft.path = host.as_path().display().to_string();
            return true;
        }
        false
    }

    /// A pick's path as the file on disk the engine can read, `None` when it is not one. An archive
    /// member has no host path of its own — [`FsPath::host_abs`] answers its *container* — and the
    /// picker mutes archive rows, so reaching here with one would be a bug; it is refused, not
    /// unwrapped.
    fn picked_host_path(
        picked: &crate::dialogs::file_picker::Picked,
    ) -> Option<zenman_core::path::AbsPath> {
        if picked.path.store.is_archive() {
            return None;
        }
        picked.path.host_abs()
    }

    /// Write one path into the recents ring. The shell is the ring's only writer — the same
    /// one-way door as the star's (`add_favourite_path`): the body reports outcomes, the shell
    /// acts on them (plan §4.1). An **archive** path records nothing: the picker opened over a
    /// pane inside an archive can aim `dir()` at the store, and an archive member is not a place
    /// the user can pick in again — the same `is_archive` guard the `Browse…` answer runs through
    /// in [`Self::picked_host_path`]. The write itself is coalesced — the in-memory ring is
    /// immediate, the file waits for [`Self::flush_recents`] (see
    /// [`crate::persist::Persisted::record_recent`]).
    fn record_recent(&mut self, kind: crate::persist::RecentKind, path: &FsPath) {
        if path.store.is_archive() {
            return;
        }
        self.persist.record_recent(kind, &path.to_string());
    }

    /// One coalesced write of the recents the open card recorded, on the frame the card goes away
    /// ([`Self::show_file_picker`]'s drop, the <kbd>Escape</kbd> door, and the window-close flush
    /// in `apps/zenman`). Per-record flushes were a settings read plus two atomic writes on the
    /// UI thread *per navigation*; the ring only grows while the card is open, so the card's
    /// last frame is the end of the burst. A failed write leaves the store dirty: the
    /// [`crate::persist::Persisted::autosave`] tick and the close-time flush both retry it, so
    /// the refusal costs a convenience, not an answer, and gets no toast.
    fn flush_recents(&mut self) {
        let _ = self.persist.flush();
    }

    /// Draw the picker, and turn what it produced into shell state: the bookmark writes it asked
    /// for (the store stays the shell's), the recents the listings and answers earned (same door:
    /// [`Self::record_recent`]), the answer it owes, and the snapshot the sidebar's own rows read
    /// from next frame.
    fn show_file_picker(&mut self, ui: &mut egui::Ui) {
        let Some(mut picker) = self.file_picker.take() else {
            return;
        };
        // The dim is decided **at draw time**, not at open: the card underneath can close on any
        // frame, and a `backdrop` decided once would leave the picker undimmed forever after
        // (`file_picker`'s module doc: the shell already dims when a dialog is up — two dims is
        // one too many, and no dim is one too few).
        picker.set_backdrop(!self.dialogs.is_open());
        let exit = {
            let ctx = crate::widgets::file_browser::BrowserCtx {
                dirs: self.session.dirs(),
                tokens: &self.tokens,
            };
            picker.show(ui, &ctx)
        };
        for write in picker.take_writes() {
            // The star is the only verb the picker can ask for, and the only writer is the shell's
            // own (`add_favourite_path` dedupes, persists and toasts).
            let path = write.path.to_string();
            if write.on {
                self.add_favourite_path(&path);
            } else {
                self.remove_favourite_path(&path);
            }
            // The star's own lit state comes from the snapshot, so it is re-read **here and only
            // here** — a change, not a frame (the pattern `prime_user_icons` sets).
            picker
                .body_mut()
                .set_places(self.session.places().favourites);
        }
        let open = matches!(exit, crate::dialogs::file_picker::PickerExit::Open);
        if let crate::dialogs::file_picker::PickerExit::Picked(picked) = exit {
            // A `Files`/`Save` answer is a *file* in the ring; a `Folder` answer is the folder the
            // listing already recorded when it landed (the write is the shell's, the body only
            // reports outcomes). A `Save` answer is `dir().join(name)` and the bar can be showing
            // a folder the engine never listed — the card's very first read refused — so the file
            // is only earned when the folder holding it was (`dir_listed`).
            if matches!(
                picker.target(),
                crate::widgets::file_browser::PickerTarget::Files { .. }
                    | crate::widgets::file_browser::PickerTarget::Save { .. }
            ) && picker.body().dir_listed()
            {
                self.record_recent(crate::persist::RecentKind::File, &picked.path);
            }
            self.pending_pick = Some(picked);
        }
        // The listing observable: a folder the body read this frame is a folder the user walked
        // into (or was dropped in). A refusal never sets it, so a bad address cannot become a
        // recent. Collected *before* the snapshot is pushed back, so the section the user just
        // changed shows the new row on the very next frame.
        if let Some(dir) = picker.body_mut().take_listed() {
            self.record_recent(crate::persist::RecentKind::Folder, &dir);
            picker.body_mut().set_recents(self.persist.recents());
        }
        if open {
            self.file_picker = Some(picker);
        } else {
            // The card is gone: this is the frame the coalesced recents write belongs to
            // ([`Self::flush_recents`]).
            self.flush_recents();
            if self.pending_pick.is_none() {
                // A card that went away with no answer — Cancel, the ✕, <kbd>Escape</kbd>, a click
                // outside — leaves its owner nothing to deliver to (`deliver_picks` runs after
                // this, on the same frame, so an answer still carries its owner into the
                // delivery).
                self.pick_owner = None;
            }
        }
    }

    /// The values the persist layer mirrors (see [`crate::persist::ShellSnapshot`]).
    #[must_use]
    pub fn snapshot(&self) -> crate::persist::ShellSnapshot {
        crate::persist::ShellSnapshot {
            layout: self.model.layout,
            theme: self.theme,
            left_drawer: self.model.left_drawer.mode,
            right_drawer: self.model.right_drawer.mode,
            log_panel: self.model.log_panel.mode,
            left_sections: self.model.left_sections,
            dock: dock::snapshot(&self.dock).ok().map(|v| v.to_string()),
        }
    }

    /// Per-frame drawing: the panes and their chrome, the drawers, the dock, the toasts.
    pub fn ui(&mut self, ui: &mut Ui) {
        // The frame's two views of the queue, built **once**: the four panes and the status bar read
        // one projection each rather than asking the engine every row and every frame (`ClipView`).
        self.refresh_clip();
        let tokens = self.tokens;
        // The hold's ring is a mailbox, not a state: the pane refills it during the dock draw if a
        // press is still being held, and anything left over from the frame that stopped reporting
        // must not be painted again here.
        self.size_ring = None;
        self.open_requested_menu();
        // The docked bars hold their width out of the frame, in the frame's own walk order: the log
        // panel is the outermost of the two right-edge bars. An auto-hidden bar is *not* a panel here —
        // it holds no space and is drawn over the dock after (`sidebars.rs`).
        let modes = crate::sidebars::Modes::of(&self.model);
        if modes.get(Sidebar::History).is_docked() {
            Panel::right(Sidebar::History.panel_name())
                .exact_size(Sidebar::History.width(&tokens))
                .resizable(false)
                .show(ui, |ui| {
                    self.action_log_placeholder(ui);
                });
        }
        if modes.get(Sidebar::Actions).is_docked() {
            Panel::right(Sidebar::Actions.panel_name())
                .exact_size(Sidebar::Actions.width(&tokens))
                .resizable(false)
                .show(ui, |ui| {
                    self.right_drawer(ui);
                });
        }
        if modes.get(Sidebar::Places).is_docked() {
            Panel::left(Sidebar::Places.panel_name())
                .exact_size(Sidebar::Places.width(&tokens))
                .resizable(false)
                .show(ui, |ui| {
                    self.left_drawer(ui);
                });
        }
        Panel::bottom("zenman-status")
            .exact_size(tokens.status_height)
            .show(ui, |ui| {
                self.status_bar(ui);
            });
        // The dock fills the frame: `CentralPanel::default()`'s own 8 px margin is dead space
        // around a grid that already strokes its own panes.
        CentralPanel::default()
            .frame(egui::Frame::new().fill(tokens.bg_main))
            .show(ui, |ui| {
                crate::dock_content::show(self, ui);
            });
        // The pane commands ran inside the dock draw above: a `CopyLinkTarget`'s text is written here, the same frame the click landed in — `Harness::output` reads this frame only, so a frame of delay would be a frame of lost clipboard.
        self.flush_pending_copy(ui.ctx());
        // The auto-hidden bars, over the dock they float on: first the markers that say where the ones
        // still tucked away are, then the bars that are out or sliding. Both are on `Order::Middle`,
        // which is under the menus, tooltips and toasts the calls below put on `Order::Foreground`.
        self.sidebars.paint_markers(ui.ctx(), tokens);
        self.show_sidebar_floats(ui.ctx(), tokens);
        self.notices.show(ui.ctx(), &self.tokens);
        // **Last**, on the foreground layer: in this egui fork the last-allocated overlapping rect
        // wins hover and click (plan §9.2 step 8), so the menu is drawn after every panel, the dock
        // and the toast stack, and nothing can steal its rows.
        // The extraction panels, on the foreground layer but **modeless** (see `dialogs/extract`'s
        // module doc): a modal would block the pane the extraction repopulates.
        crate::dialogs::extract::show(self, ui, &tokens);
        // The transfer panels, same corner of the foreground layer as the extracts own of theirs:
        // modeless, and drawn where a modal cannot take them out.
        crate::panels::transfer::show(self, ui, &tokens);
        self.draw_menu(ui.ctx());
        // Above the menu: the flyout is what the pointer is reaching for, and a hover that opened a
        // menu would have had it stepped aside for anyway (`tick_group_hover`).
        self.show_group_hover(ui.ctx());
        // Above the flyout, below the modals: the switcher panel (`docs/tab-switcher-design.md` §5).
        // In this egui fork the last-allocated overlapping rect wins the pointer (plan §9.2 step 8),
        // so it is drawn after everything it must not lose a click to — and before the modal, which
        // is the only thing that may answer a key anyway (`handle_keys` has already stood down).
        self.show_switcher(ui.ctx());
        // Above the switcher: the hold's progress ring, the one piece of feedback the reference
        // gave the gesture (`app.js:93-164` drew it on every hold), paint-only like the drag ghost.
        self.show_size_ring(ui.ctx(), &tokens);
        // The picker answers <kbd>Escape</kbd> **before** the card underneath it gets a look in:
        // `keymap::consume_key` deletes the event, so whoever reads first owns the dismissal, and the
        // topmost card is the one the user is pointing at (`escape_first`, and `quick_find`'s menu
        // refusal by the same rule). Without this, step 4's Icon `Browse…` would cost the user the
        // action draft under the picker. The door drops the card whole — never through
        // `show_file_picker` — so it is the *other* frame the coalesced recents write owes.
        let picker_was_open = self.file_picker.is_some();
        crate::dialogs::file_picker::escape_first(&mut self.file_picker, ui);
        if picker_was_open && self.file_picker.is_none() {
            self.flush_recents();
        }
        // …and the same first-refusal rule for <kbd>Enter</kbd>, told to the card **before** it
        // draws: while the picker is up, the keystroke belongs to the picker (its bar and its rows
        // read the key later in this same frame), and a card that ate it would save the action
        // underneath a half-typed path.
        if let Some(Dialog::ActionEditor(editor)) = self.dialogs.active_mut() {
            editor.set_keys_muted(self.file_picker.is_some());
        }
        if let Some(Dialog::QuickLaunchEditor(card)) = self.dialogs.active_mut() {
            card.set_keys_muted(self.file_picker.is_some());
        }
        // **Last**, above the menu: a modal is the only thing on screen that may answer a key, and
        // `handle_keys` has already stood down for it. Its answers run here, after the draw, exactly
        // like the pane commands — a dialog never touches the engine itself.
        let answers = self.dialogs.show(ui, &self.tokens);
        for answer in answers {
            self.answer(answer);
        }
        // The picker, **after** the dialog card and on the same foreground layer: `Dialogs` holds one
        // card and refuses a second, so this is the only placement that lets it open over an open card
        // and still win the pointer (last-allocated overlapping rect, `menus/mod.rs`).
        self.show_file_picker(ui);
        // …and the answer it produced, run as the verb of whoever asked for it. Same frame, right
        // after the card drew: a dialog has no pass of its own to check a mailbox on.
        self.deliver_picks(ui.ctx());
        // The manager's non-closing requests (Rebuild / Apply / the watch toggle) run here, after the
        // draw, exactly like the answers — a dialog still never calls the engine itself.
        crate::dialogs::search_manager::drain(self, ui.ctx());
        // …and the quick-find footer's (`Copy Found`, `Cut Found`, `Copy Path`, `Copy Name`), which
        // need `ctx` for the *text* clipboard and a dialog that must stay open.
        crate::dialogs::quick_find::drain(self, ui.ctx());
        // …and the action editor's Save / Test run / Move / Delete, which must not cost the user the
        // card they are typing in.
        crate::dialogs::action_editor::drain(self, ui.ctx());
        // …and the Quick Launch card's Save and the two `Browse…` picks, by the same rule: the row
        // index the engine mints has to come back to the card that asked for it.
        crate::dialogs::quick_launch_editor::drain(self, ui.ctx());
        // The drag ghost, on the foreground layer, paint-only: it must never claim a click from the row
        // under the pointer (`drag_drop::paint_ghost`).
        if let Some(payload) = self.drag.clone()
            && let Some(at) = ui.ctx().pointer_hover_pos()
        {
            crate::drag_drop::paint_ghost(ui, &self.tokens, &payload, at);
        }
        // The button came up: whatever did not claim the release this frame never will. The targets ran
        // first (they `take` the payload), so this is the "dropped on nothing" case.
        if ui.ctx().input(|i| i.pointer.any_released()) {
            self.drag = None;
            // The drawer row's drag, by the same rule and in the same frame — and for the same
            // reason it is *here* and not in `logic`: the panel answers the release while it draws,
            // and `logic` runs before the draw, so a `logic`-pass clear would let go of the row one
            // step before the drawer got to name the gap it was dropped in. Anything still carried
            // at the end of the frame was released where no row is — over the pane, over a section
            // folded away mid-drag, in a drawer that auto-hid itself — and a drag nobody answered is
            // a cancelled one: the order is untouched, and the muted row and the bar go away.
            self.row_drag = None;
        }
    }

    /// The rows the **cut** clipboard queues, as the shared set the panes dim from (see
    /// [`Self::cut_clip`] and [`PaneModel::cut`](panels::file_pane::PaneModel::cut)). `None` when
    /// nothing is queued, or when the queue is a *copy* — a copy dims nothing.
    #[must_use]
    pub fn cut_clip(&self) -> Option<Arc<HashSet<AbsPath>>> {
        self.clip.cut.clone()
    }

    /// The session clipboard as the status bar's second indicator (Go's amber `✂ N items in action`),
    /// or `None` when nothing is queued. The queue is the *session's*, so it is reported whatever the
    /// active tab shows: after a Cut Inside the rows are not even in the listing, and the indicator is
    /// the only trace left.
    #[must_use]
    pub fn clip_status(&self) -> Option<panels::status_bar::ClipStatus> {
        self.clip.brief.clone()
    }

    /// This frame's two views of the engine's queue: the set of paths a **cut** moves, and the
    /// status bar's indicator. Go keyed its `.cut-state` class by path (`file-list.js:437-449`) and so
    /// does the set; the queue is the session's, so it names rows the active pane may not even show.
    ///
    /// Rebuilt only when the queue *changed*, compared field by field against the queue last seen (not
    /// guessed from its length, which a same-sized re-selection would fool), because a frame asks this
    /// question four times over: an unchanged frame then reads the engine through
    /// [`Session::clipboard_with`](zenman_core::session::Session::clipboard_with) and allocates
    /// nothing, where a 500-row queue would otherwise cost 500 path and 500 name clones, per frame.
    fn refresh_clip(&mut self) {
        let unchanged = self
            .session
            .clipboard_with(|clip| self.clip.source.as_ref() == Some(clip))
            .unwrap_or(self.clip.source.is_none());
        if unchanged {
            return;
        }
        // Rebuilt from a borrow: whatever the queue's size, a frame needs a set of paths and ten rows.
        let next = self.session.clipboard_with(|clip| {
            if clip.is_empty() {
                // Remembered, and projected as nothing: an empty queue still *exists*, and forgetting
                // it would ask this question again on every following frame.
                return ClipView {
                    source: Some(clip.clone()),
                    cut: None,
                    brief: None,
                };
            }
            let brief = panels::status_bar::ClipStatus {
                op: clip.op.as_str(),
                // The glyph says which of the two it is: Go swapped the scissors for the clipboard
                // (`file-list.js:437-449`) and so here.
                icon: match clip.op {
                    ClipOp::Copy => "copy",
                    ClipOp::Cut => "cut",
                },
                total: clip.items.len(),
                items: clip
                    .items
                    .iter()
                    .take(panels::status_bar::DISPLAY_CAP)
                    .map(|item| panels::status_bar::StatusItem {
                        name: item.display.clone(),
                        is_dir: item.is_dir,
                        // The same rule the listing row's size cell keeps (`entry_row::size_cell`,
                        // [`RowOrder::selected_items`]): a folder's `st_size` is its inode's record, not
                        // its content, so the queue's list shows the placeholder rather than a number
                        // the row two inches above it refuses to print.
                        size: if item.is_dir {
                            None
                        } else {
                            Some(item.size).flatten()
                        },
                    })
                    .collect(),
            };
            // A copy is not a move: its rows keep their full colour because the source survives the
            // paste, so only a cut builds the set. A cut queue is host-only by rule (core refuses
            // `Cut` of a member with `VfsReadOnly`), so mapping to host paths loses nothing; a
            // hypothetical member is skipped rather than dimming its container's rows.
            let cut = (clip.op == ClipOp::Cut).then(|| {
                Arc::new(
                    clip.items
                        .iter()
                        .filter_map(|i| i.path.host_abs())
                        .collect(),
                )
            });
            ClipView {
                source: Some(clip.clone()),
                cut,
                brief: Some(brief),
            }
        });
        self.clip = next.unwrap_or_default();
    }

    /// The 30 px status bar (plan §5.8 `status_bar.rs`), fed by the active pane's tab.
    fn status_bar(&mut self, ui: &mut Ui) {
        let tokens = self.tokens;
        let slot = self.model.active_pane;
        let items = self
            .model
            .panes
            .get(&slot)
            .and_then(|p| p.active_tab())
            .map(|tab| {
                let order = panels::file_pane::RowOrder::build(tab);
                // Only the head of the list, and only up to the popup's own cap: the bar prints a
                // count from the selection and ten names from the rows, never one name per selected
                // row (`Ctrl+A` on a 450-row listing would otherwise clone 450 names a frame).
                order.selected_items(&tab.sel, tab, panels::status_bar::DISPLAY_CAP)
            })
            .unwrap_or_default();
        let (selected, rows, error) = self
            .model
            .panes
            .get(&slot)
            .and_then(|p| p.active_tab())
            .map(|tab| {
                (
                    tab.sel.clone(),
                    tab.entries.entries.len(),
                    tab.error.as_ref().map(|e| e.user_message()),
                )
            })
            .unwrap_or_default();
        // The live job, if any. Its own words and its own fraction — never a placeholder `0 of 0`,
        // which is what this line used to print (plan §9.2 step-8 row, rough edge 5).
        let live = self.jobs.foreground.iter().find(|job| job.live);
        // A live **paste** gets the byte/item readout the variant was born for and never built
        // (Transfer Center M0): the bytes pair when the walk can prove a byte total, the file pair
        // meanwhile — which is all of M0, whose totals land as counts.
        let paste = self
            .jobs
            .foreground
            .iter()
            .find(|job| job.live && job.kind == JobKind::Paste);
        let info = match error {
            Some(text) => panels::status_bar::StatusInfo::Error(text),
            None => match paste {
                Some(job) if job.bytes_total.is_some() => panels::status_bar::StatusInfo::Copying {
                    done: job.bytes_done,
                    total: job.bytes_total,
                    items: false,
                },
                Some(job) => panels::status_bar::StatusInfo::Copying {
                    done: job.files_done,
                    total: job.files_total,
                    items: true,
                },
                None => match live {
                    Some(job) if !job.spinner => panels::status_bar::StatusInfo::Running {
                        label: job.label.clone(),
                        frac: Some(job.frac),
                    },
                    Some(job) => panels::status_bar::StatusInfo::Running {
                        label: job.label.clone(),
                        frac: None,
                    },
                    None => panels::status_bar::StatusInfo::Count(rows),
                },
            },
        };
        let model = panels::status_bar::StatusModel {
            // The count comes from the selection, not from `items`: the bar's list is a head, and the
            // number it prints and the number its popup titles are the whole of it.
            selected: selected.len(),
            items,
            clip: self.clip_status(),
            info,
            jobs: &self.jobs.foreground,
            panes: self.model.panes.len(),
            note: self.boot_lines.first().cloned(),
            // The tab row reports the workspace *name*; the write that follows a navigation is told
            // here, on the frame clock the autosave itself runs on.
            saved: self.workspaces.chip_shows(self.last_frame),
        };
        panels::status_bar::show(ui, &model, &tokens);
    }

    /// The right drawer: Go's Custom Actions manager (`index.html:425-487`), step 15b.
    fn right_drawer(&mut self, ui: &mut Ui) {
        crate::panels::side_panel::show_right(self, ui);
    }

    /// The left drawer: places, favourites, mounted drives (step 15b; defects D8/D9).
    fn left_drawer(&mut self, ui: &mut Ui) {
        crate::panels::side_panel::show_left(self, ui);
    }

    /// The action-log slide-in (step 14 owns the content; the panel and its toggle are step 7's so
    /// "drawers visible" is testable now).
    fn action_log_placeholder(&mut self, ui: &mut Ui) {
        crate::panels::action_log::show(self, ui);
    }

    /// The status line: what a user glances at — jobs, panes, engine step.
    #[must_use]
    pub fn status_line(&self) -> String {
        let live = self.jobs.live_count();
        let jobs = if live == 0 {
            "idle".to_string()
        } else {
            format!("{live} job(s)")
        };
        format!(
            "zenman step {} · {} pane(s) · {jobs}",
            SHELL_STEP,
            self.model.panes.len()
        )
    }

    /// Go's `setSplitView(!state.isSplit)`: the two-pane grid, or the single pane when it is already
    /// showing. The `F3` chord and the ribbon's `2-pane` button are the same two lines of code.
    pub(crate) fn toggle_split_layout(&mut self) {
        let to = if self.model.panes.len() > 1 {
            panes_for(LayoutMode::Single)
        } else {
            panes_for(LayoutMode::Split)
        };
        self.set_layout(to);
    }

    /// Go's `setQuadView(!state.isQuad)` (`keyboard.js:195`), same rule as [`Self::toggle_split_layout`].
    pub(crate) fn toggle_quad_layout(&mut self) {
        let to = if self.model.quad() {
            panes_for(LayoutMode::Single)
        } else {
            quad_slots()
        };
        self.set_layout(to);
    }

    /// Open the active pane's address field, holding the path it stands for (the same rule the
    /// strip's own click follows, `panels::breadcrumb::open`) — a bare `editing = true` is what left
    /// the strip empty.
    pub fn open_address_bar(&mut self, slot: PaneSlot) {
        let path = self
            .model
            .panes
            .get(&slot)
            .and_then(|pane| pane.active_tab())
            .map(|tab| tab.path.to_string());
        let Some(pane) = self.model.panes.get_mut(&slot) else {
            return;
        };
        if let Some(path) = path {
            pane.address_buffer = path;
        }
        pane.address_editing = true;
    }

    // ---------------------------------------------------------------------------- menus (step 10b)

    /// Adopt a recorded [`PaneCommand::Context`](crate::panels::file_pane::PaneCommand::Context) as
    /// the open menu. Runs at the top of the draw, because the request arrives at the *end* of the
    /// previous frame (the panes' commands run after the dock, [`crate::dock_content::show`]) — which
    /// is also what keeps the opening right-click from being the click-away that closes it.
    fn open_requested_menu(&mut self) {
        let Some(MenuRequest { slot, subject, at }) = self.context_request.take() else {
            return;
        };
        let (target, folder) = match subject {
            MenuSubject::Listing(ix) => {
                let tab = self
                    .model
                    .panes
                    .get(&slot)
                    .and_then(|pane| pane.active_tab());
                match ix {
                    Some(ix) => {
                        let entry = tab.and_then(|tab| tab.entries.entries.get(ix));
                        (self.row_menu_target(tab, entry), None)
                    }
                    None => (MenuTarget::Background, None),
                }
            }
            // The keyed twin: same facts, resolved one frame later through `row_by_key` — which
            // answers the page first and the opened nodes after, so a deep row's menu is about the
            // deep row and a page row's key finds the same entry the index did.
            MenuSubject::Row(ref key) => {
                let tab = self
                    .model
                    .panes
                    .get(&slot)
                    .and_then(|pane| pane.active_tab());
                let entry = tab.and_then(|tab| tab.row_by_key(key));
                (self.row_menu_target(tab, entry), None)
            }
            MenuSubject::Folder(path) => (MenuTarget::Folder, Some(path)),
            // No field is added to `OpenMenu`: `target` already carries the id (and is `Copy`), so a
            // fourth one would be a second spelling of the same identity.
            // The two facts the tab menu's group rows need come along for the ride, resolved **now** —
            // from the tab the click landed on and the selection the right-click left behind, never from
            // the pane's shown tab, which this menu says nothing about.
            MenuSubject::Tab { id } => {
                let pane = self.model.panes.get(&slot);
                let group = pane.and_then(|pane| pane.group_of(id));
                // The count the rows speak about: the selection the right-click just folded, which is
                // one when the click landed outside it (`Pane::right_click_selection`).
                let count = pane
                    .filter(|pane| pane.tab_sel.contains(&id))
                    .map_or(1, |pane| pane.tab_sel.len().max(1));
                (MenuTarget::Tab { id, group, count }, None)
            }
            MenuSubject::Group { id } => {
                let collapsed = self
                    .model
                    .panes
                    .get(&slot)
                    .and_then(|pane| pane.group(id))
                    .is_some_and(|group| group.collapsed);
                (MenuTarget::TabGroup { id, collapsed }, None)
            }
        };
        self.menu = Some(OpenMenu {
            slot,
            target,
            folder,
            at,
            id: egui::Id::unique("zenman-menu"),
        });
    }

    /// The two facts a **row** menu needs — is it a directory, is it runnable — from the resolved
    /// entry, whichever addressing form named it (Step 4's extraction: `Listing{ix}` and
    /// `Row{key}` resolve differently and then share this body, so the two can never disagree
    /// about what a row's menu offers).
    fn row_menu_target(
        &self,
        tab: Option<&Tab>,
        entry: Option<&zenman_core::entry::FileEntry>,
    ) -> MenuTarget {
        let on_dir = entry.is_some_and(|entry| entry.is_dir);
        // Design §3: the row is what `classify` answers for, and a directory is never
        // runnable — so the `stat` + 8-byte read is only paid for a file row, which keeps
        // `classify`'s one-`stat` budget honest. An archive listing is skipped for the same
        // reason `run_open` names: `Tab::row_abs` answers the **container** for a member, so
        // the question would be about the `.zip`, not the row. No path at all (a row that
        // vanished between the click and the draw) is "not runnable", the safe answer: the
        // row is absent, not greyed.
        let on_run = !on_dir
            && tab.is_some_and(|tab| {
                !matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. })
            })
            && entry
                .zip(tab)
                .and_then(|(entry, tab)| tab.row_abs(entry))
                .is_some_and(|path| self.session.run_kind(&path).is_runnable());
        MenuTarget::Row { on_dir, on_run }
    }

    /// What the open menu shows, as data — the same call [`Self::draw_menu`] makes, so a test can read
    /// the exact labels, chords and enabled states without scraping a frame.
    #[must_use]
    pub fn menu_specs(&self) -> Vec<Vec<MenuSpec>> {
        let Some(open) = &self.menu else {
            return Vec::new();
        };
        let ctx = self.menu_context(open.slot, open.target);
        let actions = self.session.config().custom_actions;
        menus::menu_for(&ctx, &self.menu_target(open), &actions)
    }

    /// What the open menu's rows act on, as the [`ActionContext`] the custom-action filter reads:
    /// the pane's selection for a listing menu, the clicked folder for a [`MenuTarget::Folder`] one
    /// (Go kept the two apart with `data-target-path`, `context-menu.js:148-156`).
    fn menu_target(&self, open: &OpenMenu) -> ActionContext {
        match &open.folder {
            Some(folder) => self.folder_action_context(open.slot, folder),
            None => self.action_context(open.slot),
        }
    }

    /// Go's `getActionsForContext(true, true, folderPath)` (`context-menu.js:161`): the folder is the
    /// target and the pane's directory is `{dir}`.
    ///
    /// A crumb inside an archive has no [`AbsPath`] of its own — `host_abs` answers the *container* —
    /// so it gets the context of a background click rather than one whose target is the `.zip`.
    #[must_use]
    pub fn folder_action_context(&self, slot: PaneSlot, folder: &FsPath) -> ActionContext {
        let dir = self.shown_dir_abs(slot);
        match &folder.store {
            zenman_core::path::VfsKind::Fs => match folder.host_abs() {
                Some(abs) => ActionContext::rows(dir, vec![abs], true),
                None => ActionContext::background(dir),
            },
            zenman_core::path::VfsKind::Archive { .. } => ActionContext::background(dir),
        }
    }

    /// The context the builders ask about, derived from live state field by field — the plan row's
    /// "a `MenuContext` field that cannot be populated yet is a documented gap, not a hardcoded
    /// `true`".
    ///
    /// The two tab facts come from the **target**, not from the pane's shown tab: a tab menu says nothing
    /// about the tab that happens to be on screen, and a chip menu has no tab at all.
    #[must_use]
    pub fn menu_context(&self, slot: PaneSlot, target: MenuTarget) -> MenuContext {
        let tab = self
            .model
            .panes
            .get(&slot)
            .and_then(|pane| pane.active_tab());
        let has_selection = tab.is_some_and(|tab| !tab.sel.is_empty());
        // Go's `copy_inside`/`cut_inside` queue a directory's *children*, so they are offered only
        // when every selected row can answer for a directory (`api/ops.go`'s `copyInside`).
        let all_dirs = tab.is_some_and(|tab| {
            let mut any = false;
            let mut all = true;
            // `all_rows`, not the page: the menu that a deep right-click raises acts on the deep
            // row, so its `copy inside`/`cut inside` enable state has to read the deep row too
            // (design §6).
            for entry in tab.all_rows() {
                if tab.sel.contains(crate::state::Tab::row_key(entry)) {
                    any = true;
                    all &= entry.is_dir;
                }
            }
            any && all
        });
        let clip = self.session.clipboard();
        let on_archive = tab.is_some_and(|tab| tab.path.is_archive_file());
        MenuContext {
            has_selection,
            all_dirs,
            has_clipboard: clip.as_ref().is_some_and(|clip| !clip.is_empty()),
            clip_is_cut: clip.as_ref().is_some_and(|clip| clip.op == ClipOp::Cut),
            // `is_archive_file` is core's own read-only-store predicate (plan §4.2); it counts a real
            // directory named `fake.zip`, which is Go's `dir-root.json` parity case, not a bug here.
            on_archive,
            // The probed capability (`platform::Env::supports_symlink`, plan F21: a lock read, so this
            // is called while a menu is open and never per frame). An unprobed environment is `false`:
            // no capability we cannot confirm is one we will not offer.
            can_symlink: self.session.env().supports_symlink().is_ok_and(|ok| ok),
            // …and design §5.4's, the same kind of *measured* probe — a PATH scan plus one spawn of the
            // real recipe, ~1 ms the first time and a lock read (~7 µs) afterwards — folded in beside it
            // for the same reason: the menu asks the platform, not a constant.
            can_sandbox: self.session.can_sandbox(),
            // 14b: the real source. Go's `triggerRename` sent a selection of more than one row to
            // `batch-rename.js`, so "mid-batch" *is* "more than one row is selected".
            in_batch: tab.is_some_and(|tab| tab.sel.len() > 1),
            // …and the tab menu's two, straight off the target (see the method's doc).
            in_group: match target {
                MenuTarget::Tab { group, .. } => group.is_some(),
                MenuTarget::TabGroup { .. } => true,
                _ => false,
            },
            tab_count: match target {
                MenuTarget::Tab { count, .. } => count,
                _ => 0,
            },
            target,
        }
    }

    /// Draw the open menu (if any) and route what was clicked through [`Self::dispatch`] — the same
    /// function the chord runs (plan **D7**), so a menu item cannot behave differently from its key.
    fn draw_menu(&mut self, ctx: &egui::Context) {
        // A menu must not outlive the pane it was opened in.
        if self.menu.as_ref().is_some_and(|open| {
            !self
                .model
                .panes
                .get(&open.slot)
                .is_some_and(|pane| pane.active_tab().is_some())
        }) {
            self.menu = None;
        }
        // …nor its **tab**: a closed or dragged-away tab must not leave a menu whose verbs name
        // nothing, so a tab menu is dropped the moment the strip no longer has that id. By id, not by
        // index: closing a tab shifts every index after it, and the menu would survive onto the tab
        // that slid into its place.
        if self.menu.as_ref().is_some_and(|open| {
            matches!(open.target, MenuTarget::Tab { id, .. } if self
                .model
                .panes
                .get(&open.slot)
                .is_none_or(|pane| !pane.tabs.iter().any(|tab| tab.id == id)))
        }) {
            self.menu = None;
        }
        // …and a **chip** menu must not outlive its group, which the same argument covers: closing the
        // last tab of a run buries the group, and its menu would be naming nothing.
        if self.menu.as_ref().is_some_and(|open| {
            matches!(open.target, MenuTarget::TabGroup { id, .. } if self
                .model
                .panes
                .get(&open.slot)
                .is_none_or(|pane| pane.group(id).is_none()))
        }) {
            self.menu = None;
        }
        let Some(open) = self.menu.clone() else {
            return;
        };
        let groups = self.menu_specs();
        let menu_ctx = self.menu_context(open.slot, open.target);
        let mut clicked = Vec::new();
        let outcome = menus::show(
            ctx,
            open.id,
            open.at,
            &menu_ctx,
            &groups,
            menus::MenuStyle {
                keys: &self.keys,
                tokens: &self.tokens,
            },
            &mut clicked,
        );
        if outcome.close {
            self.menu = None;
        }
        let tab_id = match open.target {
            MenuTarget::Tab { id, .. } => Some(id),
            _ => None,
        };
        for action in clicked {
            self.menu = None;
            match (action, open.folder.clone(), tab_id) {
                // A tab-group row: the target this menu was opened over says what it means — a chip
                // names its group, a tab names whichever group holds it — and the verb is resolved when
                // the row is clicked, not when the rows were built (§6).
                (MenuAction::Group(verb), ..) => {
                    let Some(target) = Self::group_target(open.target) else {
                        continue;
                    };
                    self.run_command(
                        open.slot,
                        PaneCommand::TabGroup {
                            target,
                            verb: verb.clone(),
                        },
                    );
                }
                (MenuAction::Command(command), Some(folder), _) => {
                    self.dispatch_folder(open.slot, command, &folder, ctx);
                }
                // The tab menu's rows name their own tab (Go's `data-tab-id`, `tabs.js:361`), so the
                // verb runs against the tab under the cursor rather than the shown one.
                (MenuAction::Command(command), None, Some(id)) => {
                    self.dispatch_tab(open.slot, command, id, ctx);
                }
                (MenuAction::Command(command), None, None) => {
                    self.dispatch(open.slot, command, ctx)
                }
                // A search result's menu is not drawn here: the dialog that owns the row draws it and
                // answers it (`dialogs::result_menu`), because this menu is the *pane's* — its rows speak
                // about the pane's selection, and a result row is not one. Getting here would mean a
                // `MenuTarget::Result` had been adopted into the shell's slot, which nothing does.
                (MenuAction::Result(_), ..) => {}
                // Go's `custom-action-for-path` (`context-menu.js:710`): a folder menu's rows carry
                // their own target, filtered *and* executed against the clicked path rather than
                // against the pane's selection.
                (MenuAction::Custom(action), folder, _) => {
                    let context = match &folder {
                        Some(folder) => self.folder_action_context(open.slot, folder),
                        None => self.action_context(open.slot),
                    };
                    self.run_action_in(open.slot, &action, context);
                }
            }
        }
    }

    // ---------------------------------------------------------------------------- keys (step 10a)

    /// The per-frame keyboard pass (plan §5.8 `keymap.rs`, decision **D7**).
    ///
    /// Runs from [`Self::logic`], i.e. before the draw, so a command mutates the state the frame is
    /// about to paint — the same order the pane commands run in, and for the same reason.
    ///
    /// Plan **F15**: the whole pass is skipped while a text field owns the keyboard (the address bar,
    /// the in-cell rename), with the one exception of the pane's own filter bar — see the `bar` gate
    /// below. A dock float that owns typing is skipped too — its keys belong to it
    /// ([`crate::dock_content::forward_window_keys`], plan F16).
    ///
    /// Bare letters that are not a chord go to [`Self::type_ahead_pass`] before anything is
    /// dispatched, which is the other half of why Go's bare <kbd>H</kbd>
    /// (`action-log-init.js:16`) is still in the table: the log opens only when no shown name
    /// answers the letter (`crate::keymap`'s module doc, "Bare letters belong to type-ahead").
    pub fn handle_keys(&mut self, ctx: &egui::Context) {
        let slot = self.model.active_pane;
        // The pane's own filter bar is the one text field whose keyboard this pass still shares, for
        // two reasons: egui surrenders a focused field in its own event pass on a bare
        // <kbd>Escape</kbd> (`Memory`'s focus handling), so the frame the key lands in is a frame in
        // which `text_edit_focused()` already answers `false` — and <kbd>Ctrl+I</kbd> is the bar's own
        // off switch, which the field has no use for. [`Filter::had_focus`] is the evidence that the
        // keystroke belongs to the bar rather than to the listing; everything else about a focused
        // field is still its own business.
        //
        // [`Filter::had_focus`]: crate::typing::Filter::had_focus
        let bar = self
            .shown_tab(slot)
            .is_some_and(|tab| tab.filter.had_focus());
        if !bar
            && (ctx.text_edit_focused()
                || craft_ui::docking::typing_window(ctx).is_some()
                || self.dialogs.is_open()
                || self.file_picker.is_some())
        {
            // Plan **F15**, in all three of its shapes: a text field (the address bar, the in-cell
            // rename) owns the keys, a dock float owns its own, and a modal owns everything. The
            // picker is the fourth shape of the last one: while it is up its own card answers the
            // arrows, <kbd>Enter</kbd> and <kbd>Escape</kbd> (`widgets::file_browser::read_keys`),
            // and a <kbd>Delete</kbd> that reached a pane from under it would be a deleted file the
            // user never meant to touch.
            return;
        }
        // The modifier strip is read out of the events themselves, so the real frame shape is what
        // gets tested: a chord press, then the clipboard event egui-winit pushes in its place.
        // `lookup_events_flagged`, so an auto-repeat press is visible: holding the switcher chord must
        // step the highlight once, not at the keyboard's repeat rate
        // (`docs/tab-switcher-design.md` §5). The modifiers handed to `switch_chord` are the live
        // `InputState` strip — the very one `Hold::held` reads when it decides the chord has gone, so
        // the chord the panel opens under and the chord it commits on are the same reading. The
        // keymap's *match* is made against each event's own modifiers field instead, and a stream that
        // reports no strip at all is `Hold::bare` on both sides: held by its key, committed by its key
        // (§4).
        let (commands, modifiers, typed) = ctx.input(|input| {
            (
                self.keys.lookup_events_flagged(&input.events),
                input.modifiers,
                crate::typing::typed_chars(&input.events),
            )
        });
        if bar {
            // Only the bar's own two keys pass the gate above. <kbd>Backspace</kbd> is editing the
            // text, not going up a folder; <kbd>H</kbd> is a letter in a needle, not the action log;
            // <kbd>Delete</kbd> is the field's own character, not a deleted file.
            if commands
                .iter()
                .any(|(command, _)| *command == Command::FilterCurrent)
            {
                // <kbd>Ctrl+I</kbd> is the bar's off switch, from inside the field as much as from
                // the list. It runs first, so an <kbd>Escape</kbd> in the same frame has nothing left
                // to empty.
                if let Some(tab) = self.shown_tab_mut(slot) {
                    tab.filter.close();
                }
            }
            self.filter_escape(slot, ctx);
            return;
        }
        // Type-ahead first, before any of this frame's keys are acted on: a letter that jumps the
        // cursor is also a letter the keymap must not see, and the one command in the table that
        // could answer it — Go's bare <kbd>H</kbd> — has to be told, per keystroke, that the listing
        // won. The answer is the list of commands to drop, because the commands were read out of the
        // same events in the closure above.
        //
        // Skipped while the switcher panel is up: that panel owns every key this frame (`§5`'s
        // swallow), and a letter that opened a tab would be a surprise twice over.
        let swallow = if self.switcher.is_some() {
            Vec::new()
        } else {
            self.type_ahead_pass(slot, &typed, ctx)
        };
        // Once the panel exists **only the panel answers** — a <kbd>D</kbd> held over an open panel
        // must not delete a file (§5's swallow). Asked per command, not once for the frame: a frame
        // carrying <kbd>Ctrl+Tab</kbd> *and* a second keypress opens the panel and then, a moment
        // later in the same batch, used to hand that second key to the file list.
        for (command, repeat) in commands {
            if swallow.contains(&command) {
                continue;
            }
            // The four switcher chords, in both branches: a repeat never steps the highlight, and
            // `switch_chord` opens-or-steps by the rules of §5.
            let switch = match command {
                Command::SwitchTab => Some((SwitchKind::Tabs, false)),
                Command::SwitchTabBack => Some((SwitchKind::Tabs, true)),
                Command::SwitchGroup => Some((SwitchKind::Groups, false)),
                Command::SwitchGroupBack => Some((SwitchKind::Groups, true)),
                _ => None,
            };
            if let Some((kind, back)) = switch {
                if !repeat {
                    self.switch_chord(slot, kind, back, &modifiers);
                }
                continue;
            }
            if self.switcher.is_some() {
                // Everything this frame else is swallowed. <kbd>↑</kbd>/<kbd>↓</kbd> walk the list
                // without wrapping (§1.2); <kbd>Escape</kbd> belongs to the panel (§1.5), and the
                // head of `escape`'s ladder is where it hands it back.
                match command {
                    Command::MoveDown | Command::MoveUp => {
                        if let Some(switcher) = &mut self.switcher {
                            switcher.nudge(if command == Command::MoveDown { 1 } else { -1 });
                        }
                    }
                    Command::SelectNone => self.escape(slot),
                    _ => {}
                }
                continue;
            }
            self.dispatch(slot, command, ctx);
        }
    }

    // -------------------------------------------------------------------------- type-ahead (typed keys)

    /// The frame's **type-ahead** pass ([`crate::typing::TypeAhead`]): bare letters, no chord, no
    /// dialog — Windows Explorer's type-to-search, and the reason
    /// [`crate::keymap`] binds no bare letter but <kbd>H</kbd>.
    ///
    /// Every character extends the shown tab's buffer and moves the **cursor** onto the row the
    /// buffer names, cyclically from where it stands: the same letter twice means "the next one that
    /// answers what I already typed", <kbd>Backspace</kbd> takes a character back, <kbd>Escape</kbd>
    /// forgets the buffer. Nothing is hidden and no row leaves the listing — the tier that narrows is
    /// the filter bar, and the tier that searches the tree is <kbd>Ctrl+F</kbd>.
    ///
    /// Answers the commands whose keystroke went into the buffer, so the keymap cannot also run them:
    /// <kbd>H</kbd> and the action log (`action-log-init.js:16`, the one printable chord in the
    /// table), <kbd>Backspace</kbd> and `Command::GoUp`, <kbd>Escape</kbd> and
    /// `Command::SelectNone`.
    fn type_ahead_pass(
        &mut self,
        slot: PaneSlot,
        chars: &[char],
        ctx: &egui::Context,
    ) -> Vec<Command> {
        let now = ctx.input(|i| i.time);
        let mut swallow = Vec::new();
        if let Some(tab) = self.shown_tab_mut(slot) {
            // A buffer nobody has typed in for a moment is not a buffer, it is a memory, and it would
            // aim the next letter at a name the user stopped meaning.
            tab.type_ahead.expire(now);
        }
        let live = self
            .shown_tab(slot)
            .is_some_and(|tab| !tab.type_ahead.text().is_empty());
        if live {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                if let Some(tab) = self.shown_tab_mut(slot) {
                    tab.type_ahead.clear();
                }
                swallow.push(Command::SelectNone);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Backspace)) {
                let needle = if let Some(tab) = self.shown_tab_mut(slot) {
                    tab.type_ahead.truncate(now);
                    tab.type_ahead.text().to_owned()
                } else {
                    String::new()
                };
                // Shorter needle, same rule: the row it now names may be the one already under the
                // cursor (`aa` on `aardvark`, then one <kbd>Backspace</kbd> → `a` → still `aardvark`).
                self.type_ahead_jump(slot, &needle, false);
                swallow.push(Command::GoUp);
            }
        }
        for &c in chars {
            let folded = c.to_lowercase().next().unwrap_or(c);
            let before = self.type_ahead_text(slot);
            let extended = format!("{before}{folded}");
            if self.type_ahead_jump(slot, &extended, false) {
                self.set_type_ahead(slot, &extended, now);
            } else if before.is_empty() && folded == 'h' {
                // The tie between this shell's one printable chord and the alphabet, broken per
                // keystroke: the buffer was empty and no shown name answers <kbd>h</kbd> at any
                // tier, so no jump was possible and the letter is Go's (`action-log-init.js:16`)
                // again. The moment one *does* answer it, the listing wins and the log stays shut.
                continue;
            } else if before.ends_with(folded) {
                // The doubled letter answers nothing longer, so it means the *next* row that answers
                // the needle as it stands — Explorer's second keystroke on `do` walking `dog`, `dog`
                // to `dove`, and Qt's `QListView` type-ahead behaves the same way.
                self.type_ahead_jump(slot, &before, true);
                self.set_type_ahead(slot, &before, now);
            } else {
                // Nothing answers it yet, and nothing moves: the buffer keeps growing, because the
                // next character may be the one that does (typing through `zz` to reach `zzyzzy`').
                self.set_type_ahead(slot, &extended, now);
            }
            // <kbd>H</kbd> is the one letter a chord also claims, and it is the only one this push
            // can ever affect: on any other letter the command is not in this frame's list at all.
            swallow.push(Command::ActionLog);
        }
        swallow
    }

    /// Move the type-ahead cursor onto the row `needle` names, if any — the jump the buffer asks for
    /// and the whole reason it exists.
    ///
    /// `after` picks the two readings of a repeated keystroke: `false` starts the scan *at* the cursor
    /// (a longer needle may still name the row already standing there), `true` starts one past it
    /// ("the next one"). Scanning happens over the frame's [`RowOrder`], so it is the **visual** order
    /// the arrow keys walk, group headers skipped and the filter's hiding already applied — a
    /// type-ahead over a narrowed listing is a search of what the user can see.
    ///
    /// Answers `false` when nothing matches, having moved nothing.
    fn type_ahead_jump(&mut self, slot: PaneSlot, needle: &str, after: bool) -> bool {
        if needle.trim().is_empty() {
            return false;
        }
        let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|pane| pane.active_tab_mut())
        else {
            return false;
        };
        // F2, the same as `move_cursor`'s: the order has to describe the page the tab is on *now*.
        tab.tree_rows_ready();
        let order = RowOrder::build(tab);
        let len = order.len();
        if len == 0 {
            return false;
        }
        let cursor = tab
            .sel
            .origin()
            .and_then(|key| (0..len).find(|ix| order.key_at(*ix) == Some(key)));
        let from = match cursor {
            Some(ix) if after => (ix + 1) % len,
            Some(ix) => ix,
            None => 0,
        };
        let Some(target) = crate::typing::jump_target(len, |ix| order.name_at(ix), from, needle)
        else {
            return false;
        };
        Self::cursor_to_row(tab, target, len, |ix| order.key_at(ix));
        true
    }

    /// The shown tab's type-ahead buffer, empty when there is no pane to own one.
    fn type_ahead_text(&self, slot: PaneSlot) -> String {
        self.shown_tab(slot)
            .map(|tab| tab.type_ahead.text().to_owned())
            .unwrap_or_default()
    }

    /// Replace the shown tab's buffer, restarting its timeout.
    fn set_type_ahead(&mut self, slot: PaneSlot, text: &str, now: f64) {
        if let Some(tab) = self.shown_tab_mut(slot) {
            tab.type_ahead.set(text, now);
        }
    }

    /// <kbd>Escape</kbd> while the pane's filter field owns the keyboard: the first press empties the
    /// text, the second closes the bar, and the field keeps the keyboard between them — the two-rung
    /// ladder every search box in the shell uses.
    ///
    /// Answered in the logic pass and not in the draw that owns the field because egui surrenders a
    /// focused widget in its own event pass on a bare <kbd>Escape</kbd>, so the frame the key arrives
    /// in is a frame in which `field.has_focus()` is already `false` — and a rung written against that
    /// reading never runs. `Filter::had_focus` is the previous frame's claim, which is the question
    /// actually being asked: was this <kbd>Escape</kbd> typed into the bar, or over the list?
    ///
    /// Answers `true` when the key belonged to the bar, which is what keeps it out of
    /// `Command::SelectNone`.
    fn filter_escape(&mut self, slot: PaneSlot, ctx: &egui::Context) -> bool {
        if !ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            return false;
        }
        let Some(tab) = self.shown_tab_mut(slot) else {
            return false;
        };
        if !tab.filter.is_open() {
            return false;
        }
        if tab.filter.text().is_empty() {
            tab.filter.close();
        } else {
            tab.filter.clear_text();
            // Empty is not the same as unfocused: egui dropped the focus, and the second rung needs it.
            tab.filter.ask_focus();
        }
        true
    }

    /// Run one keymap command against one pane — the seam plan §5.8's menu row shares with the
    /// keyboard, because a menu item and its chord must do the *same* thing (D7: one table, two
    /// front ends). 10b's `on_command` callback is meant to call this.
    ///
    /// Every command that needs a tab, a selection or a clipboard and does not find one is a
    /// **no-op with a toast** — never a panic, never silence.
    pub fn dispatch(&mut self, slot: PaneSlot, command: Command, ctx: &egui::Context) {
        // Step 13b: inside an archive the write ladder is refused **here**, with the reason. The menus
        // already grey these rows out (`MenuContext::on_archive`), but a chord, a menu row or a drag
        // that still arrives gets an answer rather than a silent no-op or an engine error several
        // frames later — plan §5.8's named Go bug was Delete offered over a read-only VFS.
        const READ_ONLY_REFUSED: &[Command] = &[
            Command::NewFile,
            Command::NewFolder,
            Command::Paste,
            Command::PasteInside,
            Command::PasteLink,
            Command::Cut,
            Command::CutInside,
            Command::Delete,
            Command::PermanentDelete,
            Command::Rename,
            Command::Chmod,
            // Design §2's run pair: a VFS member is not a file on disk — `Tab::row_abs` answers the
            // *container* for a row of an archive listing, so `Execute` here would run the `.zip`, not
            // the thing the user right-clicked. Refused with the reason, like every other write.
            Command::Execute,
            Command::ExecuteSandbox,
        ];
        if READ_ONLY_REFUSED.contains(&command) && self.in_archive(slot) {
            self.notices.post(
                toast::Level::Warning,
                format!(
                    "{}: an archive listing is read-only — extract it first",
                    self.keys.hint_text(command)
                ),
            );
            return;
        }
        match command {
            Command::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Command::ActionLog => self.toggle_log_panel(),
            Command::ToggleLeftDrawer => self.toggle_sidebar(Sidebar::Places),
            Command::ToggleRightDrawer => self.toggle_sidebar(Sidebar::Actions),
            Command::SingleLayout => self.set_layout(panes_for(LayoutMode::Single)),
            // Go's F3/F4 *toggle* (`setSplitView(!state.isSplit)`, `setQuadView(!state.isQuad)`,
            // `keyboard.js:194-195`), so the single pane is the chords' off-state — which is why
            // `SingleLayout` needs no chord of its own, and why the ribbon's two buttons run these
            // very methods rather than a second copy of the rule.
            Command::SplitLayout => self.toggle_split_layout(),
            Command::QuadLayout => self.toggle_quad_layout(),
            Command::Refresh => self.refresh(slot),
            Command::ToggleView => self.run_command(slot, PaneCommand::ToggleGrid),
            Command::NewTab => self.run_command(slot, PaneCommand::NewTab),
            Command::DuplicateTab => self.duplicate_shown_tab(slot),
            Command::CloseTab => self.close_shown_tab(slot),
            Command::NextTab => self.cycle_tab(slot, 1),
            Command::PrevTab => self.cycle_tab(slot, -1),
            // The switcher chords keep a non-keyboard path here on purpose (design §5): a menu row
            // does not exist — a menu cannot hold a key down — but the tests and any future UI share
            // this seam. A dispatch is always a **fresh intent**, so the repeat question
            // `handle_keys` asks does not arise; `switch_chord` opens or steps exactly as the
            // keyboard would.
            Command::SwitchTab => {
                let modifiers = ctx.input(|i| i.modifiers);
                self.switch_chord(slot, SwitchKind::Tabs, false, &modifiers);
            }
            Command::SwitchTabBack => {
                let modifiers = ctx.input(|i| i.modifiers);
                self.switch_chord(slot, SwitchKind::Tabs, true, &modifiers);
            }
            Command::SwitchGroup => {
                let modifiers = ctx.input(|i| i.modifiers);
                self.switch_chord(slot, SwitchKind::Groups, false, &modifiers);
            }
            Command::SwitchGroupBack => {
                let modifiers = ctx.input(|i| i.modifiers);
                self.switch_chord(slot, SwitchKind::Groups, true, &modifiers);
            }
            Command::GoUp => self.run_command(slot, PaneCommand::Up),
            Command::SelectAll => self.run_command(slot, PaneCommand::SelectAll),
            Command::SelectNone => self.escape(slot),
            Command::InvertSelection => self.invert_selection(slot),
            Command::FocusSearch => self.open_address_bar(slot),
            Command::MoveUp
            | Command::MoveDown
            | Command::MoveTop
            | Command::MoveBottom
            | Command::PageUp
            | Command::PageDown => self.move_cursor(slot, command),
            // The Size Tree fold pair (design §10/D8). Bound on `ArrowLeft`/`ArrowRight`, which
            // nothing else answers, and a no-op outside a Size Tree tab — see [`Self::fold_cursor`].
            Command::FoldNode | Command::UnfoldNode => self.fold_cursor(slot, command),
            Command::Copy => self.clipboard_store(slot, ClipOp::Copy, ClipScope::Selected, ctx),
            Command::Cut => self.clipboard_store(slot, ClipOp::Cut, ClipScope::Selected, ctx),
            Command::CopyInside => self.clipboard_store(slot, ClipOp::Copy, ClipScope::Inside, ctx),
            Command::CutInside => self.clipboard_store(slot, ClipOp::Cut, ClipScope::Inside, ctx),
            Command::CopyPath | Command::CopyName => {
                let named = command == Command::CopyName;
                // The row's own spelling, not the container's: the menu offers Copy path/Copy name
                // inside an archive (menus read "reading is never refused"), and a member's text is
                // `host.zip/member`, which is what a shell or a paste target can actually use.
                let lines: Vec<String> = self
                    .selection_fs(slot)
                    .iter()
                    .map(|path| folder_text(path, named))
                    .collect();
                self.copy_lines(&lines, ctx);
            }
            Command::Paste => match self.shown_dir_abs(slot) {
                Some(dest) => self.run_paste(slot, dest, None),
                None => self.no_directory(command),
            },
            Command::OpenInNewTab => match self.single_selected_dir(slot) {
                Some(dir) => {
                    // Go's `open-in-new-tab` (`keyboard.js:230-234`) demands one selected directory
                    // — `getSelectedDir()` — and opens the *pane's* new tab there. The path is the
                    // row's own, so inside an archive the new tab lands on the member directory
                    // rather than back on the container.
                    self.open_tab(slot, dir);
                }
                None => self.notices.post(
                    toast::Level::Warning,
                    "open in new tab: no directory selected",
                ),
            },
            Command::PasteInside => match self.single_selected_dir(slot) {
                // The destination of a paste is always a host directory (an archive listing is
                // refused by `READ_ONLY_REFUSED` before this dispatch), so the member case cannot
                // arrive here — a store-root path simply has no host answer.
                Some(dir) => match dir.host_abs() {
                    Some(dest) => self.run_paste(slot, dest, None),
                    None => self.no_directory(command),
                },
                None => self.notices.post(
                    toast::Level::Warning,
                    "paste inside: select exactly one directory",
                ),
            },
            Command::PasteLink => match self.shown_dir_abs(slot) {
                Some(dest) => self.run_paste(slot, dest, Some(PasteMode::Link)),
                None => self.no_directory(command),
            },
            Command::Delete => self.run_delete(slot),
            Command::Chmod => self.open_chmod_prompt(slot),
            Command::PermanentDelete => self.open_permanent_delete_confirm(slot),
            // Go's `triggerRename`: one row renames in cell, more than one goes to batch rename
            // (`context-menu.js:404-410`) — the same command, two arms, one dispatch.
            Command::Rename if self.selection_abs(slot).len() > 1 => self.open_batch_rename(slot),
            Command::Rename => self.start_rename(slot),
            Command::Open => self.open_selection(slot),
            // The run pair, through the same seam the menu rows and (one day) a chord would use.
            Command::Execute => self.run_launch(slot, false),
            Command::ExecuteSandbox => self.run_launch(slot, true),
            Command::NewFile => self.open_new_file_prompt(slot),
            Command::NewFolder => self.open_new_folder_prompt(slot),
            Command::QuickFind => match self.shown_dir_abs(slot) {
                // Step 11b: the live search dialog, scoped to the pane's directory (Go's
                // `openQuickFind` reads `getActiveTab().currentPath`, `quick-find.js:26`).
                Some(dir) => crate::dialogs::quick_find::open(self, slot, dir),
                None => self.no_directory(command),
            },
            Command::SearchManager => crate::dialogs::search_manager::open(self, slot),
            Command::FilterCurrent => self.toggle_filter(slot),
            Command::Properties => crate::dialogs::properties::open(self, slot),
            // The same verb the hold fires into, aimed at the selection instead of one row (§11.2).
            Command::FolderSize => self.measure_selected_sizes(slot),
            // Step 13b: "extract shows progress + cancel". The panel is the progress; the cancel is
            // in it. Go's default (`ConflictPolicy::DEFAULT`, the same rule the paste path uses).
            Command::Extract => self.extract_here(slot, zenman_core::ops::ConflictPolicy::DEFAULT),
            Command::AddToFavorites => self.add_current_to_favourites(slot),
            Command::OpenContextMenu => {
                let at = ctx.input(|i| i.pointer.hover_pos());
                if let Some(at) = at {
                    self.context_request = Some(MenuRequest {
                        slot,
                        subject: MenuSubject::Listing(None),
                        at,
                    });
                }
            }
            Command::CancelJob => {
                let live = self
                    .jobs
                    .foreground
                    .iter()
                    .rev()
                    .find(|job| job.live)
                    .cloned();
                match live {
                    Some(job) => {
                        let word = if self.session.cancel(job.id) {
                            "cancelling"
                        } else {
                            "already finished:"
                        };
                        self.notices
                            .post(toast::Level::Info, format!("{word} {}", job.label));
                    }
                    None => self.notices.post(toast::Level::Info, "no job to cancel"),
                }
            }
        }
    }

    // -------------------------------------------------------------------------- dispatch helpers

    /// The shown tab of `slot`, if the pane has one.
    fn shown_tab(&self, slot: PaneSlot) -> Option<&Tab> {
        self.model.panes.get(&slot)?.active_tab()
    }

    /// The shown tab of `slot`, mutable — the writer's twin of [`Self::shown_tab`], for the state a
    /// keystroke owns (the type-ahead buffer, the filter bar).
    fn shown_tab_mut(&mut self, slot: PaneSlot) -> Option<&mut Tab> {
        self.model.panes.get_mut(&slot)?.active_tab_mut()
    }

    /// The id of `slot`'s shown tab (job correlation, plan §4.3).
    fn shown_tab_id(&self, slot: PaneSlot) -> Option<TabId> {
        self.shown_tab(slot).map(|tab| tab.id)
    }

    /// The shown directory as an absolute path — a paste destination for **host** callers only.
    /// In an archive listing this answers the *container* (`FsPath::host_abs`), so every write
    /// ladder that takes this path is gated by [`Self::in_archive`] first; the drag/drop route is
    /// gated the same way.
    pub(crate) fn shown_dir_abs(&self, slot: PaneSlot) -> Option<AbsPath> {
        self.shown_tab(slot)?.path.host_abs()
    }

    /// Is the shown tab inside an archive store? (The read-only predicate for the whole shell —
    /// `on_archive` in the menus, the guard in [`Self::dispatch`], the extract command.)
    #[must_use]
    pub fn in_archive(&self, slot: PaneSlot) -> bool {
        self.shown_tab(slot)
            .is_some_and(|tab| matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. }))
    }

    /// The shown tab's index in its pane — the address [`Self::resolve_tab_sizes`] takes, and the
    /// one thing a pane command does not otherwise carry.
    fn shown_tab_index(&self, slot: PaneSlot) -> Option<usize> {
        let pane = self.model.panes.get(&slot)?;
        if pane.tabs.is_empty() {
            return None;
        }
        Some(pane.active.min(pane.tabs.len() - 1))
    }

    /// <kbd>Ctrl+I</kbd>: open or close the shown tab's filter bar
    /// ([`crate::typing::Filter`], drawn by [`file_pane::filter_row`]).
    ///
    /// Opening it lists the **whole** folder. A filter over a page would hide matches the user has not
    /// scrolled to and show them nothing, which is a worse answer than the one fetch costs — this is
    /// [`Self::apply_reveal`]\'s rule (a row the page has not loaded is loaded before it is revealed)
    /// applied to the rows the needle will match instead. Closing it asks for nothing back: the page
    /// stays whole, and `has_more` being `false` for a folder that is fully listed is the truth.
    ///
    /// [`file_pane::filter_row`]: crate::panels::file_pane::filter_row
    fn toggle_filter(&mut self, slot: PaneSlot) {
        let Some(ix) = self.shown_tab_index(slot) else {
            self.no_directory(Command::FilterCurrent);
            return;
        };
        let opened = {
            let Some(tab) = self.model.tab_at_mut((slot, ix)) else {
                return;
            };
            tab.filter.toggle();
            tab.filter.is_open()
        };
        if opened {
            if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                // The buffer was typing against the unfiltered listing; the bar is the new spelling.
                tab.type_ahead.clear();
            }
            self.list_at(slot, ix, false, true);
        }
    }

    /// Resolve a row **key** and measure the directory it names (§11.2).
    ///
    /// Resolved here and not at the press: the hold fires on the frame after the one that reported
    /// it, and a re-sort, a load-more page or a `DirChanged` reload may have moved the row — or
    /// taken it away. A key that names nothing is a silent no-op, which is the same rule
    /// [`PaneCommand::SelectTab`] follows and the whole reason the gesture is keyed at all.
    fn measure_row_size(&mut self, slot: PaneSlot, key: &str) {
        // §1.8: an archive row's [`Tab::row_abs`] answers the *container*, so a member would be
        // measured as its `.zip`. Archive listings are outside the size cache, and this verb has
        // nothing to do there — the hold never armed on one either (`file_pane::hold_watch`).
        if self.in_archive(slot) {
            return;
        }
        // Design §6's resolver, not a page scan: the hold's `HoldSight` key is a `Tab::row_key`,
        // which `hold_sight` reads off *any* row the order answers — a deep tree directory
        // included. Resolving through [`Tab::row_by_key`] is what makes a 1.5 s hold on
        // `beta/inner` measure `beta/inner` and not silently nothing (or, one frame after a
        // re-sort, the wrong row).
        let found = self
            .shown_tab(slot)
            .and_then(|tab| tab.row_by_key(key).and_then(|entry| tab.row_abs(entry)));
        if let Some(path) = found {
            // The hold means "tell me the size of this *now*": the fresh route, so a clean
            // cached row — however old — never answers in place of a measurement (§11.2's
            // gesture, §11.3's repair).
            self.measure_size_fresh(slot, &path);
        }
    }

    /// Resolve a row **key** to its symlink's absolute target, answering `(name, target)` and caching the answer in the tab's [`Tab::link_targets`].
    ///
    /// The same resolver [`Self::measure_row_size`] follows — `row_by_key`, not a page scan — and the same silent no-op when the key names no row any more: the hold fires on the frame after the one that reported it, and a re-sort or a `DirChanged` reload may have moved the row.
    ///
    /// A row whose target failed to read answers `(name, None)`: the caller says the failure out loud, and the cache keeps it from being re-read every command.
    fn link_target_of(&mut self, slot: PaneSlot, key: &str) -> Option<(String, Option<AbsPath>)> {
        // §1.8's rule, the gate `measure_row_size` opens with: an archive row's `row_abs` is the *container*, and a member has no link target of its own.
        if self.in_archive(slot) {
            return None;
        }
        let found = self.shown_tab(slot).and_then(|tab| {
            let entry = tab.row_by_key(key)?;
            let name = entry.name.clone();
            let path = tab.row_abs(entry)?;
            let cached = tab.link_targets.get(&path).cloned();
            Some((name, path, cached))
        });
        let (name, path, cached) = found?;
        match cached {
            // The resolve pass already answered: `Some(target)` is the target, `None` is the read failure the caller toasts.
            Some(answer) => Some((name, answer)),
            // Unknown so far — the pass has not reached the row, or its budget ran out: resolve synchronously and cache, so the command and the next paint agree.
            None => {
                let target = self.session.symlink_target(&path);
                if let Some(tab) = self.shown_tab_mut(slot) {
                    tab.link_targets.insert(path.clone(), target.clone());
                }
                Some((name, target))
            }
        }
    }

    /// The target-text click's verb: the absolute target onto the clipboard, and a Success toast that says so.
    ///
    /// The text itself leaves as [`Self::pending_copy`] — `run_command` has no [`egui::Context`], and the flush after the dock draw writes it the same frame.
    fn copy_link_target(&mut self, slot: PaneSlot, key: &str) {
        let Some((name, target)) = self.link_target_of(slot, key) else {
            return;
        };
        let Some(target) = target else {
            self.notices.post(
                toast::Level::Warning,
                format!("cannot read the link target of {name}"),
            );
            return;
        };
        self.pending_copy = Some(target.to_string_lossy());
        self.notices.post(
            toast::Level::Success,
            format!("copied the target of {name} to the system clipboard"),
        );
    }

    /// The hold's verb on a symlink row: reveal the target's containing folder in this tab with the target row selected and scrolled — [`Self::reveal_in_parent`]'s whole promise, aimed at the target instead of at the row the press was on.
    fn reveal_link_target(&mut self, slot: PaneSlot, key: &str) {
        let Some((name, target)) = self.link_target_of(slot, key) else {
            return;
        };
        let Some(target) = target else {
            self.notices.post(
                toast::Level::Warning,
                format!("cannot read the link target of {name}"),
            );
            return;
        };
        self.reveal_in_parent(slot, target);
    }

    /// Write the clipboard text a `CopyLinkTarget` left behind, the same frame the command ran in.
    fn flush_pending_copy(&mut self, ctx: &egui::Context) {
        if let Some(text) = self.pending_copy.take() {
            ctx.copy_text(text);
        }
    }

    /// `Folder size` for the menu row and the keyboard: every selected **directory**, deduped by
    /// path (§11.2 — several selected directories are several walks, and one row named twice is one
    /// walk). A file row is skipped because its size is `lstat().st_size` and already painted, and
    /// an empty answer is said out loud: a row that does nothing silently is the bug the menus
    /// already refuse to repeat.
    fn measure_selected_sizes(&mut self, slot: PaneSlot) {
        if self.in_archive(slot) {
            self.notices.post(
                toast::Level::Warning,
                format!(
                    "{}: an archive listing has no directory sizes to measure",
                    Command::FolderSize.label()
                ),
            );
            return;
        }
        let paths: Vec<AbsPath> = match self.shown_tab(slot) {
            None => Vec::new(),
            Some(tab) => {
                let mut seen: BTreeSet<AbsPath> = BTreeSet::new();
                tab.all_rows()
                    .filter(|entry| entry.is_dir && tab.sel.contains(Tab::row_key(entry)))
                    .filter_map(|entry| tab.row_abs(entry))
                    .filter(|path| seen.insert(path.clone()))
                    .collect()
            }
        };
        if paths.is_empty() {
            self.notices.post(
                toast::Level::Warning,
                format!("{}: no directory selected", Command::FolderSize.label()),
            );
            return;
        }
        // The whole selection is one gesture, so the whole selection is one reset: the fresh
        // multi route forgets every path in one `flush()` and starts one walk per path (§11.2).
        self.measure_sizes_fresh(slot, &paths);
    }

    /// The one latch/dedup/track/ask sequence behind both size verbs (§11.2): the cached shortcut
    /// ([`Session::dir_size`], `fresh == false`, what the Size Tree's auto-measure gate uses) or
    /// the deliberate gesture's forget-then-walk pair ([`Session::size_reset`] +
    /// [`Session::dir_size_remeasure`], `fresh == true`, §11.3's repair as a user verb).
    ///
    /// A clean cache row answers synchronously and reaches the rows through
    /// [`Self::resolve_tab_sizes`] — the same seam a page landing uses, not a second copy of the
    /// read — and that shortcut is exactly what a fresh ask must not take, which is why the
    /// gesture ([`Self::measure_size_fresh`], [`Self::measure_sizes_fresh`]) pays the reset
    /// instead. A walk answers with a job, filed on the tab **by id**: that is what lets a second
    /// hold on the same directory be dropped while a hold on its child still overlaps (§11.2's
    /// last bullet), and it is what `JobFinished` clears the wait by — the terminal event names
    /// the job, and only the job distinguishes "this walk is over" from "another one on this tab
    /// is over".
    fn measure_size_ask(&mut self, slot: PaneSlot, path: &AbsPath, fresh: bool) {
        let Some(ix) = self.shown_tab_index(slot) else {
            return;
        };
        if self
            .model
            .tab_at((slot, ix))
            .is_some_and(|tab| tab.pending_size.values().any(|waiting| waiting == path))
        {
            return;
        }
        // §8.4's latch bookkeeping, in the one place that knows an ask happened: when the walk is of
        // a Size Tree tab's **own root**, the auto-measure pass has an outstanding walk to wait for,
        // and an explicit `Folder size` on the root doubles as the user unlatching the pass's
        // refusal ("I know something you don't"). Both halves are why the mark lives here and not at
        // the pass's own call site.
        if let Some(tab) = self.model.tab_at_mut((slot, ix))
            && tab.flat == FlatMode::SizeTree
            && tab.path.host_abs().as_ref() == Some(path)
        {
            tab.tree.allow_remeasure();
            tab.tree.note_root_walk();
        }
        let origin = self.session.next_origin();
        let receipt = if fresh {
            self.session.size_reset(std::slice::from_ref(path));
            self.session.dir_size_remeasure(path, origin)
        } else {
            self.session.dir_size(path, origin)
        };
        match receipt {
            Receipt::Done(_) => self.resolve_tab_sizes(slot, ix),
            Receipt::Running { job, .. } => {
                let tab_id = self.model.tab_at((slot, ix)).map(|tab| tab.id);
                if let Some(info) = self.session.job_info(job) {
                    self.jobs.track(info, Some(slot), tab_id);
                    // The wait is filed **only for a tracked job**, because only a tracked job can
                    // end: `jobs_ui`'s terminal event removes the entry by looking the job up in
                    // `by_origin`, and a job that was never tracked has no entry there — its "wait"
                    // would outlive the walk and hold the door shut for the tab's life. For a Size
                    // Tree that is the auto-measure gate (`asking` reads `pending_size`) never
                    // running again; for `Folder size` it is a dedup that refuses every retry.
                    // An *untracked* job (no `job_info` — the session does not know it) is now
                    // simply not filed: nothing else reads `pending_size` for a job the shell
                    // never tracked, so the old insert bought only the stick.
                    if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                        tab.pending_size.insert(job, path.clone());
                    }
                }
            }
        }
    }

    /// The cache-preferring ask: [`Self::measure_size_ask`] with `fresh == false`, so a clean
    /// cached row answers synchronously. The Size Tree's auto-measure gate (`tick_size_trees`)
    /// and the tab-restore route (`resolve_tab_sizes`) are the callers — the automatic paths
    /// must stay cheap (§10's read-path rule), and only a deliberate gesture forces a re-read.
    fn measure_size(&mut self, slot: PaneSlot, path: &AbsPath) {
        self.measure_size_ask(slot, path, false);
    }

    /// The **fresh** twin of [`Self::measure_size`]: [`Self::measure_size_ask`] with
    /// `fresh == true` — [`Session::size_reset`] forgets the root's chain durably (one `flush()`
    /// fsync — the same price Properties' Recalculate pays, and memory-only caches answer
    /// immediately) and [`Session::dir_size_remeasure`] re-walks with `prune: false`, reseeding
    /// the delta-maintained cache (`size-tree` §8.5's trust-until-next-entry rule, `size-cache`
    /// §11.3's two-step repair). Callers: the hold gesture and the `Folder size` menu rows —
    /// "tell me the size of this *now*" — and the Size Tree's entry rescan
    /// (`SizeTree::take_rescan`), which is no longer the only user of this door.
    ///
    /// Every latch and dedup step is `measure_size`'s, deliberately: the same `allow_remeasure` +
    /// `note_root_walk` bookkeeping (a fresh walk that fails latches exactly like an ordinary one
    /// — the rescan flag was already consumed at the ask frame, so an entry never re-scans in a
    /// loop), the same `pending_size` filing (the gate's `asking` check therefore blocks any
    /// second job while the fresh walk runs, and a `Folder size` hold on the same root cannot
    /// double-ask).
    fn measure_size_fresh(&mut self, slot: PaneSlot, path: &AbsPath) {
        self.measure_size_ask(slot, path, true);
    }

    /// `Folder size` for a **selection** of directories (§11.2's multi route): the same dedup
    /// and latch bookkeeping as [`Self::measure_size_ask`] per path, but one
    /// [`Session::size_reset`] for all of them — a 40-directory selection pays one fsync, not
    /// forty — then one [`Session::dir_size_remeasure`] walk per path, each filed on the tab by
    /// job id exactly like the single-path form.
    fn measure_sizes_fresh(&mut self, slot: PaneSlot, paths: &[AbsPath]) {
        let Some(ix) = self.shown_tab_index(slot) else {
            return;
        };
        // The dedup is `measure_size_ask`'s, per path: a directory the tab is already waiting on
        // gets no second reset, no second walk, and — because it never reaches `waiting` — it is
        // not even re-forgotten while its own walk runs.
        let Some(tab) = self.model.tab_at((slot, ix)) else {
            return;
        };
        let waiting: Vec<AbsPath> = paths
            .iter()
            .filter(|path| !tab.pending_size.values().any(|seen| seen == *path))
            .cloned()
            .collect();
        if waiting.is_empty() {
            return;
        }
        for path in &waiting {
            if let Some(tab) = self.model.tab_at_mut((slot, ix))
                && tab.flat == FlatMode::SizeTree
                && tab.path.host_abs().as_ref() == Some(path)
            {
                tab.tree.allow_remeasure();
                tab.tree.note_root_walk();
            }
        }
        self.session.size_reset(&waiting);
        for path in &waiting {
            let origin = self.session.next_origin();
            match self.session.dir_size_remeasure(path, origin) {
                Receipt::Done(_) => self.resolve_tab_sizes(slot, ix),
                Receipt::Running { job, .. } => {
                    let tab_id = self.model.tab_at((slot, ix)).map(|tab| tab.id);
                    if let Some(info) = self.session.job_info(job) {
                        self.jobs.track(info, Some(slot), tab_id);
                        // Same rule as `measure_size_ask`: the wait is filed only for a tracked
                        // job, because only a tracked job can end and clear it.
                        if let Some(tab) = self.model.tab_at_mut((slot, ix)) {
                            tab.pending_size.insert(job, path.clone());
                        }
                    }
                }
            }
        }
    }

    /// Extract the shown archive (or its selection) into the directory that holds it.
    ///
    /// The conflict policy is the caller's, because `ops::ConflictPolicy` is the engine's own answer
    /// to a collision at the destination and the UI must not invent a second one.
    pub fn extract_here(&mut self, slot: PaneSlot, policy: zenman_core::ops::ConflictPolicy) {
        let Some(tab) = self.shown_tab(slot).cloned() else {
            self.notices
                .post(toast::Level::Warning, "nothing to extract");
            return;
        };
        if !self.in_archive(slot) {
            self.notices.post(
                toast::Level::Warning,
                "extract works on an archive listing — open one first",
            );
            return;
        }
        self.archives_touched = true;
        // The selection's internal paths; nothing selected means the whole container (Go's
        // `sources: []` rule, `api/archive_extract.go:96`).
        let sources: Vec<String> = tab
            .entries
            .entries
            .iter()
            .filter(|e| tab.sel.keys().contains(crate::state::Tab::row_key(e)))
            .map(|e| {
                if e.rel_path.is_empty() {
                    e.name.clone()
                } else {
                    e.rel_path.clone()
                }
            })
            .collect();
        crate::dialogs::extract::start(self, slot, &tab.path, sources, policy);
    }

    /// The selection's absolute **host** paths, in listing order (plan §5.8's display-order fix)
    /// extended over the whole tree: the page's selected rows first, then every opened node's
    /// (design §6 — a deep row is a row the shell can delete, rename and copy, so it must answer
    /// its own path and not be silently dropped from the batch).
    pub(crate) fn selection_abs(&self, slot: PaneSlot) -> Vec<AbsPath> {
        let Some(tab) = self.shown_tab(slot) else {
            return Vec::new();
        };
        tab.all_rows()
            .filter(|entry| tab.sel.contains(Tab::row_key(entry)))
            .filter_map(|entry| tab.row_abs(entry))
            .collect()
    }

    /// The selection's paths in the pane's own store, in listing order — the clipboard/drag
    /// currency: host rows give host paths, archive rows give the **member** path, never the
    /// container.
    ///
    /// The walk is [`Tab::all_rows`], not the page (design §6): "in listing order" therefore
    /// promises *page rows in listing order, then opened-node children in key order* — parents
    /// before their own children, which is the order a paste or a recursive copy wants anyway, and
    /// deterministic because both halves are. This is the one function the `Copy`/`Cut`/drag
    /// chords pay, and it is why a deep selection copies the deep file and not the root.
    pub(crate) fn selection_fs(&self, slot: PaneSlot) -> Vec<FsPath> {
        let Some(tab) = self.shown_tab(slot) else {
            return Vec::new();
        };
        tab.all_rows()
            .filter(|entry| tab.sel.contains(Tab::row_key(entry)))
            .filter_map(|entry| tab.row_fs(entry))
            .collect()
    }

    /// The key of the only selected row — `None` when none or several are selected, **or when the
    /// key names no row the tab can resolve** (a row the listing has already dropped). The one
    /// question the selection answers for single-row activation and for Go's `-inside` chords.
    ///
    /// It replaced a *listing index*: the index answer could not name a deep tree row at all, and
    /// the callers that needed an index now go through the key-carrying `PaneCommand` (design §6),
    /// so the key is the one spelling every caller can use — page row or tree row alike.
    fn single_selected_key(&self, slot: PaneSlot) -> Option<String> {
        let tab = self.shown_tab(slot)?;
        if tab.sel.len() != 1 {
            return None;
        }
        let key = tab.sel.keys().iter().next()?;
        tab.row_by_key(key).is_some().then(|| key.clone())
    }

    /// The one selected row when it is a directory — Go's `getSelectedDir()`
    /// (`keyboard.js:139-150`), which demands *exactly one* selection for the `-inside` chords. The
    /// row's own path, so a member directory answers the member and not its container, and a deep
    /// tree directory answers the deep folder (`single_selected_key` resolves through
    /// [`Tab::row_by_key`]).
    fn single_selected_dir(&self, slot: PaneSlot) -> Option<FsPath> {
        let key = self.single_selected_key(slot)?;
        let tab = self.shown_tab(slot)?;
        let entry = tab.row_by_key(&key)?;
        if !entry.is_dir {
            return None;
        }
        tab.row_fs(entry)
    }

    pub(crate) fn nothing_selected(&mut self, what: &str) {
        self.notices
            .post(toast::Level::Warning, format!("{what}: nothing selected"));
    }

    /// Hand the engine's queue to the **system** clipboard as one block of paths.
    ///
    /// This is not a convenience feature, it is the only way the paste chord exists. `egui-winit`
    /// translates <kbd>Ctrl</kbd>+<kbd>V</kbd> into [`egui::Event::Paste`] *and retires the key press*,
    /// but pushes the event only when its own read of the system clipboard yielded text
    /// (`egui-winit/src/lib.rs:1515-1580,3126-3140`) — so a shell that keeps its clipboard inside the
    /// engine, as this one does, gets <kbd>Ctrl</kbd>+<kbd>C</kbd> (pushed unconditionally) and a
    /// <kbd>Ctrl</kbd>+<kbd>V</kbd> that arrives as *nothing at all* over an empty system clipboard. The
    /// browser original never had the problem: its paste was a `keydown` handler
    /// (`zen-man/frontend/js/keyboard.js:223`, `'paste': () => triggerPaste()`) that never looked at the
    /// clipboard either. Writing the queue here is what closes that gap — a queue this shell can paste is
    /// a queue the system clipboard carries, so the chord always arrives whenever there is anything to
    /// paste.
    ///
    /// The payload is the queue the *engine* holds (`ClipScope::Inside` has already expanded a
    /// directory into its children, an archive row is spelled `host.zip/member`), which is both what
    /// `Clipboard::items` documents and the same block [`Self::copy_lines`] writes for
    /// <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>C</kbd>. Nothing reads it back: `Command::Paste` pastes the
    /// engine's queue and ignores the string (see `tests/keymap.rs`), so a later external write to the
    /// clipboard cannot change what this shell pastes.
    fn echo_queue_to_clipboard(&self, ctx: &egui::Context) {
        let lines = self.session.clipboard_with(|clip| {
            clip.items
                .iter()
                .map(|item| item.path.to_string())
                .collect::<Vec<_>>()
        });
        if let Some(lines) = lines.filter(|lines| !lines.is_empty()) {
            ctx.copy_text(lines.join("\n"));
        }
    }

    /// Put `lines` on the clipboard as one block — Go's `navigator.clipboard.writeText`
    /// (`context-menu.js:582-591`), which joined with a newline and then **added** one. The trailing
    /// newline is the one part worth losing: pasted into a shell or an editor it is a blank line, a
    /// dangling argument, or an empty segment at the end of the last name. The separator stays.
    ///
    /// egui's way out is the `CopyText` output command, which the shell's backend answers. An empty
    /// block is the loud no-op, never silence.
    pub(crate) fn copy_lines(&mut self, lines: &[String], ctx: &egui::Context) {
        let text = lines.join("\n");
        if text.is_empty() {
            self.nothing_selected("copy");
        } else {
            ctx.copy_text(text);
        }
    }

    /// Run one **folder menu** row against the folder it was opened over — the third front end on
    /// [`Self::dispatch`]'s table (plan **D7**). The chord has no path to name, so the menu supplies
    /// one; Go spelled the same difference as `data-target-path` (`context-menu.js:636-656`).
    ///
    /// Every other command is a row [`crate::menus::folder_menu`] does not draw, and is refused here
    /// rather than run against the pane's selection by accident.
    fn dispatch_folder(
        &mut self,
        slot: PaneSlot,
        command: Command,
        folder: &FsPath,
        ctx: &egui::Context,
    ) {
        match command {
            // Go's `open-path-in-new-tab` → `createTab(paneId, targetPath)` (`:636-638`): a *new*
            // tab, not the navigation a left-click on the same chip does.
            Command::OpenInNewTab => {
                self.open_tab(slot, folder.clone());
            }
            Command::CopyPath | Command::CopyName => {
                let named = command == Command::CopyName;
                self.copy_lines(&[folder_text(folder, named)], ctx);
            }
            // §11.2's verb, aimed at the chip. The row is drawn by `menus::folder_menu` because the
            // chip *names a directory*, and `measure_size` takes a path rather than a row, so the
            // target really is the chip and not the selection — which is what e81b9e1's comment
            // promised and this dispatcher did not do (review finding 3: the click fell through to
            // the refusal below and toasted “Folder size: not a folder command”).
            //
            // An archive chip is the refusal that stays: a member's `FsPath::host_abs` is the
            // *container*, whose size is `st_size` and already painted, and §1.8 keeps members out
            // of the cache. `menus::folder_menu` greys the row out there (`measurable`); this is the
            // same rule on the way in, said silently because a greyed row that is somehow clicked
            // must not start a walk of the wrong thing.
            Command::FolderSize => {
                if !folder.store.is_archive()
                    && let Some(abs) = folder.host_abs()
                {
                    // The chip's click is a deliberate gesture, so it is the fresh route like
                    // the hold and the selection row (§11.2).
                    self.measure_size_fresh(slot, &abs);
                }
            }
            other => self.notices.post(
                toast::Level::Warning,
                format!("{}: not a folder command", other.label()),
            ),
        }
    }

    /// Run one **tab menu** row against the tab it was opened over — the fourth front end on
    /// [`Self::dispatch`]'s table (plan **D7**). [`Command::CloseTab`] and its neighbours normally
    /// answer for the pane's *shown* tab; here they name the tab under the cursor, which is the whole
    /// point of the menu. Every other command is a row [`crate::menus::tab_menu`] does not draw, and is
    /// refused here rather than run against the shown tab by accident.
    fn dispatch_tab(&mut self, slot: PaneSlot, command: Command, id: TabId, ctx: &egui::Context) {
        let Some(tab) = self
            .model
            .panes
            .get(&slot)
            .and_then(|pane| pane.tabs.iter().find(|tab| tab.id == id))
        else {
            self.notices.post(
                toast::Level::Warning,
                format!("{}: that tab is gone", command.label()),
            );
            return;
        };
        // Read what the verbs need first: the match below needs `&mut self`, and a menu can
        // have been drawn against a tab that closed before the click landed.
        let path = tab.path.clone();
        match command {
            Command::CloseTab => self.run_command(slot, PaneCommand::CloseTab(id)),
            Command::DuplicateTab => self.duplicate_tab(slot, id),
            Command::CopyPath | Command::CopyName => {
                let named = command == Command::CopyName;
                self.copy_lines(&[folder_text(&path, named)], ctx);
            }
            other => self.notices.post(
                toast::Level::Warning,
                format!("{}: not a tab command", other.label()),
            ),
        }
    }

    /// Go's `duplicateTab` (`tabs.js:365-367`): the copy opens **beside** its original — a browser's
    /// rule, and the reason the tab colour runs [`crate::panels::tab_bar::runs`] stays legible.
    ///
    /// The original's position is resolved from `id` here, at apply time: the insert below needs the
    /// pane mutably, and the menu can have been drawn against a tab that closed before the click landed
    /// — which is a notice, never a copy of some other tab.
    fn duplicate_tab(&mut self, slot: PaneSlot, id: TabId) {
        let new_id = self.model.next_tab_id();
        let read = self.model.panes.get(&slot).and_then(|pane| {
            pane.tabs
                .iter()
                .position(|tab| tab.id == id)
                .map(|ix| (pane.tabs[ix].duplicate(new_id), ix))
        });
        let Some((copy, ix)) = read else {
            self.notices.post(
                toast::Level::Warning,
                format!("{}: that tab is gone", Command::DuplicateTab.label()),
            );
            return;
        };
        let Some(pane) = self.model.panes.get_mut(&slot) else {
            return;
        };
        // `ix + 1`, clamped: a pane whose last tab was duplicated has its copy last, and a pane that
        // lost tabs in between cannot be indexed past its own length.
        let inserted_at = (ix + 1).min(pane.tabs.len());
        pane.tabs.insert(inserted_at, copy);
        // The copy is shown, and the tab it came from drops the highlight it owned by being shown.
        pane.show_clearing_residue(new_id);
        // The duplicate lists for itself — the same hand-over [`Self::open_tab`] makes for an
        // appended tab, and the reason the new tab is not an empty page forever.
        self.list_at(slot, inserted_at, false, false);
    }

    /// [`Self::dispatch`]'s route, for a caller that clicked on nothing: the verb answers for the
    /// pane's **shown** tab — the same id [`Self::close_shown_tab`] takes, under the same empty-pane
    /// guard (a pane with no tab toasts, it does not underflow).
    fn duplicate_shown_tab(&mut self, slot: PaneSlot) {
        let Some(pane) = self.model.panes.get(&slot) else {
            return;
        };
        if pane.tabs.is_empty() {
            self.nothing_selected("duplicate tab");
            return;
        }
        let ix = pane.active.min(pane.tabs.len() - 1);
        let id = pane.tabs[ix].id;
        self.duplicate_tab(slot, id);
    }

    fn no_directory(&mut self, command: Command) {
        self.notices.post(
            toast::Level::Warning,
            format!("{}: this tab lists no local directory", command.label()),
        );
    }

    // --------------------------------------------------------------------------- dialogs (10c)

    /// Put a modal up. The context menu comes down first: two foreground layers that both answer the
    /// pointer is how step 10b's overlapping-rect repaint was born, and a dialog is modal in Go's own
    /// sense — `window.prompt` took the whole page down with it.
    pub(crate) fn open_dialog(&mut self, dialog: dialogs::Dialog) -> bool {
        if self.dialogs.is_open() {
            self.notices
                .post(toast::Level::Warning, "a dialog is already open");
            return false;
        }
        self.menu = None;
        self.context_request = None;
        self.dialogs.open(dialog)
    }

    /// The loaded listing's names — the fast "that name is taken" list the prompts show. The engine's
    /// guard stays the authority; this only saves a round trip on the common case.
    fn shown_names(&self, slot: PaneSlot) -> Vec<String> {
        self.shown_tab(slot)
            .map(|tab| {
                tab.entries
                    .entries
                    .iter()
                    .map(|entry| entry.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Go's `prompt('Enter new folder name:', 'New Folder')` (`context-menu.js:548-549`).
    fn open_new_folder_prompt(&mut self, slot: PaneSlot) {
        self.name_prompt_slot = Some(slot);
        let mut prompt = Prompt::new(
            DialogKind::NewFolder { slot },
            "New folder",
            "Enter new folder name:",
            "New Folder",
            "Create",
            Validation::Name,
        );
        prompt.taken = self.shown_names(slot);
        prompt.select = Some("New Folder".len());
        self.open_dialog(dialogs::Dialog::Prompt(prompt));
    }

    /// The `New file` prompt — the folder prompt's twin, same card, same validator. **No Go
    /// equivalent** — Go's background menu created folders only.
    fn open_new_file_prompt(&mut self, slot: PaneSlot) {
        self.name_prompt_slot = Some(slot);
        const INITIAL: &str = "untitled.txt";
        let mut prompt = Prompt::new(
            DialogKind::NewFile { slot },
            "New file",
            "Enter new file name:",
            INITIAL,
            "Create",
            Validation::Name,
        );
        prompt.taken = self.shown_names(slot);
        // The base name, extension excluded — the same rule [`crate::state::base_name_len`] encodes
        // for the in-cell rename, so the two prompts select their default the same way.
        prompt.select = Some(base_name_len(INITIAL));
        self.open_dialog(dialogs::Dialog::Prompt(prompt));
    }

    /// Go's `triggerChmod` prompt (`context-menu.js:475-490`), message and default included. Go
    /// seeded it with the literal `'755'`; the port seeds it with the selected row's **own** mode, in
    /// the octal spelling [`ChmodReq`] logs, because a prompt that lies about the current state is the
    /// kind of thing that changes a permission by accident.
    fn open_chmod_prompt(&mut self, slot: PaneSlot) {
        let paths = self.selection_abs(slot);
        if paths.is_empty() {
            self.nothing_selected("change permissions");
            return;
        }
        let seed = self
            .shown_tab(slot)
            .and_then(|tab| {
                // `all_rows`: the prompt seeds with the selected row's own mode, and a deep
                // tree row has one just as a page row has — the same §6 rule the paths above
                // already follow.
                tab.all_rows()
                    .find(|entry| tab.sel.contains(Tab::row_key(entry)))
            })
            .map(|entry| octal_text_of(&entry.mode))
            .unwrap_or_else(|| "755".to_string());
        let mut prompt = Prompt::new(
            DialogKind::Chmod { slot, paths },
            "Change permissions",
            format!(
                "Changing permissions for {} item(s).\n\
                 Common Permissions:\n\
                 \u{20}755 - Read/Write/Exec for owner, Read/Exec for others (Standard for folders & scripts)\n\
                 \u{20}644 - Read/Write for owner, Read-only for others (Standard for files)\n\
                 \u{20}700 - Full access for owner only (Private folders & scripts)\n\
                 \u{20}600 - Read/Write for owner only (Private configuration & keys)\n\
                 \u{20}777 - Full public access (Insecure)\n\
                 \n\
                 Enter 3 or 4-digit octal permissions:",
                // The count is the *selection*, which is what Go printed (`selectedPaths.size`).
                self.selection_abs(slot).len()
            ),
            seed.clone(),
            "Apply",
            Validation::Octal,
        );
        prompt.select = Some(seed.len());
        self.open_dialog(dialogs::Dialog::Prompt(prompt));
    }

    /// Plan **D6**'s question, in Go's copy (`context-menu.js:507`) with the part a browser `confirm`
    /// could not carry: *which* paths, and what "permanently" costs.
    fn open_permanent_delete_confirm(&mut self, slot: PaneSlot) {
        let paths = self.selection_abs(slot);
        if paths.is_empty() {
            self.nothing_selected("delete permanently");
            return;
        }
        let count = paths.len();
        let named = named_summary(&paths);
        let confirm = Confirm::new(
            DialogKind::PermanentDelete { slot, paths },
            // The heading is not the button's wording: two nodes with one label is a menu the mouse
            // cannot aim at (`get_by_label` refuses the ambiguity — and so does a screen reader).
            "Permanent delete",
            format!("Are you sure you want to permanently delete these {count} item(s)?"),
            vec![
                named,
                "The data is not recoverable. Nothing goes to the trash.".to_string(),
            ],
            // Safe answer first: `fresh` focuses the first button, so <kbd>Enter</kbd> and
            // <kbd>Escape</kbd> both leave the bytes alone. Go's `confirm` defaulted to OK, i.e. to
            // destroying them — a §6.2-class deviation, recorded in the step-10c log.
            vec![
                ConfirmButton::new("Cancel", Choice::Cancel),
                ConfirmButton::danger("Delete permanently", Choice::Ok),
            ],
        );
        self.open_dialog(dialogs::Dialog::Confirm(confirm));
    }

    /// Quick find's `Delete Found` question. Go asked it once, with one answer, in a browser
    /// `confirm` that could only say OK or Cancel (`quick-find.js:799`) — and its OK was
    /// `os.RemoveAll`. The port keeps the count and the names Go showed and adds the answer Go could
    /// not carry: the trash. Safe button first, so <kbd>Enter</kbd> and <kbd>Escape</kbd> both leave
    /// the bytes alone (`Confirm`'s rule, and the reason the card exists).
    fn open_found_delete_confirm(&mut self, slot: PaneSlot, paths: Vec<AbsPath>) {
        if paths.is_empty() {
            self.nothing_selected("delete");
            return;
        }
        let count = paths.len();
        let named = named_summary(&paths);
        let confirm = Confirm::new(
            DialogKind::DeleteFound { slot, paths },
            "Delete found",
            format!("Are you sure you want to delete these {count} matched item(s)?"),
            vec![
                named,
                "The list is every match of the current query, not the rows on screen.".to_string(),
            ],
            vec![
                ConfirmButton::new("Cancel", Choice::Cancel),
                ConfirmButton::new("Move to trash", Choice::Ok),
                ConfirmButton::danger("Delete permanently", Choice::Permanent),
            ],
        );
        self.open_dialog(dialogs::Dialog::Confirm(confirm));
    }

    /// Go's paste conflict (`context-menu.js:306` / `:379`) was a two-way *merge* `confirm`; the port
    /// asks the question core can actually answer, in Go's wording, and re-runs the paste
    /// with the chosen [`ConflictPolicy`] instead of the silent `DEFAULT` skip.
    ///
    /// The question names what is in the way, because the answers do different things to a
    /// **folder** than they do to a file: `Overwrite` folds two folders together and replaces only the
    /// files that share a name, while `Skip` and the renames keep the two folders apart. Go's card could not
    /// say that, because merging was the one answer it had (`api/ops.go:257-262`).
    ///
    /// A **same-place** collision — every queued source already sits in the destination — is asked
    /// differently: the entry *is* what is there, so there is nothing to overwrite and the card says
    /// "already here" without the Overwrite button (core answers Skip and the renames honestly;
    /// brief C's `CoreError::SamePlace` is what an Overwrite answer would arrive as).
    fn open_paste_conflict_confirm(
        &mut self,
        slot: PaneSlot,
        dest: AbsPath,
        mode: Option<PasteMode>,
        sources: Vec<FsPath>,
        conflicts: Vec<Collision>,
    ) {
        let queued = self.paste_sources(&sources);
        let same_place = !queued.is_empty()
            && queued.iter().all(|src| {
                src.parent()
                    .is_some_and(|parent| parent == FsPath::from_abs(dest.clone()))
            });
        let folders: Vec<&str> = conflicts
            .iter()
            .filter(|c| c.is_dir)
            .map(|c| c.name.as_str())
            .collect();
        let files: Vec<&str> = conflicts
            .iter()
            .filter(|c| !c.is_dir)
            .map(|c| c.name.as_str())
            .collect();
        let here = if same_place { "here" } else { "there" };
        let named = |list: &[&str]| {
            let all = list.join(", ");
            match list.len() {
                1 => format!("Folder \"{all}\" is already {here}."),
                _ => format!("{} folders are already {here}: {all}.", list.len()),
            }
        };
        let question = match (folders.is_empty(), files.is_empty()) {
            (false, true) => named(&folders),
            (true, false) => match files.len() {
                1 if same_place => format!("Entry \"{}\" is already here.", files[0]),
                1 => format!("Entry \"{}\" already exists at the destination.", files[0]),
                _ if same_place => {
                    format!(
                        "{} entries are already here: {}.",
                        files.len(),
                        files.join(", ")
                    )
                }
                _ => format!(
                    "{} entries already exist at the destination: {}.",
                    files.len(),
                    files.join(", ")
                ),
            },
            _ => format!(
                "{} Folder(s) \"{}\" already exist at the destination.",
                named(&folders),
                files.join(", ")
            ),
        };
        let detail = if folders.is_empty() {
            if same_place {
                vec![
                    "Skip leaves it exactly where it is. Smart rename places it beside itself as \"name-1\"."
                        .to_string(),
                ]
            } else {
                vec![
                    "Skip keeps what is there. Smart rename keeps both as \"name-1\". Overwrite replaces it."
                        .to_string(),
                ]
            }
        } else if same_place {
            vec![
                format!("Into: {}", dest.to_string_lossy()),
                "Skip leaves both folders alone. Smart rename keeps them apart as \"name-1\"."
                    .to_string(),
            ]
        } else {
            vec![
                format!("Into: {}", dest.to_string_lossy()),
                "Skip leaves both folders alone. Smart rename keeps them apart as \"name-1\". \
                  Overwrite merges the folders and replaces the files whose names match."
                    .to_string(),
            ]
        };
        let mut buttons = vec![
            ConfirmButton::new("Skip", Choice::Skip),
            ConfirmButton::new("Smart rename", Choice::AutoRename),
        ];
        // A typed rename answers one collision by naming it; with several the text could only
        // serve one of them, so Smart rename (`name-1` for each) covers the set instead.
        if conflicts.len() == 1 {
            buttons.push(ConfirmButton::new("Rename…", Choice::Rename));
        }
        if !same_place {
            // Clobbering an entry onto itself — the very folder that holds it — has nothing to
            // mean, so the same-place card does not offer the button.
            buttons.push(ConfirmButton::danger("Overwrite", Choice::Overwrite));
        }
        buttons.push(ConfirmButton::new("Cancel", Choice::Cancel));
        let confirm = Confirm::new(
            DialogKind::PasteConflict {
                slot,
                dest,
                mode,
                sources,
            },
            "Resolve conflict",
            question,
            detail,
            buttons,
        );
        self.open_dialog(dialogs::Dialog::Confirm(confirm));
    }

    /// The paste's sources as the engine will see them: a drag names its own, a clipboard route
    /// carries none and the live clipboard answers for it (the `run_paste_with` contract).
    #[must_use]
    fn paste_sources(&self, sources: &[FsPath]) -> Vec<FsPath> {
        if sources.is_empty() {
            self.session
                .clipboard()
                .map_or(Vec::new(), |clip| clip.paths())
        } else {
            sources.to_vec()
        }
    }

    /// The conflict card's `Rename…` answer: the name dialog, prefilled with the first free
    /// suffixed name the engine can offer ([`first_suffixed_free`]), holding the pending paste in
    /// its own [`DialogKind`] — the same data the card carried, because the paste now waits on
    /// this dialog instead of on the pane that started it.
    fn open_paste_rename_prompt(
        &mut self,
        slot: PaneSlot,
        dest: AbsPath,
        mode: Option<PasteMode>,
        sources: Vec<FsPath>,
    ) {
        let queued = self.paste_sources(&sources);
        let Some(colliding) = self
            .paste_conflicts(&dest, &queued)
            .first()
            .map(|hit| hit.name.clone())
        else {
            // The state turned over while the card was up — the name that was in the way is free,
            // so there is nothing left for this dialog to ask and nothing that may run.
            self.notices
                .post(toast::Level::Info, "paste: nothing is in the way anymore");
            return;
        };
        let initial =
            first_suffixed_free(&dest, &colliding).unwrap_or_else(|| format!("{colliding}-1"));
        let mut prompt = Prompt::new(
            DialogKind::PasteRename {
                slot,
                dest,
                mode,
                sources,
            },
            "Rename and paste",
            format!("\"{colliding}\" is already in this folder — paste it under a new name:"),
            initial,
            "Paste",
            Validation::Name,
        );
        prompt.taken_error = Some("\"{name}\" is already in this folder".to_string());
        // The base name, extension excluded — the new-file prompt's selection rule, same helper.
        prompt.select = Some(base_name_len(prompt.buffer.as_str()));
        self.open_dialog(dialogs::Dialog::Prompt(prompt));
    }

    /// The paste-rename card's "is this name taken?" list, asked of the engine every frame:
    /// the UI may not stat the destination itself (the `source_guards` gate), and a list frozen
    /// when the card opened could not answer what the user has just typed. `Session::name_taken`
    /// is the seam core provides for exactly this question; core re-checks again on the paste
    /// itself, so a race costs at most one refused frame.
    fn refresh_paste_rename_taken(&mut self) {
        if let Some(Dialog::Prompt(prompt)) = self.dialogs.active_mut()
            && let DialogKind::PasteRename { dest, .. } = &prompt.kind
        {
            let typed = prompt.buffer.trim().to_string();
            if prompt.taken_probe == typed {
                return;
            }
            prompt.taken_probe = typed.clone();
            prompt.taken = if self.session.name_taken(dest, &typed) {
                vec![typed]
            } else {
                Vec::new()
            };
        }
    }

    /// Act on one activated row: a directory navigates its pane, a file takes the desktop open
    /// (Go's `executeItemAction`). Shared by quick-find and the Search Manager, so both dialogs answer
    /// through the same seam as the chords and the menus rather than reaching for the engine.
    fn activate_path(&mut self, slot: PaneSlot, path: AbsPath, is_dir: bool) {
        if is_dir {
            self.navigate_shown(slot, FsPath::from_abs(path));
        } else {
            // The D6 branch-and-print convention, same as `open_paths` for a
            // selection: files go to the desktop opener, every failure toasts on its
            // own, and a directory the report re-routes still navigates.
            let paths = vec![path];
            match self.session.open_paths(&paths) {
                Ok(report) => {
                    if let Some(dir) = report.navigated.first() {
                        self.navigate_shown(slot, FsPath::from_abs(dir.clone()));
                    }
                    for (path, e) in &report.failed {
                        self.notices.post(
                            toast::Level::Error,
                            format!("open {}: {}", path.as_path().display(), e.user_message()),
                        );
                    }
                }
                Err(e) => self.toast_error("open", e),
            }
        }
    }

    /// Reveal one row in the folder that holds it — Go's `executeItemAction(…, 'reveal')`, which
    /// `quick-find.js:321-325` hangs on the result row's right-click and `context-menu.js:690-698` on
    /// the search menu's `Open Containing Folder`: navigate to the parent, make the row the selection,
    /// scroll onto it.
    fn reveal_in_parent(&mut self, slot: PaneSlot, path: AbsPath) {
        let Some(parent) = self.arm_reveal(slot, &path) else {
            return;
        };
        self.navigate_shown(slot, parent);
    }

    /// The same, in a tab of its own — Go's `reveal-search-result-new-tab` (`:700-707`), which calls
    /// `createTab(…, parentDir)` and then `switchTab`. [`Self::open_tab`] does both and lists the new
    /// tab, so all that is left is the promise, which names the *tab that is now shown*.
    fn reveal_in_new_tab(&mut self, slot: PaneSlot, path: AbsPath) {
        let Some(parent) = self.arm_reveal(slot, &path) else {
            return;
        };
        self.open_tab(slot, parent);
    }

    /// Promise the reveal, and answer the question both verbs ask first: which folder has to be
    /// listed. `None`, with a toast, for a path with no parent — the filesystem root, which is a row
    /// the index can hand back.
    #[must_use]
    fn arm_reveal(&mut self, slot: PaneSlot, path: &AbsPath) -> Option<FsPath> {
        let Some(parent) = path.parent() else {
            self.notices.post(
                toast::Level::Warning,
                format!("reveal: {} has no parent folder", path.to_string_lossy()),
            );
            return None;
        };
        self.reveal = Some(Reveal {
            slot,
            path: path.clone(),
            widened: false,
        });
        Some(FsPath::from_abs(parent))
    }

    /// The second half of a reveal, once per frame: when the pane's listing carries the promised row,
    /// select it and ask the scroller to bring it on screen. A row that has no listing to live in — a
    /// pane that failed, moved on, or never had it — drops the promise quietly, which is what Go's
    /// `setTimeout(…, 150)` did when its query for the row came back empty.
    fn apply_reveal(&mut self) {
        let Some(reveal) = self.reveal.clone() else {
            return;
        };
        let Some(name) = reveal
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            self.reveal = None;
            return;
        };
        // Read the pane, then act on it: widening the page needs `&mut self`, which no borrow of the
        // tab may span.
        enum Step {
            /// The listing this row belongs to has not arrived.
            Wait,
            /// Nothing to reveal any more.
            Gone,
            /// The row is past the page: read the whole directory, once.
            Widen,
            /// The row, as its listing index.
            Here(usize),
        }
        let step = match self
            .model
            .panes
            .get(&reveal.slot)
            .and_then(|pane| pane.active_tab())
        {
            None => Step::Gone,
            Some(tab) if tab.error.is_some() => Step::Gone,
            // The tab has been steered somewhere else (the user, or a `DirChanged` reload of another
            // directory): this row is not what that pane is looking at.
            Some(tab) if !lists_parent(tab, &reveal.path) => Step::Gone,
            // The rows on screen are still the *previous* directory's.
            Some(tab) if tab.entries.path != tab.path => Step::Wait,
            Some(tab) => match row_named(tab, &name) {
                Some(ix) => Step::Here(ix),
                // A paged listing is the one case the shell can fix: the pane's own
                // `Load all items` verb is the call, and it is made once.
                None if tab.has_more && !reveal.widened => Step::Widen,
                None => Step::Gone,
            },
        };
        match step {
            Step::Wait => {}
            Step::Gone => self.reveal = None,
            Step::Widen => {
                if let Some(ix) = self
                    .model
                    .panes
                    .get(&reveal.slot)
                    .map(|pane| pane.active.min(pane.tabs.len().saturating_sub(1)))
                {
                    self.list_at(reveal.slot, ix, false, true);
                }
                if let Some(pending) = self.reveal.as_mut() {
                    pending.widened = true;
                }
            }
            Step::Here(ix) => {
                self.reveal = None;
                let Some(tab) = self.tab_mut_of(reveal.slot) else {
                    return;
                };
                let Some(entry) = tab.entries.entries.get(ix) else {
                    // The page turned over between the read and the write. Nothing is owed: the row
                    // was there a moment ago and a reload will say where it is now.
                    return;
                };
                // A folded group has no row on screen to reveal, so the reveal opens it (Go's flat
                // listing had nothing to open).
                let group = crate::panels::file_pane::group_of(entry);
                tab.collapsed_groups.remove(&group);
                let key = crate::state::Tab::row_key(entry).to_string();
                tab.sel.select_key(&key);
                // The scroller wants the *visual* row: the entry's index plus every group header in
                // front of it. `RowOrder` owns its data, so it does not keep the tab borrowed.
                let order = RowOrder::build(tab);
                if let Some(row) = (0..order.len()).find(|row| order.entry_ix(*row) == Some(ix)) {
                    tab.scroll.jump_to_row = Some(row);
                }
            }
        }
    }

    /// Turn a dialog answer into the command it stands for (plan §4.1). Called after the draw, like
    /// the pane commands, so a dialog can never mutate state another pane is painting from.
    pub fn answer(&mut self, answer: Answer) {
        // Step 14b: batch rename and the action editor answer themselves; both carry their subject.
        if let Answer::Batch { kind, outcome } = answer {
            if let (
                DialogKind::BatchRename { slot },
                crate::dialogs::BatchOutcome::Apply {
                    rows,
                    rules,
                    policy,
                },
            ) = (kind, outcome)
            {
                self.apply_batch_rename(slot, rows, rules, policy);
            }
            return;
        }
        if let Answer::Action { outcome, .. } = answer {
            // The only thing the card answers by itself is its dismissal; Save / Test run / Move /
            // Delete are requests, so the card survives them (`action_editor::drain`).
            match outcome {
                crate::dialogs::ActionOutcome::Closed => {}
            }
            return;
        }
        if let Answer::Button {
            kind: DialogKind::DeleteWorkspace { name },
            choice,
        } = &answer
        {
            if matches!(choice, Choice::Ok) {
                self.delete_workspace(name);
            }
            return;
        }
        // The Search Manager's closing answers (a row, or the dismissal); its non-closing requests
        // are drained by `search_manager::drain`.
        if let Answer::Index { outcome, .. } = answer {
            match outcome {
                crate::dialogs::IndexOutcome::Activate { slot, path, is_dir } => {
                    self.activate_path(slot, path, is_dir);
                }
                crate::dialogs::IndexOutcome::Reveal { slot, path } => {
                    self.reveal_in_parent(slot, path);
                }
                crate::dialogs::IndexOutcome::RevealInNewTab { slot, path } => {
                    self.reveal_in_new_tab(slot, path);
                }
                crate::dialogs::IndexOutcome::Closed { rebuild } => {
                    // Escape is Go's `closeSearchManager`: the rebuild it started is cancelled, so a
                    // dismissed dialog never leaves a walk running behind the shell.
                    if rebuild.is_some() {
                        // `true` when a rebuild really was running; a finished one needs nothing more.
                        let _ = self.session.index_cancel();
                    }
                }
            }
            return;
        }
        // The quick-find answers act on the engine directly (they carry their own subject);
        // the prompt/confirm surface below is the button-answered half.
        if let Answer::Quick { outcome, .. } = answer {
            match outcome {
                crate::dialogs::QuickOutcome::Activate { slot, path, is_dir } => {
                    self.activate_path(slot, path, is_dir);
                }
                crate::dialogs::QuickOutcome::Closed { job, .. } => {
                    // Close/teardown honesty: cancel what is still walking (prefer the lane's own
                    // job — a promoted deferred request is not the one the dialog remembered),
                    // and forget the window, so the next open is not throttled by this session.
                    if let Some(job) = self.session.live_search().or(job) {
                        self.session.cancel(job);
                    }
                    self.session.drop_pending_search();
                    self.session.reset_search_throttle();
                }
                crate::dialogs::QuickOutcome::DeleteFound { slot, paths } => {
                    // Go deleted on one browser `confirm` whose only yes was the permanent one
                    // (`quick-find.js:799`); the port hands the question to the same card the context
                    // menu's two destructive rows use, which is why this dialog had to close first —
                    // the stack holds one modal, and the *bytes* wait for the answer.
                    self.open_found_delete_confirm(slot, paths);
                }
                crate::dialogs::QuickOutcome::Reveal { slot, path } => {
                    self.reveal_in_parent(slot, path);
                }
                crate::dialogs::QuickOutcome::RevealInNewTab { slot, path } => {
                    self.reveal_in_new_tab(slot, path);
                }
            }
            return;
        }
        let kind = answer.kind().clone();
        let choice = answer.choice();
        let text = match &answer {
            Answer::Text { text, .. } => text.trim().to_string(),
            Answer::Button { .. }
            | Answer::Quick { .. }
            | Answer::Index { .. }
            | Answer::Batch { .. }
            | Answer::Action { .. } => String::new(),
        };
        match kind {
            // The quick-find answer ran above; this arm only keeps the match total.
            DialogKind::QuickFind { .. } => {}
            // Properties is informational except for one verb: `Recalculate` (§11.3) is the same
            // two-step repair the hold and the `Folder size` rows now ask for — `Session::dir_size_fresh`
            // forgets the key, its subtree and its ancestor chain, then re-walks with `prune: false`
            // (§8.7), which is the walk that can re-measure a directory whose *children* have
            // rows; the card is the route that never had a cached answer to hide behind.
            // Everything else about the card is a dismissal, which changes nothing.
            DialogKind::Properties {
                slot,
                subject: Some(abs),
                ..
            } => {
                if choice == Choice::Recalculate {
                    crate::dialogs::properties::recalculate(self, slot, abs);
                }
            }
            // A file's or a member's card has no verb to route (archive sizes are §17.2), which is
            // what `subject: None` means.
            DialogKind::Properties { .. } => {}
            // The Search Manager's answers ran above; its requests are drained by the dialog module.
            DialogKind::SearchManager { .. } => {}
            // Batch rename and the action editor ran above; a *cancelled* workspace delete is the
            // only thing that reaches this match from 14b, and it changes nothing.
            DialogKind::BatchRename { .. } | DialogKind::ActionEditor { .. } => {}
            // The Quick Launch card does its own closing, and its only answer is that dismissal:
            // Save and both picks are requests `quick_launch_editor::drain` answers while the card
            // stays up, so there is nothing here to run.
            DialogKind::QuickLaunch { .. } => {}
            // The workspace popup's two prompts. A cancelled one is a no-op; an empty name never
            // reaches here (`Validation::None`), and an illegal one is core's to refuse.
            DialogKind::NewWorkspace => {
                if choice == Choice::Ok && !text.is_empty() {
                    self.header_commands(vec![HeaderCommand::SaveNew(text)]);
                }
            }
            DialogKind::RenameTabGroup { slot, id } => {
                // The group may have been closed while the prompt was up; the verb then names nothing,
                // and `run_group_command` says so by doing nothing. An empty answer is not refused here:
                // that is the group's *unnamed* state, whose label is its colour.
                if choice == Choice::Ok {
                    self.run_command(
                        slot,
                        PaneCommand::TabGroup {
                            target: GroupTarget::Group(id),
                            verb: GroupVerb::Name { id, name: text },
                        },
                    );
                }
            }
            DialogKind::RenameWorkspace { name } => {
                if choice == Choice::Ok && !text.is_empty() {
                    self.header_commands(vec![HeaderCommand::RenameTo {
                        from: name,
                        to: text,
                    }]);
                }
            }
            // A *cancelled* workspace delete is the only answer that reaches this match; the
            // affirmative one ran above (`Answer::Button` on `DeleteWorkspace`).
            DialogKind::DeleteWorkspace { .. } => {}
            DialogKind::NewFile { slot } => {
                if self.name_prompt_slot == Some(slot) {
                    self.name_prompt_slot = None;
                }
                if choice != Choice::Ok {
                    return;
                }
                let Some(dest) = self.shown_dir_abs(slot) else {
                    self.no_directory(Command::NewFile);
                    return;
                };
                let origin = self.session.next_origin();
                match self
                    .session
                    .create_file(&CreateFileReq::new(dest, &text), origin)
                {
                    Ok(entry) => self
                        .notices
                        .post(toast::Level::Success, format!("new file: {}", entry.name)),
                    Err(e) => self.toast_error("new file", e),
                }
            }
            DialogKind::NewFolder { slot } => {
                if self.name_prompt_slot == Some(slot) {
                    self.name_prompt_slot = None;
                }
                if choice != Choice::Ok {
                    return;
                }
                let Some(dest) = self.shown_dir_abs(slot) else {
                    self.no_directory(Command::NewFolder);
                    return;
                };
                let origin = self.session.next_origin();
                match self.session.mkdir(&MkdirReq::new(dest, &text), origin) {
                    Ok(entry) => self
                        .notices
                        .post(toast::Level::Success, format!("new folder: {}", entry.name)),
                    Err(e) => self.toast_error("new folder", e),
                }
            }
            DialogKind::Chmod { paths, .. } => {
                if choice != Choice::Ok {
                    return;
                }
                let origin = self.session.next_origin();
                match ChmodReq::parse(paths, &text) {
                    Ok(req) => match self.session.chmod(&req, origin) {
                        Ok(report) => self.notices.post(
                            toast::Level::Success,
                            format!("chmod {}: {} path(s)", report.text, report.applied.len()),
                        ),
                        Err(e) => self.toast_error("chmod", e),
                    },
                    Err(e) => self.toast_error("chmod", e),
                }
            }
            DialogKind::PermanentDelete { slot, paths } => {
                if choice != Choice::Ok {
                    // The safety property the test asserts: a cancelled confirm changes nothing.
                    self.notices.post(
                        toast::Level::Info,
                        format!(
                            "delete permanently: cancelled: {} item(s) left alone",
                            paths.len()
                        ),
                    );
                    return;
                }
                let origin = self.session.next_origin();
                let req = self.delete_req(slot, paths, true);
                match self.session.delete(&req, origin) {
                    Ok(Receipt::Running { job, origin }) => self.note_running(slot, job, origin),
                    Ok(Receipt::Done(report)) => self.notices.post(
                        toast::Level::Success,
                        format!("delete: {}", report.summary()),
                    ),
                    Err(e) => self.toast_error("delete permanently", e),
                }
            }
            DialogKind::DeleteFound { slot, paths } => {
                // Two destructive answers, both named: Go's `confirm` had one, and it was the worse
                // one. Anything else (Cancel, `Escape`) leaves every byte where it is.
                let req = match choice {
                    Choice::Ok => DeleteReq::to_trash(paths),
                    Choice::Permanent => DeleteReq::permanent(paths),
                    _ => {
                        self.notices.post(
                            toast::Level::Info,
                            format!(
                                "delete found: cancelled: {} item(s) left alone",
                                paths.len()
                            ),
                        );
                        return;
                    }
                };
                let origin = self.session.next_origin();
                match self.session.delete(&req, origin) {
                    Ok(Receipt::Running { job, origin }) => self.note_running(slot, job, origin),
                    Ok(Receipt::Done(report)) => self.notices.post(
                        toast::Level::Success,
                        format!("delete found: {}", report.summary()),
                    ),
                    Err(e) => self.toast_error("delete found", e),
                }
            }
            DialogKind::PasteConflict {
                slot,
                dest,
                mode,
                sources,
            } => {
                if choice == Choice::Cancel {
                    self.notices
                        .post(toast::Level::Info, "paste: cancelled, nothing was written");
                    return;
                }
                if choice == Choice::Rename {
                    // The typed-name answer is not a policy yet — it is a name, and the next
                    // dialog is the one that asks for it; the paste waits on that answer.
                    self.open_paste_rename_prompt(slot, dest, mode, sources);
                    return;
                }
                let policy = match choice {
                    Choice::Overwrite => ConflictPolicy::Overwrite,
                    Choice::AutoRename => ConflictPolicy::Rename,
                    _ => ConflictPolicy::SkipExisting,
                };
                self.run_paste_with(slot, dest, mode, &sources, policy);
            }
            DialogKind::PasteRename {
                slot,
                dest,
                mode,
                sources,
            } => {
                if choice != Choice::Ok {
                    // Dismissed: the paste does not run, which is the card's Cancel answer
                    // said again from the dialog that took its place.
                    self.notices
                        .post(toast::Level::Info, "paste: cancelled, nothing was written");
                    return;
                }
                self.run_paste_with(slot, dest, mode, &sources, ConflictPolicy::RenameTo(text));
            }
        }
    }

    // ------------------------------------------------------------------------------- paste (10c)

    /// Which of `sources` already has a name at `dest` — the pre-flight the plan's §7 row 10 asks for
    /// before anything is written, now asked of the engine rather than of a listing.
    ///
    /// It used to read a pane's loaded page or [`Session::page_dir`], which made the question depend on
    /// what happened to be cached: a cold destination, a destination past the first page, or a folder the
    /// user had just half-filled with an earlier interrupted paste all answered "no conflicts", and the
    /// paste then merged or skipped silently. [`Session::paste_collisions`] stats the destination once per
    /// queued name and cannot miss, which is what makes the card's promise true.
    #[must_use]
    pub fn paste_conflicts(&self, dest: &AbsPath, sources: &[FsPath]) -> Vec<Collision> {
        self.session.paste_collisions(dest, sources)
    }

    /// <kbd>Ctrl+V</kbd> / <kbd>Alt+V</kbd> / <kbd>Ctrl+Alt+V</kbd>, with the collision pre-flight in
    /// front: a paste that would land on an existing name asks first (Go asked too, with a two-button
    /// `confirm`; plan F12 forbids the silent skip).
    fn run_paste(&mut self, slot: PaneSlot, dest: AbsPath, mode: Option<PasteMode>) {
        let Some(clip) = self.session.clipboard() else {
            self.notices
                .post(toast::Level::Warning, "paste: the clipboard is empty");
            return;
        };
        let sources = clip.paths();
        let conflicts = self.paste_conflicts(&dest, &sources);
        if conflicts.is_empty() {
            self.run_paste_with(slot, dest, mode, &[], ConflictPolicy::SkipExisting);
            return;
        }
        self.open_paste_conflict_confirm(slot, dest, mode, Vec::new(), conflicts);
    }

    /// The paste itself. `explicit` empty means "the clipboard's own paths, with its own op" — that is
    /// `Session::paste_clipboard`; a non-empty list is a drag's payload, which names its mode.
    pub fn run_paste_with(
        &mut self,
        slot: PaneSlot,
        dest: AbsPath,
        mode: Option<PasteMode>,
        explicit: &[FsPath],
        policy: ConflictPolicy,
    ) {
        let origin = self.session.next_origin();
        let receipt = if explicit.is_empty() && mode.is_none() {
            self.session.paste_clipboard(dest, policy, origin)
        } else {
            let sources = if explicit.is_empty() {
                match self.session.clipboard() {
                    Some(clip) => clip.paths(),
                    None => {
                        self.notices
                            .post(toast::Level::Warning, "paste: the clipboard is empty");
                        return;
                    }
                }
            } else {
                explicit.to_vec()
            };
            let mode = mode.unwrap_or(PasteMode::Copy);
            let req = PasteReq {
                sources,
                dest,
                mode,
                policy,
            };
            self.session.paste(&req, origin)
        };
        match receipt {
            Ok(Receipt::Running { job, origin }) => self.note_running(slot, job, origin),
            Ok(Receipt::Done(report)) => self.notices.post(
                toast::Level::Success,
                format!("paste: {}", report.summary()),
            ),
            Err(e) => self.toast_error("paste", e),
        }
    }

    /// The rename the in-cell editor committed (plan §5.8: "commits on Enter … and validates the name
    /// through `ops::rename::validate_name` before submitting" — the engine's own guard is that
    /// validation, and its answer comes back *into the cell* as an inline error).
    ///
    /// One body for `CommitRename{ix}` and `CommitRenameKey{key}` (Step 4): the caller resolves the
    /// row, and a rename of a deep row is the same `row_abs`-based request as a rename of a page
    /// row — §5.2's `rel_path` rewrite is what makes the deep row's absolute path the right one.
    fn commit_rename_row(
        &mut self,
        slot: PaneSlot,
        entry: &zenman_core::entry::FileEntry,
        name: String,
    ) {
        let Some(tab) = self.tab_mut_of(slot) else {
            return;
        };
        let Some(source) = tab.row_abs(entry) else {
            return;
        };
        let old = entry.name.clone();
        if name == old {
            // Nothing to do: close the editor quietly, exactly like Go's `if (newName !== oldName)`.
            tab.rename_target = None;
            tab.rename_editor = None;
            return;
        }
        let origin = self.session.next_origin();
        let outcome = self
            .session
            .rename(&RenameReq::one(source.clone(), name.clone()), origin)
            .map_err(|e| e.user_message())
            .and_then(|report| {
                report
                    .outcomes
                    .first()
                    .map(|outcome| match outcome {
                        zenman_core::ops::rename::RenameOutcome::Renamed { .. } => Ok(()),
                        zenman_core::ops::rename::RenameOutcome::Failed { error, .. } => {
                            Err(error.user_message())
                        }
                    })
                    .unwrap_or_else(|| Err("nothing was renamed".to_string()))
            });
        let Some(tab) = self.tab_mut_of(slot) else {
            return;
        };
        match outcome {
            Ok(()) => {
                tab.rename_target = None;
                tab.rename_editor = None;
            }
            Err(message) => {
                // Refuse *in the cell*: the editor stays open, with the reason under the field.
                if let Some(editor) = &mut tab.rename_editor {
                    editor.error = Some(message);
                    editor.fresh = false;
                }
            }
        }
    }

    fn toast_error(&mut self, what: &str, e: CoreError) {
        self.notices
            .post(toast::Level::Error, format!("{what}: {}", e.user_message()));
    }

    /// File a job the write path just started — the same bookkeeping `list_at` does for a listing
    /// (plan §4.3's correlation rule: the origin, not the job id, is what ties it back to a tab).
    fn note_running(&mut self, slot: PaneSlot, job: JobId, origin: Origin) {
        if let Some(info) = self.session.job_info(job) {
            let tab_id = self.shown_tab_id(slot);
            self.jobs.track(info, Some(slot), tab_id);
        }
        if let Some(pane) = self.model.panes.get_mut(&slot) {
            pane.loading.insert(origin);
            if let Some(tab) = pane.active_tab_mut() {
                tab.pending.insert(origin);
            }
        }
    }

    /// <kbd>F5</kbd>: bypass the directory cache on purpose (plan F13 — an explicit refresh is a
    /// different question from a re-paint).
    fn refresh(&mut self, slot: PaneSlot) {
        if let Some(path) = self.shown_tab(slot).map(|tab| tab.path.clone()) {
            self.session.invalidate(&path, ChangeCause::External);
        }
        self.list(slot, false, false);
    }

    /// <kbd>Escape</kbd>, in Go's own order: close the thing that is open, and only clear the
    /// selection when nothing is open (`app.js:276` address bar, `action-log.js:231` panel,
    /// `keyboard.js:158,166` overlays).
    fn escape(&mut self, slot: PaneSlot) {
        // While the switcher panel is up, <kbd>Escape</kbd> belongs to the panel and nothing else
        // (`docs/tab-switcher-design.md` §5): it cancels and leaves the shown tab exactly where it
        // was (§1.5), above even the address bar. `handle_keys` routes the chord here while the
        // panel swallows everything else.
        if self.switcher.is_some() {
            self.cancel_switcher();
            return;
        }
        if self
            .model
            .panes
            .get_mut(&slot)
            .is_some_and(|pane| pane.address_editing)
        {
            if let Some(pane) = self.model.panes.get_mut(&slot) {
                pane.address_editing = false;
                pane.address_buffer.clear();
            }
            return;
        }
        if self.context_request.take().is_some() {
            return;
        }
        if self.menu.take().is_some() {
            // The menu is the thing that is open, and Go spent Escape on exactly that
            // (`keyboard.js:158`, `action-log.js:231`) — it does not also clear the selection.
            return;
        }
        if self.model.log_panel.is_shown() {
            self.model
                .set_sidebar_mode(Sidebar::History, SidebarMode::Off);
            return;
        }
        if let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        {
            if tab.rename_target.take().is_some() {
                return;
            }
            // Go cleared the marks and kept the anchor — [`Selection::clear`], not `reset`.
            tab.sel.clear();
        }
    }

    fn invert_selection(&mut self, slot: PaneSlot) {
        let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        else {
            return;
        };
        let keys: Vec<String> = tab
            .entries
            .entries
            .iter()
            .map(|entry| Tab::row_key(entry).to_string())
            .collect();
        for (ix, key) in keys.iter().enumerate() {
            tab.sel.apply(
                crate::widgets::virtual_list::SelKind::Add,
                ix,
                keys.len(),
                |_| Some(key.as_str()),
            );
        }
    }

    /// <kbd>Ctrl+W</kbd> — close the shown tab, with the pane's bookkeeping identical to the
    /// strip's own close button: both are one [`PaneCommand::CloseTab`], i.e.
    /// [`crate::state::Pane::close_tabs`].
    /// The one way tabs are closed: [`Pane::close_tabs`] keeps `active`, the MRU ring, the strip's
    /// multi-selection and the group table in step, which a bare `tabs.remove` does not — and then the
    /// shown tab is listed, which is the half a caller must not forget.
    fn close_tabs(&mut self, slot: PaneSlot, ids: &[TabId]) {
        let shown = self
            .model
            .panes
            .get(&slot)
            .and_then(|pane| pane.active_tab())
            .map_or(TabId::default(), |tab| tab.id);
        let Some(pane) = self.model.panes.get_mut(&slot) else {
            return;
        };
        pane.close_tabs(ids);
        self.tab_group_hover = None;
        if self.tab_drag.is_some_and(|drag| ids.contains(&drag.id)) {
            self.tab_drag = None;
        }
        let Some((ix, id)) = pane
            .active_tab()
            .map(|tab| (pane.active, tab.id))
            .filter(|(_, id)| *id != shown)
        else {
            return;
        };
        // The tab that took the focus was possibly never listed (a restore queues all but the shown
        // one), so it is listed now — the same hand-over `activate` gets from a click.
        self.list_at(slot, ix, false, false);
        let _ = id;
    }

    /// The end of a strip drag: resolve what was being carried, move it, and let go of the state
    /// (`docs/tab-groups-design.md` §8).
    ///
    /// Dragging a tab that is part of a multi-selection drags the selection — the browser rule, and the
    /// one that makes "shift-click four tabs, drag them onto the chip" the whole of a group. A release
    /// outside every rect cancels: the order is untouched, because a guess at a position is worse than
    /// the drag not having happened.
    fn end_tab_drag(&mut self, slot: PaneSlot, target: Option<DropTarget>) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        if drag.slot != slot {
            return;
        }
        let Some(target) = target else {
            return;
        };
        let carried = self
            .model
            .panes
            .get(&slot)
            .map(|pane| {
                if pane.tab_sel.contains(&drag.id) {
                    pane.selected_tabs()
                } else {
                    vec![drag.id]
                }
            })
            .unwrap_or_else(|| vec![drag.id]);
        let Some(pane) = self.model.panes.get_mut(&slot) else {
            return;
        };
        pane.move_tabs(&carried, target);
        pane.debug_assert_invariants();
    }

    /// A tab-group verb, applied to one pane (`docs/tab-groups-design.md` §6).
    ///
    /// Every chip click, every tab-menu row and every chip-menu row lands here, so the algebra in
    /// [`crate::state::Pane`] is the only place a group changes and the invariants are checked in one
    /// place too. The subject is resolved **first**: a merge mints an id, which is the model's counter
    /// and cannot be touched while the pane is borrowed.
    fn run_group_command(&mut self, slot: PaneSlot, target: GroupTarget, verb: GroupVerb) {
        let (group, tabs) = match self.model.panes.get(&slot) {
            None => return,
            Some(pane) => match target {
                // The chip's menu: the group is named, and "the tabs it acts on" are its run.
                GroupTarget::Group(id) => (Some(id), pane.member_ids(id)),
                // A tab's menu: the group is whichever holds it, and the tabs are the multi-selection
                // when the click landed inside it — which the right-click just made true (§6).
                GroupTarget::Tab(id) => {
                    let group = pane.group_of(id);
                    let tabs = if pane.tab_sel.contains(&id) {
                        pane.selected_tabs()
                    } else {
                        vec![id]
                    };
                    (group, tabs)
                }
            },
        };
        // Two verbs cannot run inside the borrow of the pane the others need: closing tabs is the shell's
        // own path (the MRU ring and the successor are its business), and renaming opens a dialog. They
        // are recorded here and run after, which is why this is one exhaustive match and not a `return`
        // sprinkled through it.
        enum Deferred {
            Nothing,
            Close(Vec<TabId>),
            Prompt(GroupId),
        }
        let mut deferred = Deferred::Nothing;
        {
            let fresh = self.model.next_group_id();
            let Some(pane) = self.model.panes.get_mut(&slot) else {
                return;
            };
            match verb {
                GroupVerb::ToggleCollapse => {
                    if let Some(id) = group {
                        pane.toggle_collapsed(id);
                    }
                }
                GroupVerb::New => {
                    let color = pane.free_color();
                    pane.create_group(fresh, &tabs, color);
                }
                GroupVerb::NewColor(color) => {
                    // The colour already has a group here? Join it. That is what the nine menu rows mean
                    // — "put these tabs in the red group" — and there is at most one of those per pane,
                    // so the question has one answer.
                    match pane
                        .groups
                        .iter()
                        .find(|held| held.color == color)
                        .map(|held| held.id)
                    {
                        Some(have) => {
                            pane.join_group(have, &tabs);
                        }
                        None => {
                            pane.create_group(fresh, &tabs, color);
                        }
                    }
                }
                GroupVerb::Leave => {
                    pane.leave_group(&tabs);
                }
                GroupVerb::Ungroup => {
                    if let Some(id) = group {
                        pane.ungroup(id);
                    }
                }
                GroupVerb::Name { id, name } => {
                    pane.rename_group(id, &name);
                }
                GroupVerb::Color(color) => {
                    if let Some(id) = group {
                        pane.set_group_color(id, color);
                    }
                }
                GroupVerb::Select => {
                    if let Some(id) = group {
                        pane.tab_sel = pane.member_ids(id).into_iter().collect();
                        pane.tab_sel_anchor = pane.tab_sel.iter().next().copied();
                    }
                }
                GroupVerb::Close => deferred = Deferred::Close(tabs),
                GroupVerb::Rename => {
                    if let Some(id) = group {
                        deferred = Deferred::Prompt(id);
                    }
                }
            }
            pane.debug_assert_invariants();
        }
        match deferred {
            Deferred::Nothing => {}
            Deferred::Close(ids) => self.close_tabs(slot, &ids),
            Deferred::Prompt(id) => self.rename_group_prompt(slot, id),
        }
        // A tab that went into a group, or out of one, may have made a chip appear or vanish: the flyout
        // of a group that no longer exists must not stay on screen.
        self.tab_group_hover = None;
    }

    /// Which thing a menu's target says a group verb is about (`docs/tab-groups-design.md` §6). The
    /// listing's targets have no answer, which is why this is a total function returning `Option` rather
    /// than a `match` the compiler could check for me: a background click cannot group anything.
    #[must_use]
    fn group_target(target: MenuTarget) -> Option<GroupTarget> {
        match target {
            MenuTarget::TabGroup { id, .. } => Some(GroupTarget::Group(id)),
            MenuTarget::Tab { id, .. } => Some(GroupTarget::Tab(id)),
            _ => None,
        }
    }

    /// The prompt behind the chip menu's `Rename Group` row — the same path the workspace rename uses
    /// ([`crate::panels::header::ZenApp_rename_workspace_prompt`]), including the empty answer, which is
    /// how a group goes back to being named after its colour.
    fn rename_group_prompt(&mut self, slot: PaneSlot, id: GroupId) {
        let Some(group) = self
            .model
            .panes
            .get(&slot)
            .and_then(|pane| pane.group(id))
            .cloned()
        else {
            return;
        };
        let mut prompt = Prompt::new(
            DialogKind::RenameTabGroup { slot, id },
            "Rename tab group",
            format!("New name for the {:?} group:", group.color),
            group.name.clone(),
            "Rename",
            Validation::None,
        );
        // The name is what is there already: select it, so typing replaces it (`rename_workspace_prompt`).
        prompt.select = Some(group.name.chars().count());
        self.open_dialog(Dialog::Prompt(prompt));
    }

    fn close_shown_tab(&mut self, slot: PaneSlot) {
        let Some(pane) = self.model.panes.get(&slot) else {
            return;
        };
        if pane.tabs.is_empty() {
            self.notices
                .post(toast::Level::Warning, "close tab: no tab in this pane");
            return;
        };
        let ix = pane.active.min(pane.tabs.len() - 1);
        let id = pane.tabs[ix].id;
        self.run_command(slot, PaneCommand::CloseTab(id));
    }

    /// <kbd>Ctrl+PageDown</kbd> / <kbd>Ctrl+PageUp</kbd> — Go's `cycleTabs(dir)` (`keyboard.js:270-277`),
    /// wrapping, and a no-op when the pane holds one tab (Go's early return at `:272`). The chords
    /// that used to live here — <kbd>Ctrl+Tab</kbd> and <kbd>Ctrl+Shift+Tab</kbd> — belong to the
    /// switcher panel now (`docs/tab-switcher-design.md` §2); this is the positional ring walk,
    /// which keeps its own spelling.
    fn cycle_tab(&mut self, slot: PaneSlot, dir: i32) {
        let Some(pane) = self.model.panes.get_mut(&slot) else {
            return;
        };
        let len = pane.tabs.len();
        if len <= 1 {
            return;
        }
        let shown = pane.active.min(len - 1);
        let next = (shown as i32 + dir).rem_euclid(len as i32) as usize;
        let id = pane.tabs[next].id;
        // The step is by position — a ring walk has to — but the *showing* goes through `activate`, so
        // the id is what the pane is asked for: the MRU ring and the selection follow the shown tab the
        // same way a strip click makes them.
        pane.activate(id);
        self.list_at_deferred(slot, next);
    }

    /// The tab rows, in [`crate::state::Pane::recent_tabs`] order (`docs/tab-switcher-design.md` §6):
    /// the folder mark (Go's folder emoji, `keyboard.js:52`), the tab's own title, the shown path as
    /// the muted second line (`folder_text`, the same spelling Copy-path copies), and the colour dot
    /// of the group the tab belongs to. Row 0 is the tab on screen — `recent_tabs` starts there.
    fn switcher_tab_rows(&self, slot: PaneSlot) -> Vec<SwitchRow> {
        let Some(pane) = self.model.panes.get(&slot) else {
            return Vec::new();
        };
        pane.recent_tabs()
            .into_iter()
            .filter_map(|id| {
                pane.tabs
                    .iter()
                    .find(|tab| tab.id == id)
                    .map(|tab| (id, tab))
            })
            .map(|(id, tab)| SwitchRow {
                target: SwitchTarget::Tab(id),
                icon: Some("folder"),
                title: tab.title.clone(),
                detail: Some(folder_text(&tab.path, false)),
                dot: tab
                    .group
                    .and_then(|gid| pane.group(gid))
                    .map(|group| self.tokens.group_color(group.color)),
            })
            .collect()
    }

    /// The group rows, in [`crate::state::Pane::recent_groups`] order (§6): no icon — the colour dot
    /// *is* the mark — the chip's own words ([`crate::state::TabGroup::label`], so an unnamed group
    /// follows its colour like the strip's chip does), and the member count as the muted line.
    fn switcher_group_rows(&self, slot: PaneSlot) -> Vec<SwitchRow> {
        let Some(pane) = self.model.panes.get(&slot) else {
            return Vec::new();
        };
        pane.recent_groups()
            .into_iter()
            .filter_map(|gid| pane.group(gid).map(|group| (gid, group)))
            .map(|(gid, group)| {
                let members = pane.member_ids(gid).len();
                SwitchRow {
                    target: SwitchTarget::Group(gid),
                    icon: None,
                    title: group.label().to_string(),
                    detail: Some(if members == 1 {
                        "1 tab".to_owned()
                    } else {
                        format!("{members} tabs")
                    }),
                    dot: Some(self.tokens.group_color(group.color)),
                }
            })
            .collect()
    }

    /// One press of a switcher chord (`docs/tab-switcher-design.md` §5): the first press of a kind
    /// opens the panel listing `slot`'s tabs or groups, the next steps the highlight (a *different*
    /// kind replaces the panel — the user changed their mind about what to walk). `back` walks the
    /// list the other way; `modifiers` must come from the same `InputState` `Hold::held` reads,
    /// which is why open and release can never disagree.
    ///
    /// Fewer than two rows answers nothing at all — no panel and no switch (feature 9; Go's
    /// `if (recentTabs.length <= 1) return;`, `keyboard.js:113`), which is [`Switcher::open`]
    /// answering `None` and leaving [`ZenApp::switcher`] empty.
    fn switch_chord(
        &mut self,
        slot: PaneSlot,
        kind: SwitchKind,
        back: bool,
        modifiers: &egui::Modifiers,
    ) {
        // Same kind **and same pane**: the rows are the pane's, so a panel left open over the left
        // pane must not be stepped by a chord whose keys now belong to the right one (§5).
        if let Some(switcher) = &mut self.switcher
            && switcher.kind == kind
            && switcher.slot == slot
        {
            switcher.step(if back { Step::Back } else { Step::Forward });
            return;
        }
        let rows = match kind {
            SwitchKind::Tabs => self.switcher_tab_rows(slot),
            SwitchKind::Groups => self.switcher_group_rows(slot),
        };
        let hold = kind.hold(modifiers);
        let Some(next) = Switcher::open(kind, slot, rows, hold) else {
            // Feature 9: nothing to list of *this* kind — <kbd>Alt+Z</kbd> in a pane with one group.
            // Say nothing, and leave a panel that *does* have something to say alone rather than
            // closing the user's panel out from under a chord they were still holding.
            return;
        };
        // §5's mutual exclusion, in the same breath: the panel is the only thing on its layer now,
        // so the flyout, the pending menu request and the drawn menu all step aside (the wording is
        // `tick_group_hover`'s — a different kind of attention).
        self.tab_group_hover = None;
        self.context_request = None;
        self.menu = None;
        self.switcher = Some(next);
    }

    /// The switcher's frame tick (`docs/tab-switcher-design.md` §5), run from [`Self::logic`]
    /// **immediately after** [`Self::handle_keys`]: a chord press and its release that land in one
    /// frame must still produce a switch (feature 3's quick tap), so this is the first thing after
    /// the keys that may prune, commit or cancel.
    ///
    /// No repaint timer, unlike `tick_group_hover`: every event that can move the panel — a chord
    /// step, a pointer hover, a release, a focus loss, a row's death reported by the model — is an
    /// input event, and an input event already buys a frame. An idle panel has nothing left to
    /// change on its own clock.
    fn tick_switcher(&mut self, ctx: &egui::Context) {
        if self.switcher.is_none() {
            return;
        }
        // A modal, a focused text field or a dock float that owns typing has taken the keyboard away
        // from [`Self::handle_keys`] — and a panel nobody can step is a panel that commits whatever it
        // is holding the moment its modifier comes up, possibly behind a dialog. Let it go (§5).
        if self.dialogs.is_open()
            || ctx.text_edit_focused()
            || craft_ui::docking::typing_window(ctx).is_some()
        {
            self.cancel_switcher();
            return;
        }
        // Losing the window cancels (§1.5). `InputState::focused` is *not* the test — kittest leaves
        // it false and every behavioural frame would cancel instantly — so this reads the event the
        // platform sends when focus actually goes away (this fork spells egui's `LostFocus` as
        // `Event::WindowFocused(false)`).
        let lost_focus = ctx.input(|i| {
            i.events
                .iter()
                .any(|event| matches!(event, egui::Event::WindowFocused(false)))
        });
        if lost_focus {
            self.cancel_switcher();
            return;
        }
        // Prune rows the model killed between frames (§9.15's `the_panel_dies_with_its_tab`):
        // the snapshot may name a tab or a group that no longer exists, and the panel must never
        // promise a dead id.
        let slot = match &self.switcher {
            Some(switcher) => switcher.slot,
            None => return,
        };
        // What the user was reaching for, before anything under it moved.
        let promised = self.switcher.as_ref().and_then(|s| s.target());
        if let Some(switcher) = &mut self.switcher {
            switcher.retain(|row| {
                let Some(pane) = self.model.panes.get(&slot) else {
                    return false;
                };
                match row.target {
                    SwitchTarget::Tab(id) => pane.tabs.iter().any(|tab| tab.id == id),
                    SwitchTarget::Group(gid) => pane.group(gid).is_some(),
                }
            });
        }
        let (rows, target) = match &self.switcher {
            Some(switcher) => (switcher.rows.len(), switcher.target()),
            None => return,
        };
        if rows == 0 {
            // Every row died under the panel: no panel, and *nothing* is the answer (§9.15).
            self.cancel_switcher();
            return;
        }
        if rows < 2 {
            // One row left is not a choice, so the panel goes either way. It lands on the survivor
            // **only while that survivor is still the row the user was reaching for** — the row that
            // fell back into the highlight after the one they chose died is a tab they never asked
            // for, and a switch nobody requested is worse than a panel that quietly lets go.
            self.commit_switcher(target.filter(|row| Some(*row) == promised));
            return;
        }
        // The modifier came up (§1.3, Go's `keyupHandler` on `currentModifierKey`,
        // `keyboard.js:126-129`). The key coming up is not this: that is a tap, and the walk is made of
        // taps, so a hold that watched the key would land on row 1 and never go deeper (§11.1).
        let released = ctx.input(|i| {
            self.switcher
                .as_ref()
                .is_some_and(|switcher| switcher.released(i))
        });
        if released {
            self.commit_switcher(target);
        }
    }

    /// Land the panel's promise (`docs/tab-switcher-design.md` §5). A tab is shown through the
    /// flyout row's own command — `SelectTab { kind: Replace }`, `app.rs`'s group-hover path — so
    /// the selection, the strip and `mru` all follow the same way a click makes them.
    ///
    /// A group activates the member tab furthest forward in
    /// [`crate::state::Pane::recent_tabs`] (§5's group-commit rule), falling back to the first
    /// member. A collapsed group **stays collapsed**: the strip
    /// already keeps the shown tab of a folded group visible (`tab_bar.rs:130`), so nothing the
    /// switch lands can be hidden by it.
    fn commit_switcher(&mut self, target: Option<SwitchTarget>) {
        let Some(target) = target else {
            self.cancel_switcher();
            return;
        };
        let Some(slot) = self.switcher.as_ref().map(|switcher| switcher.slot) else {
            return;
        };
        let id = match target {
            SwitchTarget::Tab(id) => Some(id),
            SwitchTarget::Group(gid) => self.model.panes.get(&slot).and_then(|pane| {
                let members = pane.member_ids(gid);
                pane.recent_tabs()
                    .into_iter()
                    .find(|id| members.contains(id))
                    .or_else(|| members.first().copied())
            }),
        };
        // The panel is spent before the switch runs: the command touches `mru`, and a still-open
        // panel watching its own row move would be a double-take, not a state machine.
        self.switcher = None;
        if let Some(id) = id {
            self.run_command(
                slot,
                PaneCommand::SelectTab {
                    id,
                    kind: TabSelKind::Replace,
                },
            );
        }
    }

    /// The panel came up with no answer: <kbd>Escape</kbd>, a click outside, a lost focus (§1.5).
    /// The shown tab stays exactly where it was — cancelling never switches.
    fn cancel_switcher(&mut self) {
        self.switcher = None;
    }

    /// The open panel, painted (`docs/tab-switcher-design.md` §4.2), and the pointer answered: a
    /// clicked row commits, a click on the wash cancels. Called from [`Self::ui`] after
    /// [`Self::show_group_hover`] and before the modals — last-allocated overlapping rect wins the
    /// pointer in this fork (plan §9.2 step 8), so the panel beats the flyout and the menu, and the
    /// modal beats the panel.
    fn show_switcher(&mut self, ctx: &egui::Context) {
        if self.switcher.is_none() {
            return;
        }
        let tokens = self.tokens;
        let pointer = self
            .switcher
            .as_mut()
            .map(|switcher| switcher.show(ctx, &tokens));
        // The target leaves the borrow before the commit: `SwitchTarget` is `Copy`, so the row can
        // be read out of the snapshot and the snapshot dropped.
        let picked = match &pointer {
            Some(Some(SwitchPointer::Picked(ix))) => self
                .switcher
                .as_ref()
                .and_then(|switcher| switcher.rows.get(*ix))
                .map(|row| row.target),
            _ => None,
        };
        match pointer {
            Some(Some(SwitchPointer::Picked(_))) => self.commit_switcher(picked),
            Some(Some(SwitchPointer::Dismissed)) => self.cancel_switcher(),
            // `None`/nothing: no click answered this frame, or the panel had no rows to show
            // (`show` says so itself); `tick_switcher` already pruned what died.
            _ => {}
        }
    }

    /// The arrow / Home / End / Page keys (plan §6.2's "Arrow/Home/End/PageUp/PageDown/Esc added"
    /// row — Go's file list had none of them).
    ///
    /// The cursor is a single-row selection moved over the pane's **visual** order
    /// ([`RowOrder`]), so group headers are skipped and a collapsed group cannot be walked into.
    fn move_cursor(&mut self, slot: PaneSlot, command: Command) {
        let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        else {
            return;
        };
        // F2: the order must describe the page the tab is on *now*, not the one the logic pass
        // will rebuild after this key — `handle_keys` runs before `tick_size_trees`.
        tab.tree_rows_ready();
        let order = RowOrder::build(tab);
        let len = order.len();
        if len == 0 {
            return;
        }
        let rows: Vec<String> = (0..len)
            .map(|ix| order.key_at(ix).unwrap_or_default().to_string())
            .collect();
        let current = tab.sel.origin().and_then(|origin| {
            (0..len).find(|ix| rows.get(*ix).map(String::as_str) == Some(origin))
        });
        let page = (tab.scroll.last.saturating_sub(tab.scroll.first)).max(1) as i64;
        let delta = match command {
            Command::MoveUp => -1,
            Command::MoveDown => 1,
            Command::PageUp => -page,
            Command::PageDown => page,
            _ => 0,
        };
        let raw = match command {
            Command::MoveTop => 0,
            Command::MoveBottom => len as i64 - 1,
            _ => current.map_or(0, |ix| ix as i64 + delta),
        };
        let target = raw.clamp(0, len as i64 - 1) as usize;
        let Some(target) = nearest_selectable(target, len, |ix| {
            rows.get(ix).is_some_and(|key| !key.is_empty())
        }) else {
            return;
        };
        Self::cursor_to_row(tab, target, len, |ix| rows.get(ix).map(String::as_str));
    }

    /// Put the cursor on one row of the visual order and keep it on screen — the tail of
    /// [`Self::move_cursor`], split out so [`Self::fold_cursor`]’s "step to the parent's row" and
    /// "step onto the first child" get the same scroll bookkeeping without duplicating it.
    ///
    /// `key_at` is the order's own key answer; the selection moves as a `Single`, which re-folds
    /// nothing else — the same contract the arrow chords already have.
    fn cursor_to_row<'a>(
        tab: &mut Tab,
        target: usize,
        len: usize,
        key_at: impl Fn(usize) -> Option<&'a str>,
    ) {
        tab.sel.apply(
            crate::widgets::virtual_list::SelKind::Single,
            target,
            len,
            key_at,
        );
        // Keep the cursor on screen. `ScrollState::y` is an *output* — the scroller re-derives it
        // from egui's own scroll state every frame — so the old `tab.scroll.y = target` write
        // could not move the view, and a keyboard move down off the page selected a row nobody
        // could see. The request field is the input the scroller answers.
        let page = (tab.scroll.last.saturating_sub(tab.scroll.first)).max(1) as i64;
        let from = tab.scroll.y;
        if (target as f32) >= from + page as f32 || (target as f32) < from {
            tab.scroll.jump_to_row = Some(target);
        }
    }

    /// Move the cursor onto the row a key names (design §12's `ArrowLeft`/`ArrowRight` row).
    /// Resolves through the cached order **after** [`Tab::tree_rows_ready`] has brought it up to
    /// date (F2: a key can arrive in the pass before `tick_size_trees` rebuilds, and aiming at a
    /// page that is gone is aiming at nothing); a key with no row (just folded away, just pruned)
    /// is a no-op.
    fn move_cursor_to_key(&mut self, slot: PaneSlot, key: &str) {
        let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        else {
            return;
        };
        tab.tree_rows_ready();
        let order = RowOrder::build(tab);
        let len = order.len();
        let Some(target) = (0..len).find(|ix| order.key_at(*ix) == Some(key)) else {
            return;
        };
        Self::cursor_to_row(tab, target, len, |ix| order.key_at(ix));
    }

    /// <kbd>ArrowLeft</kbd>/<kbd>ArrowRight</kbd> in a Size Tree tab (design §10/D8, §12's table):
    /// fold / unfold / step to parent / step onto first child — the Dolphin pair, because the
    /// mouse target is 16 px and the point of the mode is *many* folds.
    ///
    /// * `Right` on a **folded** directory → unfold it; on a directory whose children were never
    ///   listed → the triangle click's own path (`PaneCommand::FoldNode { expand: true }`, which
    ///   fetches and opens, so the fold rule lives in exactly one place); on an **open**
    ///   directory → move the cursor onto its first child; on a file or the `… and N more` row →
    ///   nothing.
    /// * `Left` on an **open** directory → fold it; on a folded one (a never-listed directory paints
    ///   `▶`, §5.4), a file → move the cursor to
    ///   its parent node's row; a root child (whose parent is the synthetic root row, which the
    ///   cursor can never stand on — [`RowOrder::key_at`] answers `None` for it, §6) and the root
    ///   row itself answer nothing.
    ///
    /// One press, one move: `Right` on a folded node *only* unfolds and the next press descends —
    /// the spec's table, and the reason the chord never fights the rebuild lag (§7: the order is
    /// rebuilt by `tick_size_trees` on the *next* logic pass, so a fold-then-descend in one press
    /// would be resolving against an order that is about to change under it).
    ///
    /// Outside a Size Tree tab the chords do exactly what they did before they existed — nothing,
    /// which is why they were free to take.
    fn fold_cursor(&mut self, slot: PaneSlot, command: Command) {
        // The cursor is the selection's origin key — the same anchor `move_cursor` walks. No
        // origin, no cursor, nothing to fold.
        let Some(origin) = self
            .shown_tab(slot)
            .and_then(|tab| tab.sel.origin().map(str::to_string))
        else {
            return;
        };
        if self
            .shown_tab(slot)
            .is_none_or(|tab| tab.flat != FlatMode::SizeTree)
        {
            return;
        }
        // F2: same rule as [`Self::move_cursor`] — the fold decision reads the cached rows, so
        // they have to describe the current page before the first borrow of them.
        if let Some(tab) = self.tab_mut_of(slot) {
            tab.tree_rows_ready();
        }
        // The row out of the *current* cached order: it says whether the node is folded (the
        // `folded` flag the builder stamped), whether it is a directory, and where it sits.
        let Some(row) = self.shown_tab(slot).and_then(|tab| {
            tab.tree
                .shared()
                .rows
                .iter()
                .find(|row| row.key == origin)
                .cloned()
        }) else {
            return;
        };
        match command {
            Command::UnfoldNode => {
                if !row.is_dir || row.is_more {
                    return;
                }
                let listed = self
                    .shown_tab(slot)
                    .is_some_and(|tab| tab.tree.kids(&row.key).is_some());
                if !listed {
                    // Never listed (folded or not): the click's own door. `needs_children` is
                    // false the next time around, so every later fold-out is a `set_folded`.
                    self.run_command(
                        slot,
                        PaneCommand::FoldNode {
                            key: row.key.clone(),
                            expand: true,
                        },
                    );
                    return;
                }
                if row.folded {
                    if let Some(tab) = self.tab_mut_of(slot) {
                        tab.tree.set_folded(&row.key, false);
                    }
                    return;
                }
                // Open and listed → the first child, which is the row directly after it *if*
                // that row hangs one level deeper: a listed-and-empty directory has a sibling
                // (or an uncle) next in the order, and stepping there would call "next row" a
                // child. A folded directory cannot reach this arm — the arm above caught it.
                let child = self.shown_tab(slot).and_then(|tab| {
                    // "Directly after" is a statement about the **painted** sequence, so it is
                    // read through [`crate::state::TreeShared::order`] and not through the row
                    // vector: `order[i]` is the row visual row `i` shows, and the two only
                    // coincide today because `set_rows` writes the identity. A future filter or
                    // scrollback living on the stamp (the field's own doc advertises it) would
                    // make a positional `rows[ix + 1]` name the row *behind* the screen —
                    // ArrowRight stepping to an unpainted sibling instead of the child.
                    let shared = tab.tree.shared();
                    let at = |visual: usize| -> Option<&crate::state::TreeRow> {
                        shared
                            .order
                            .get(visual)
                            .and_then(|&row_ix| shared.rows.get(usize::try_from(row_ix).ok()?))
                    };
                    let ix = (0..shared.order.len())
                        .find(|&i| at(i).is_some_and(|r| r.key == row.key))?;
                    at(ix + 1)
                        .filter(|next| next.depth == row.depth + 1 && !next.is_more)
                        .map(|next| next.key.clone())
                });
                if let Some(child) = child {
                    self.move_cursor_to_key(slot, &child);
                }
            }
            Command::FoldNode => {
                if row.is_root {
                    return;
                }
                if row.is_dir && !row.folded {
                    // Fold. A never-listed directory cannot reach this arm: it paints `▶` (§5.4),
                    // so `folded` is already true and the press below steps to the parent instead of
                    // hiding a subtree that was never on screen.
                    if let Some(tab) = self.tab_mut_of(slot) {
                        tab.tree.set_folded(&row.key, true);
                    }
                    return;
                }
                // A file, or a directory already folded: step to the parent node's row. The
                // parent of a root child is the synthetic root row, which answers no key — the
                // cursor stays, per the doc above.
                let parent = crate::panels::size_tree::parent_of(&row.key).to_string();
                if parent.is_empty() {
                    return;
                }
                self.move_cursor_to_key(slot, &parent);
            }
            _ => {}
        }
    }

    /// <kbd>F2</kbd> — arm the in-cell rename on the single selected row. The editor is step 10c;
    /// this is the state it reads ([`Tab::rename_target`]), and the refusal is said out loud so the
    /// chord is never silently swallowed.
    fn start_rename(&mut self, slot: PaneSlot) {
        let key = self
            .shown_tab(slot)
            .filter(|tab| tab.sel.len() == 1)
            .and_then(|tab| tab.sel.keys().iter().next().cloned());
        let Some(key) = key else {
            self.notices
                .post(toast::Level::Warning, "rename: select exactly one row");
            return;
        };
        if let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        {
            tab.rename_target = Some(key);
        }
    }

    /// <kbd>Enter</kbd> — Go's `triggerOpen`. One row is the pane's own activation rule (see
    /// [`PaneCommand::Open`]); a multi-selection is the batch, which core routes: a directory is
    /// *reported* in `navigated` and the pane goes there, a file goes to the desktop, and each
    /// failure is toasted on its own (Go's single `lastErr`, made per-path).
    fn open_selection(&mut self, slot: PaneSlot) {
        // One row goes through the pane's own activation rule (`PaneCommand::OpenKey`), which owns
        // the store ladder — so Enter, the menu row and a double-click cannot disagree (plan
        // **D7**: one behaviour, several front ends). Keyed, not indexed, since Step 4: the one
        // selected row may be a deep tree row, and `OpenKey` resolves through `row_by_key` to the
        // very entry the old index arithmetic found for a page row. A multi-selection has no single
        // row to enter, so it stays the batch of desktop launches Go's `handleOpen` ran.
        if let Some(key) = self.single_selected_key(slot) {
            self.run_command(slot, PaneCommand::OpenKey { key });
            return;
        }
        let paths = self.selection_abs(slot);
        if paths.is_empty() {
            self.nothing_selected("open");
            return;
        }
        self.run_open(slot, paths, None);
    }

    /// Hand `paths` to the desktop and act on the engine's own routing: a directory is **navigation**
    /// (`ops::open`'s `OpenRoute::Navigate`, reported rather than waiting for a launcher that never
    /// runs) and a file is a launch, each failure named per path.
    ///
    /// Only ever reached with host paths: a single selected row goes through [`PaneCommand::Open`],
    /// which knows stores, and a multi-selection inside an archive is refused below. Opening is a
    /// host-only verb — the queueing verbs use [`Tab::row_fs`]; [`Tab::row_abs`], which the batch
    /// was built with, still answers the **container** for a member path, which is exactly why the
    /// refusal has to stay here. Opening a member is extraction, which is [`Command::Extract`].
    ///
    /// `navigate_to` is the multi-selection batch's fallback: with several rows there is no single
    /// joined path to move to, so the reported host directory is used.
    fn run_open(&mut self, slot: PaneSlot, paths: Vec<AbsPath>, navigate_to: Option<FsPath>) {
        if self.in_archive(slot) {
            self.notices.post(
                toast::Level::Warning,
                "open: an archive member is not a local file — extract it first",
            );
            return;
        }
        match self.session.open_paths(&paths) {
            Ok(report) => {
                if let Some(dir) = report.navigated.first() {
                    let target = navigate_to.unwrap_or_else(|| FsPath::from_abs(dir.clone()));
                    self.navigate_shown(slot, target);
                }
                for (path, e) in &report.failed {
                    self.notices.post(
                        toast::Level::Error,
                        // `detail`, not `user_message`/`Display`: `CoreError::Shell`'s own string names
                        // the program (`command failed: xdg-open`) and drops the launcher's stderr, which
                        // is the only thing that says *why* (design §7.2 — `no method available for
                        // opening zen-dragon`, not a bare `xdg-open`).
                        format!("open {}: {}", path.as_path().display(), e.detail()),
                    );
                }
            }
            Err(e) => self.toast_error("open", e),
        }
    }

    /// The `Execute` pair's own front end: run the selection, plainly or inside the `unshare` sandbox
    /// (design §4/§5). The sibling of [`Self::run_open`] on purpose — same path collection, same
    /// per-path failure notice, same silence on success (a launch that works is nothing to report).
    ///
    /// The notice carries [`CoreError::detail`]: a sandbox the kernel refuses and a `sh` that cannot
    /// read the script are both *said* by the child's stderr, and the design's §5.3 rule is that a
    /// failure is named, never guessed. `sandbox` reaches [`Session::launch`] as the bool it is there
    /// (design §8 step A: one verb, not an `execute`/`execute_sandboxed` pair).
    ///
    /// Only ever reached with host paths, for the same reason [`Self::run_open`] gives: a member of an
    /// archive is not a file on disk, and [`Tab::row_abs`] answers the *container* for one — running it
    /// would run the `.zip`.
    fn run_launch(&mut self, slot: PaneSlot, sandbox: bool) {
        let verb = if sandbox {
            "execute (sandbox)"
        } else {
            "execute"
        };
        if self.in_archive(slot) {
            self.notices.post(
                toast::Level::Warning,
                "execute: an archive member is not a local file — extract it first",
            );
            return;
        }
        let paths = self.selection_abs(slot);
        if paths.is_empty() {
            self.nothing_selected(verb);
            return;
        }
        match self.session.launch(&paths, sandbox) {
            Ok(report) => {
                // Success is silent (design §4: a launched app tells the user it started); a path the
                // launcher refused gets its own toast, like every other batch verb here.
                for (path, e) in &report.failed {
                    self.notices.post(
                        toast::Level::Error,
                        format!("{verb} {}: {}", path.as_path().display(), e.detail()),
                    );
                }
            }
            Err(e) => self.toast_error(verb, e),
        }
    }

    /// The clipboard chords: `Copy`/`Cut` queue the selection, `CopyInside`/`CutInside` queue a
    /// directory's children (`ClipScope::Inside`, Go's `copy_inside`/`cut_inside`).
    fn clipboard_store(
        &mut self,
        slot: PaneSlot,
        op: ClipOp,
        scope: ClipScope,
        ctx: &egui::Context,
    ) {
        // The queue speaks `FsPath`: an archive row queues the *member*, not the container.
        let sources = self.selection_fs(slot);
        if sources.is_empty() {
            self.nothing_selected(match op {
                ClipOp::Copy => "copy",
                ClipOp::Cut => "cut",
            });
            return;
        }
        let req = ClipboardStore { op, sources, scope };
        match self.session.clipboard_store(&req) {
            // A queue the shell owns is a queue <kbd>Ctrl</kbd>+<kbd>V</kbd> can only be seen through
            // the system clipboard, so hand it over (`Self::echo_queue_to_clipboard`).
            Ok(_) => self.echo_queue_to_clipboard(ctx),
            Err(e) => self.toast_error("clipboard", e),
        }
    }

    /// `Copy Found` / `Cut Found` (`quick-find.js:747-789`): the queue is the *whole match set* of the
    /// live search, not the pane's selection — hence its own front end, with the paths handed in by
    /// the dialog. Go closed its overlay and wrote to the pane's status line; the dialog stays up so
    /// one opening can chain verbs, so the confirmation is a toast.
    pub(crate) fn found_clipboard(&mut self, paths: &[AbsPath], op: ClipOp, ctx: &egui::Context) {
        let what = match op {
            ClipOp::Copy => "copy found",
            ClipOp::Cut => "cut found",
        };
        if paths.is_empty() {
            self.notices
                .post(toast::Level::Warning, format!("{what}: nothing to queue"));
            return;
        }
        let req = ClipboardStore {
            op,
            // The found set is host paths; `from_abs` is the lossless injection into `FsPath`.
            sources: paths.iter().cloned().map(FsPath::from_abs).collect(),
            scope: ClipScope::Selected,
        };
        match self.session.clipboard_store(&req) {
            Ok(clip) => {
                self.notices.post(
                    toast::Level::Success,
                    format!(
                        "{} {} found item(s) to the clipboard",
                        match op {
                            ClipOp::Copy => "copied",
                            ClipOp::Cut => "cut",
                        },
                        clip.items.len()
                    ),
                );
                // The same chord-visibility rule as a pane's Copy: the found set is now the queue.
                self.echo_queue_to_clipboard(ctx);
            }
            Err(e) => self.toast_error(what, e),
        };
    }

    /// `Copy Path` / `Copy Name` over the match set (`quick-find.js:703-745`): the *text* clipboard,
    /// which is what makes the result usable outside the app — the same block [`Self::copy_lines`]
    /// writes for the pane, Go's `paths.join('\n') + '\n'` (`context-menu.js:582-591`) without the
    /// trailing newline.
    pub(crate) fn found_copy_text(&mut self, paths: &[AbsPath], named: bool, ctx: &egui::Context) {
        if paths.is_empty() {
            self.nothing_selected(if named { "copy name" } else { "copy path" });
            return;
        }
        let lines: Vec<String> = paths
            .iter()
            .map(|path| path_text(path.as_path(), named))
            .collect();
        self.copy_lines(&lines, ctx);
        self.notices.post(
            toast::Level::Success,
            format!(
                "copied {}s of {} found item(s) to the system clipboard",
                if named { "name" } else { "path" },
                paths.len()
            ),
        );
    }

    /// Build the [`DeleteReq`] for a pane-initiated delete, filling the Size Tree's delta seam
    /// (`size-tree` §8.5) when — and only when — the shown tab is a live Size Tree on a host
    /// folder: each selected row's best-known totals ride along as [`SizeHint`]s (dir rows from
    /// `Tab::sizes`, which may answer `(0, 0)` — the service then uses its own row or falls back;
    /// file rows from the entry's own `st_size`), so the job subtracts ancestors in place instead
    /// of deleting their rows and re-walking. Every other tab shape gets the credit-free request
    /// — `DeleteReq::to_trash`/`permanent` defaults — and the §9.1 funnel runs unchanged
    /// (`size-cache` §9.2's triple, today's behaviour; product rule D4 also keeps quick-find's
    /// `DeleteFound` credit-free, so it never routes through here).
    ///
    /// When crediting, the subject keys are also **removed** from `Tab::sizes`/`sizes_partial`
    /// here, at click time: the re-arm pass snapshots the keys the tab *held* (`held`,
    /// `resolve_tab_sizes`), and a subject the engine is about to stop answering must not be on
    /// that list, or its own deletion would re-arm the gate the delta exists to keep shut. A
    /// *failed* delete therefore shows `--` for that row until a fold-out refresh or the next
    /// fresh-on-entry re-walk re-asks it (§8.5's rescan is the true self-heal) — rarer than the
    /// delta it protects.
    fn delete_req(&mut self, slot: PaneSlot, sources: Vec<AbsPath>, permanent: bool) -> DeleteReq {
        let mut credits: Vec<SizeHint> = Vec::new();
        if let Some(ix) = self.shown_tab_index(slot)
            && let Some(tab) = self.model.tab_at_mut((slot, ix))
            && tab.flat == FlatMode::SizeTree
            && !matches!(tab.path.store, zenman_core::path::VfsKind::Archive { .. })
        {
            for path in &sources {
                let row = tab
                    .all_rows()
                    .find(|e| tab.row_abs(e).as_ref() == Some(path));
                match row {
                    Some(e) if e.is_dir => {
                        let (bytes, files) = tab
                            .sizes
                            .get(path)
                            .map(|f| (f.bytes, f.files.unwrap_or(0)))
                            .unwrap_or((0, 0));
                        credits.push(SizeHint {
                            path: path.clone(),
                            is_dir: true,
                            bytes,
                            files,
                        });
                    }
                    Some(e) => credits.push(SizeHint {
                        path: path.clone(),
                        is_dir: false,
                        bytes: e.size.max(0) as u64,
                        files: 1,
                    }),
                    // A source the tree cannot name as a row gets no hint: the job falls back
                    // to the §9.2 triple for it, exactly the credit-free behaviour.
                    None => {}
                }
            }
            if !credits.is_empty() {
                for path in &sources {
                    tab.sizes.remove(path);
                    tab.sizes_partial.remove(path);
                }
                tab.note_sizes_changed();
            }
        }
        let req = if permanent {
            DeleteReq {
                sources,
                mode: DeleteMode::Permanent,
                // The confirm *is* the opt-in plan **D6** asks for: the user has just been told,
                // in the dialog's own words, that nothing is recoverable.
                permanent_fallback: true,
                size_credits: Vec::new(),
            }
        } else {
            DeleteReq::to_trash(sources)
        };
        if credits.is_empty() {
            req
        } else {
            req.with_size_credits(credits)
        }
    }

    /// <kbd>Delete</kbd> — **the trash path** (plan **D6**): `DeleteReq::to_trash`, which never
    /// escalates to destroying bytes without the user's answer. The tab reloads itself through the
    /// `DirChanged` the job emits.
    fn run_delete(&mut self, slot: PaneSlot) {
        let sources = self.selection_abs(slot);
        if sources.is_empty() {
            self.nothing_selected("delete");
            return;
        }
        let req = self.delete_req(slot, sources, false);
        let origin = self.session.next_origin();
        match self.session.delete(&req, origin) {
            Ok(Receipt::Running { job, origin }) => self.note_running(slot, job, origin),
            Ok(Receipt::Done(report)) => self.notices.post(
                toast::Level::Success,
                format!("delete: {}", report.summary()),
            ),
            Err(e) => self.toast_error("delete", e),
        }
    }

    /// Navigate the shown tab of `slot` to `path` and list it (the Enter-on-a-directory path).
    fn navigate_shown(&mut self, slot: PaneSlot, path: FsPath) {
        self.remember_selection(slot);
        if let Some(tab) = self
            .model
            .panes
            .get_mut(&slot)
            .and_then(|p| p.active_tab_mut())
        {
            tab.navigate_to(path.clone(), tab_title(&path));
        }
        self.list(slot, false, false);
    }
}

/// The octal spelling of a listing's mode text (`-rwxr-xr-x` → `755`), for the chmod prompt's seed.
///
/// The listing carries Go's `fs.FileMode.String()` form, not octal, so the decode goes through core's
/// own parser and the re-encode through [`octal_text`](zenman_core::ops::chmod::octal_text) — the same
/// pair `ChmodReq::new` writes to the undo log, so the number in the prompt is the number in the log.
fn octal_text_of(mode: &str) -> String {
    // Go's `fs.FileMode.String()` is `<type><9 permission glyphs>`; the permission run is the tail, and
    // the special-bit glyphs (`s`, `t`) sit inside it, so taking the run from the end is exact.
    let glyphs: Vec<char> = mode
        .chars()
        .rev()
        .take_while(|c| matches!(c, 'r' | 'w' | 'x' | '-' | 's' | 't' | 'S' | 'T'))
        .take(9)
        .collect();
    if glyphs.len() != 9 {
        // Nothing to decode: Go's own prompt default, which is what the field would have shown anyway.
        return "755".to_string();
    }
    let mut bits = 0u32;
    for (ix, glyph) in glyphs.iter().rev().enumerate() {
        if *glyph != '-' {
            bits |= 0o400 >> ix;
        }
    }
    zenman_core::ops::chmod::octal_text(ModeBits::from_bits_retain(bits))
}

/// The nearest row at or after `target` that is an entry row rather than a flat listing's group
/// header (falling back to the closest one before it), so an arrow key can never land on a header.
fn nearest_selectable(
    target: usize,
    len: usize,
    selectable: impl Fn(usize) -> bool,
) -> Option<usize> {
    (target..len).find(|ix| selectable(*ix)).or_else(|| {
        (0..=target.min(len.saturating_sub(1)))
            .rev()
            .find(|ix| selectable(*ix))
    })
}

/// The tab's title: the last path segment, `/` for the store root (Go used the same rule in
/// `tabs.js`, where the tab's text was the directory name).
#[must_use]
pub fn tab_title(path: &FsPath) -> String {
    match path.last_segment() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => "/".to_string(),
    }
}

/// `true` when `tab` is the pane that holds `path` — the directory the reveal asked for, and the one
/// its rows are keyed against.
fn lists_parent(tab: &crate::state::Tab, path: &AbsPath) -> bool {
    path.parent()
        .is_some_and(|parent| tab.path == FsPath::from_abs(parent))
}

/// The listing row a revealed name answers to, or `None` when the page does not carry it.
///
/// The name is the whole test in a plain listing, where a row is its own entry; in a flat one the
/// same name can appear at two depths, and then the *first* is what Go's `selectedPaths.add(itemPath)`
/// matched too (its `rel_path` was the full path from the search root, not from the listing).
fn row_named(tab: &crate::state::Tab, name: &str) -> Option<usize> {
    tab.entries
        .entries
        .iter()
        .position(|entry| crate::state::Tab::row_key(entry) == name)
}

/// The first three names of a doomed set, plus Go's `and N more` tail — the line both destructive
/// confirms print, because a bare count does not tell the user *which* items they are answering for.
fn named_summary(paths: &[AbsPath]) -> String {
    let count = paths.len();
    let mut named: Vec<String> = paths
        .iter()
        .take(3)
        .map(|path| {
            path.as_path().file_name().map_or_else(
                || path.as_path().display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        })
        .collect();
    if count > named.len() {
        named.push(format!("and {} more", count - named.len()));
    }
    named.join(", ")
}

/// One line of `Copy path` / `Copy name` for a listing row.
fn path_text(path: &std::path::Path, named: bool) -> String {
    if named {
        path.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// …for a folder chip: [`FsPath`]'s own [`std::fmt::Display`] rule, so a crumb inside an archive copies
/// its `host/member/relative` spelling and not the container's.
fn folder_text(folder: &FsPath, named: bool) -> String {
    if named {
        folder.last_segment().unwrap_or_default().to_owned()
    } else {
        folder.to_string()
    }
}

/// The shell's build-step number, echoed in the status line (`apps/zenman` prints the crate
/// constants separately).
pub const SHELL_STEP: u32 = 7;

/// Is this dock panel part of the current grid? (the `registered` predicate of plan F17).
fn is_registered(panel: &dock::DockId) -> bool {
    // Every slot the grid can have is "registered" — the grid shape lives in the `Layout` itself,
    // and `reconcile` only asks this for panels the *file* named, all of which we accept.
    matches!(panel, dock::DockId::FilePane(_))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use zenman_core::platform;
    use zenman_core::session::SessionPaths;
    use zenman_core::store::config::ZenConfig;

    /// A session whose files live in memory-equivalent temp paths (tests only — the *crate* still
    /// never touches `std::fs`; `Session::open` is core's IO seam). The tree comes from the shared
    /// scratch module: `zenman-ui-test-<pid>-<seq>`, fresh per call, and reaped by the sweep once
    /// this process is gone (the tree must outlive the call — a `Session` holds its paths — so this
    /// hands back a plain `Session`, not a guard).
    pub(crate) fn memory_session() -> Session {
        let dir = crate::scratch::create("ui-test");
        let paths = SessionPaths::new(
            dir.join("config.json"),
            dir.join("action.log"),
            None,
            dir.join("probe"),
        )
        .with_db_open(1, std::time::Duration::from_millis(1));
        let (session, _notes) = Session::open(
            paths,
            ZenConfig::default(),
            platform::default_env(),
            ZenConfig::default().limits(),
        )
        .expect("session opens over a fresh temp dir");
        session
    }

    #[test]
    fn the_app_opens_with_the_persisted_grid_and_no_panes_until_the_grid_is_set() {
        let session = memory_session();
        let app = ZenApp::new(session, vec!["test boot".into()]);
        // The default mode is Single (the persisted default) — one pane, consistent grid.
        assert_eq!(app.model.panes.len(), 1);
        assert!(app.model.layout_mode_is_consistent());
        let mut app = app;
        app.set_layout(panes_for(LayoutMode::Split));
        assert_eq!(
            app.model.panes.len(),
            2,
            "the plan row: the app can open with 2 panes"
        );
        assert!(app.model.layout_mode_is_consistent());
        app.set_layout(quad_slots());
        assert!(app.model.quad());
        assert!(app.dock.layout.validate().is_ok());
    }

    #[test]
    fn a_new_pane_of_the_grid_gets_a_tab_on_the_directory_in_view() {
        let session = memory_session();
        let mut app = ZenApp::new(session, Vec::new());
        app.set_layout(panes_for(LayoutMode::Single));
        // Nothing has a tab yet, which is the start-of-run case: seeding it with `/` would take the
        // start away from the caller (apps/zenman opens the user's home).
        assert_eq!(app.fill_empty_panes(), 0, "an all-empty grid seeds nothing");
        app.open_tab(PaneSlot::Left, FsPath::ROOT);

        app.set_layout(panes_for(LayoutMode::Split));
        assert_eq!(
            shown(&app, PaneSlot::Right),
            Some(FsPath::ROOT),
            "the new pane of a split opens on the directory the user was looking at (Go's \
             `updateLayout`, split-view.js:68-74)"
        );
        assert_eq!(
            app.model.active_pane,
            PaneSlot::Left,
            "and seeding does not steal the focus"
        );

        app.set_layout(quad_slots());
        for slot in [PaneSlot::LeftBottom, PaneSlot::RightBottom] {
            assert_eq!(
                shown(&app, slot),
                Some(FsPath::ROOT),
                "the quad seeds both bottom panes ({slot:?})"
            );
        }
        // Panes that already have tabs keep them, and one tab is all a pane gets.
        app.set_layout(panes_for(LayoutMode::Single));
        app.set_layout(quad_slots());
        for slot in quad_slots() {
            let pane = &app.model.panes[&slot];
            assert_eq!(pane.tabs.len(), 1, "{slot:?} is not re-seeded: {pane:?}");
        }

        /// The shown tab's path, or `None` for a pane with nothing to show.
        fn shown(app: &ZenApp, slot: PaneSlot) -> Option<FsPath> {
            app.model
                .panes
                .get(&slot)
                .and_then(|pane| pane.active_tab())
                .map(|tab| tab.path.clone())
        }
    }

    #[test]
    fn status_line_names_panes_and_idle() {
        let session = memory_session();
        let app = ZenApp::new(session, Vec::new());
        let line = app.status_line();
        assert!(line.contains("idle"), "{line}");
        assert!(line.contains("pane"), "{line}");
    }

    #[test]
    fn startup_notes_become_toasts() {
        let session = memory_session();
        let mut app = ZenApp::new(session, Vec::new());
        app.post_startup_notes(&[StartupNote::DatabaseDisabled {
            reason: "locked".into(),
        }]);
        assert_eq!(app.notices.queued().len(), 1);
    }
}

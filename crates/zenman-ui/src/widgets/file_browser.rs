//! The reusable file/folder **body**: a sidebar (bookmarks + the two recents sections), an address
//! bar, a one-click-to-enter directory list. No frame, no footer, no idea who opened it
//! (`.scratch/PLAN_file-picker.md` step 3a).
//!
//! Two cards are known to want this: the action editor's Icon `Browse…` popup (step 4) and the future
//! Quick-Launch card. That is the whole reason the body lives here rather than in `dialogs`: it owns
//! its own state and is handed [`BrowserCtx`] — a page reader and the tokens — and it never sees a
//! `ZenApp`, a `Session` or a `Dialogs`. It reports what happened ([`BrowserOutcome`], and the
//! [`Self::take_listed`] observable for "this folder was listed OK") and the owner decides what any
//! of it means, which is also what keeps the *writer* of the bookmark and recents stores in the
//! shell (plan §4.1's one-way door: a view posts, the shell acts).
//!
//! # The recents sections read a snapshot — the repair is the listing's verdict
//!
//! The body never touches the store and cannot stat anything (the io guard): the shell pushes the
//! two [`Recents`] lists exactly as it pushes [`Place`]s. Two verdicts hide a sidebar row for the
//! rest of the card's life, lazily, at paint time, with no per-entry `exists()` probe on the draw
//! thread: a **listing the engine refused** ([`FileBrowser::goto`]'s `Err`), and a **name no page
//! of a complete listing carried** — a recent-file row whose parent listed through every promised
//! page without ever showing the name ([`FileBrowser::adopt_pending_sel`]; a miss against a
//! listing that still owes a page is not a verdict, and the pending selection survives to the
//! appended page). A hidden entry is **not** deleted: the ring lives in `persist` and only its
//! cap evicts. A folder that lists again clears its verdict.
//!
//! # One click enters a directory — on purpose
//!
//! The shell's panes are Go-parity: a single click *selects*, and <kbd>Enter</kbd> or a double-click
//! opens ([`crate::panels::file_pane`], [`virtual_list::RowEvent::Activate`]). A picker is not a file
//! manager: the reference — and every OS picker — walks with one click, because the user is *going*
//! somewhere rather than *choosing* something. So this body interprets [`RowEvent::Select`] on a
//! directory row as "list it", and a row the target cannot answer for is inert. This is a deliberate
//! deviation from the pane's click semantics: **do not "fix" it to match them.**
//!
//! A row is *entered* when `is_dir` is true — **or** when it is a symlink with no extension
//! (`is_walkable`): `lstat` reports a link to a directory as `is_dir: false`
//! (`zenman_core::services::dirs`'s `FsSource::lstat` is Go's `entry.Info()`, link metadata, not the
//! target's), and a name with no extension can never be a pick, so the only honest reading is "walk".
//! If the link does not land on a directory the page read refuses and the error line says so — the
//! rule self-heals. To a picker an archive's row is a file, so archives stay inert here (entering a
//! store is the pane's `FsPath::enter`, never this body's).
//!
//! # Data: one synchronous page at a time
//!
//! [`DirService::page`] is the engine's own contract for a read that may run on the caller's thread
//! ("they never block longer than one directory"), and `FlatMode::Off` is a plain `readdir`. This body
//! deliberately does **not** go through
//! [`Session::page_dir`](zenman_core::session::Session::page_dir) — that answers with a
//! [`Receipt`](zenman_core::session::Receipt) and can hand back a job to poll, which is a two-frame
//! state machine a ~500-line view has no business owning. A page failure (permission denied, a
//! directory that vanished) becomes the card's own error line — never a toast — and leaves the
//! previous listing on screen: a picker that blanks itself on a refusal is a picker you start again.
//!
//! Paging is the pane's, minus the banner: the first page comes from [`ListDir::first`], and while the
//! engine says `has_more` the body keeps the request for the page after it (its `next` field, with the
//! cursor the page handed back) and appends on [`RowEvent::LoadMore`].

use std::sync::Arc;

use egui::{Align2, CornerRadius, Key, Pos2, Rect, ScrollArea, Sense, Ui, Vec2, vec2};

use zenman_core::entry::{DirPage, FileEntry};
use zenman_core::error::CoreError;
use zenman_core::path::FsPath;
use zenman_core::services::dirs::{DirService, ListDir};
use zenman_core::services::places::Place;

use crate::icons;
use crate::keymap::consume_key;
use crate::panels::breadcrumb::{self, NavCommand, PathBar};
// The persisted recents shape, imported the way `Place` comes from core: the file format is the
// shell store's (`persist`), the body only reads it.
use crate::persist::Recents;
use crate::theme::Tokens;
use crate::widgets::virtual_list::{
    self, ListSpec, RowColumns, RowEvent, RowHit, RowMetrics, ScrollState, SelKind,
};

// The body's own measurements (the geometry guard's rule: a point value is a name). Anything a second
// widget shares comes from `Tokens`.

/// The sidebar's width. The reference's drawer is 240 px; this is a card, not a window, so the list
/// keeps the larger half at the card's width. The column is **fixed** — the list takes what the
/// card's width leaves ([`FileBrowser::show`]), which is why nothing in either column may stretch
/// the card (the title's elision in `dialogs::file_picker` is the other half of that rule).
const SIDEBAR_W: f32 = 210.0;
/// Rows of listing the band holds. The reference's list is `max-height: 60vh`; twelve 40 px rows is the
/// same order at this card's size, and it keeps the card shorter than the harness viewport.
const LIST_ROWS: f32 = 12.0;
/// The gap between the sidebar and the list (the vertical separator sits in it).
const COLUMN_GAP: f32 = 10.0;
/// A sidebar section heading's height.
const SECTION_HEAD_H: f32 = 18.0;
/// The height a recents section's row list gets before it scrolls on its own — the reference's
/// per-list `max-height`, in rows' worth of points. The heading and the empty note stay outside
/// the cap, so an overflowing RECENT FOLDERS never pushes RECENT FILES out of the column.
///
/// The rows inside are **not virtualised**, unlike the listing beside them: the section lays out
/// up to [`RECENT_CAP`] rows per frame to show a dozen of them in this window. That is honest,
/// not an oversight — the cap bounds the cost, the card is a transient modal (a few seconds of
/// a handful of frames, not a resident pane), and a row is a `place_row` (~2 small allocations:
/// the a11y label, the hover text). Should the cap ever grow by an order of magnitude, the
/// sections are where to reach for the scroller the list uses.
const RECENTS_MAX_H: f32 = 132.0;
/// The width a recents row keeps free at its right edge for the bookmark star marker. Reserved on
/// every row, starred or not (DECISION §5.7: an unreserved hover-reveal width resizes rows).
const STAR_MARK_W: f32 = 16.0;
/// A sidebar row's leading icon box, and the gap after it.
const PLACE_ICON: f32 = 16.0;
const PLACE_ICON_GAP: f32 = 8.0;
/// The inset of a row's content from its left edge (the drawer's `padding: 10px 12px`, at this scale).
const ROW_INSET: f32 = 6.0;
/// The ellipsis that stands in for a name the row cannot fit. Three ASCII dots, because rule 11 lets a
/// symbol paint only when the installed stack has a face for it (and `…` costs a measurement to fit).
const ELLIPSIS: &str = "...";
/// What row 0 prints, and the hover text that says what it is. The accessible *name* is the printed
/// `..`: it is unique in the tree (the pane's own up button is named "Parent directory"), so a test
/// and a screen reader both reach the row by the same word the user reads.
const PARENT_LABEL: &str = "..";
const PARENT_HINT: &str = "Parent directory";
/// The scroll area's id salt and the row ids' (`Id::unique` answers the same id every frame in this
/// fork, so the *name* carries the identity — see `ResultMenu`'s note on the same trap).
const LIST_ID: &str = "zenman-file-browser-list";
const ROW_ID: &str = "zenman-file-browser-row";
/// The sidebar's three section titles, in the reference's order.
const BOOKMARKS_HEAD: &str = "Bookmarks";
const RECENT_FOLDERS_HEAD: &str = "Recent folders";
const RECENT_FILES_HEAD: &str = "Recent files";
/// The row a section paints when it has nothing to show. The recents notes say *yet* on purpose:
/// the ring fills as the user walks, and the empty line is the proof.
const NO_BOOKMARKS: &str = "no bookmarks yet";
const NO_RECENT_FOLDERS: &str = "no recent folders yet";
const NO_RECENT_FILES: &str = "no recent files yet";
/// The accessible-name qualifiers of the sidebar rows (S4 in the picker review). A recents row,
/// a bookmark row and a list row can all carry the same basename, and `Role::Button` nodes with
/// one name are a screen-reader collision (and a kittest `get_by_label` panic). The **painted**
/// text stays the bare basename — the qualifier is only in the accessible name, which is exactly
/// what the reference's hover-text design already implies.
const A11Y_RECENT_FOLDER: &str = " (recent folder)";
const A11Y_RECENT_FILE: &str = " (recent file)";
const A11Y_BOOKMARK: &str = " (bookmark)";
/// The star's tooltip, which doubles as its accessible name.
const STAR_ON: &str = "Remove this folder from bookmarks";
const STAR_OFF: &str = "Bookmark this folder";

/// What the body was aimed at, and therefore which rows it will have.
///
/// The type lives **here** rather than in [`crate::dialogs::file_picker`] because the body is what
/// enforces it — it decides which row is muted, which click enters, which path is a pick — and a card
/// cannot police a rule it does not evaluate. `dialogs::file_picker` re-exports it, so callers still
/// spell it `zenman_ui::dialogs::file_picker::PickerTarget`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerTarget {
    /// Only these extensions answer; an empty list means any file. A file row whose extension is not
    /// one of these paints muted and answers nothing.
    Files {
        /// The accepted extensions, lowercase and without the dot (`["svg", "png"]`).
        exts: &'static [&'static str],
    },
    /// The answer is a folder: the one the bar shows. File rows are muted and inert; directory rows
    /// are how you walk to the answer.
    Folder,
    /// Write this name into the folder the bar shows. `exts[0]` is appended to a name that carries
    /// none of the accepted extensions — the reference's behaviour, and what every OS save panel
    /// does.
    Save {
        /// The seed the name box opens with (re-seeded only at open, never under the user's keys).
        name: String,
        /// The accepted extensions, as for [`Self::Files`].
        exts: &'static [&'static str],
    },
}

impl PickerTarget {
    /// The extensions the target will take, `None` for [`Self::Folder`] (which takes no file at all).
    #[must_use]
    pub fn exts(&self) -> Option<&'static [&'static str]> {
        match self {
            Self::Files { exts } | Self::Save { exts, .. } => Some(exts),
            Self::Folder => None,
        }
    }

    /// The name the save panel opens with.
    #[must_use]
    pub fn seed_name(&self) -> Option<&str> {
        match self {
            Self::Save { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Does this row mean anything to this target?
    ///
    /// A **directory row is always answered `true`**, because walking is not choosing: refusing a
    /// folder in `Files` mode would strand the user outside the folder the file is in. What this
    /// refuses is a *file* row the target cannot take — the wrong extension in `Files`/`Save`, and
    /// every file in `Folder`.
    ///
    /// A symlink to a directory is `is_dir: false` here (`lstat` — the module doc), so it answers
    /// `false` like the file it looks like; `is_walkable` is the second door the body consults,
    /// and a row either accepted *or* walkable is live.
    #[must_use]
    pub fn accepts(&self, entry: &FileEntry) -> bool {
        if entry.is_dir {
            return true;
        }
        match self.exts() {
            None => false,
            Some([]) => true,
            Some(exts) => {
                let Some((_, ext)) = entry.name.rsplit_once('.') else {
                    return false;
                };
                // No `to_ascii_lowercase`: the comparison is one `eq_ignore_ascii_case` per
                // candidate, not an allocated lowercase copy per row per frame.
                exts.iter().any(|want| want.eq_ignore_ascii_case(ext))
            }
        }
    }

    /// The footer button's word for "yes".
    #[must_use]
    pub fn accept_label(&self) -> &'static str {
        match self {
            Self::Files { .. } => "Select File",
            Self::Folder => "Select Folder",
            Self::Save { .. } => "Save",
        }
    }

    /// The card's title. Short on purpose: the chip bar one line below already prints the full
    /// path, and an unmeasured long title used to run under the ✕ *and* stretch the shrink-wrapped
    /// card — the two visual defects (run-under, stretch) that made the columns look mis-bandged.
    #[must_use]
    pub fn title(&self) -> &'static str {
        match self {
            Self::Files { .. } => "Choose a file",
            Self::Folder => "Choose a folder",
            Self::Save { .. } => "Save as",
        }
    }
}

/// Everything a view is allowed to know about the world: the page reader and the tokens. Kept this
/// small on purpose — the same body is drawn by the step-4 card and by a Quick-Launch card later, and
/// neither should have to fake a shell to paint a listing.
pub struct BrowserCtx<'a> {
    /// The engine's directory service (`Session::dirs()`).
    pub dirs: &'a Arc<DirService>,
    /// The frame's tokens (every colour and measure comes from here — colour guard).
    pub tokens: &'a Tokens,
}

/// What drawing the body produced. [`BrowserOutcome::Picked`] is the only one the card forwards to its
/// owner; the bookmark toggle is a *request*, because the shell owns the store
/// ([`ZenApp::add_favourite_path`](crate::app::ZenApp::add_favourite_path)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserOutcome {
    /// Nothing happened.
    None,
    /// A row the target accepts was accepted (<kbd>Enter</kbd>, a double-click, or the card's footer).
    Picked(FsPath),
    /// The star. The shell writes it and hands the body a fresh snapshot
    /// ([`FileBrowser::set_places`]).
    BookmarkToggled {
        /// The folder the bar showed when the star was clicked.
        path: FsPath,
        /// `true` = it is a bookmark now.
        on: bool,
    },
}

impl BrowserOutcome {
    /// Keep the first decision made this frame: the pointer and the keyboard cannot both answer, and
    /// whichever came first is the one the user saw.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        match self {
            Self::None => other,
            some => some,
        }
    }
}

/// The body's state — everything a *listing* needs, and nothing a frame does (the card owns the
/// area, the arming and the dim).
pub struct FileBrowser {
    /// The directory on screen.
    dir: FsPath,
    /// The rows the pages so far have delivered, in the engine's order. The engine sorts dirs-first
    /// (`services/sort.rs`); this body never re-sorts.
    entries: Vec<FileEntry>,
    /// The request for the page after [`Self::entries`], `None` when the listing is complete or has
    /// not been read at all.
    next: Option<ListDir>,
    /// The listing has never been read — the frame the card opened, and the only frame this is true.
    pending: bool,
    /// The folder on show has been **listed successfully** at least once. `false` after
    /// [`Self::open`], and a refused first read leaves it `false` with the unlisted `dir` on show
    /// — which is what lets the shell refuse to record a `Save`/`Folder` answer from a folder it
    /// never saw ([`Self::dir_listed`]).
    dir_listed: bool,
    /// The row cursor: what <kbd>Enter</kbd> and the footer act on. A row index, counting the `..`
    /// row when there is one.
    sel: Option<usize>,
    /// The address field is open.
    editing: bool,
    /// Its buffer.
    buffer: String,
    /// Why the listing on screen is not the listing the user asked for. Painted as a line of its own,
    /// never a toast: the refusal is about *this* folder.
    error: Option<String>,
    /// The favourites the shell last handed over (see [`Self::set_places`]).
    places: Vec<Place>,
    /// The recents the shell last handed over (see [`Self::set_recents`]).
    recents: Recents,
    /// The folder the last *successful* page read listed, waiting for the shell to record it
    /// ([`Self::take_listed`]).
    listed: Option<FsPath>,
    /// Paths the sidebar hides: a listing the engine refused (the refused folder's own path),
    /// and a file no page of a complete listing ever carried (module doc: the two verdicts).
    /// The store keeps every entry regardless. Deduped on push ([`Self::mark_gone`]): a
    /// repeated refusal must not grow the list.
    gone: Vec<String>,
    /// A recent-file row's promise: the file a click asked to pre-select, and the **one** listing
    /// allowed to keep it ([`Self::adopt_pending_sel`]).
    pending_sel: Option<PendingSel>,
    /// The list's scroller.
    scroll: ScrollState,
}

impl FileBrowser {
    /// Aim the body at `initial` and mark it for its first read. The read happens in the first
    /// [`Self::show`], because the page reader only arrives with the frame.
    #[must_use]
    pub fn open(initial: FsPath) -> Self {
        Self {
            dir: initial,
            entries: Vec::new(),
            next: None,
            pending: true,
            dir_listed: false,
            sel: None,
            editing: false,
            buffer: String::new(),
            error: None,
            places: Vec::new(),
            recents: Recents::default(),
            listed: None,
            gone: Vec::new(),
            pending_sel: None,
            scroll: ScrollState::default(),
        }
    }

    /// The folder the bar shows — what a [`PickerTarget::Folder`] answer is.
    #[must_use]
    pub fn dir(&self) -> &FsPath {
        &self.dir
    }

    /// The rows on screen.
    ///
    /// Read by the *tests* today (the suite asserts the live set without cloning entries); the
    /// card's own decisions go through [`Self::picked_file`], which is the row the cursor sits on,
    /// not a walk of the list.
    #[must_use]
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// The row cursor, as an index into the drawn list.
    #[must_use]
    pub fn cursor(&self) -> Option<usize> {
        self.sel
    }

    /// Why the listing on screen is not the one that was asked for.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Rows in the drawn list (the `..` row counted when it is there).
    #[must_use]
    pub fn rows(&self) -> usize {
        self.entries.len() + usize::from(self.has_parent())
    }

    /// What row `ix` prints — the **test's** view of the listing (the body paints from
    /// its own `row` accessor; nothing but the suite calls this).
    #[must_use]
    pub fn row_label(&self, ix: usize) -> Option<String> {
        match self.row(ix)? {
            Row::Parent => Some(PARENT_LABEL.to_string()),
            Row::Entry(entry) => Some(entry.name.clone()),
        }
    }

    /// The file the cursor sits on, if it sits on one the target accepts. The card's footer asks.
    #[must_use]
    pub fn picked_file(&self, target: &PickerTarget) -> Option<&FileEntry> {
        let ix = self.sel?;
        match self.row(ix)? {
            Row::Entry(entry) if target.accepts(entry) && !entry.is_dir => Some(entry),
            _ => None,
        }
    }

    /// `true` while the listing has a page the engine has promised but not delivered (the `next`
    /// request). Test-only reader for the paging assertions; the body acts on the request itself.
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.next.is_some()
    }

    /// Has the folder on show been **listed successfully** at least once? `false` until the first
    /// read lands, and the card's very first read being refused leaves it `false` with the
    /// unlisted folder still on show. The shell asks before recording an answer's path in the
    /// recents ring: a `Save` answer is `dir().join(name)`, and a folder nobody ever listed is
    /// not a place the user picked in.
    #[must_use]
    pub fn dir_listed(&self) -> bool {
        self.dir_listed
    }

    /// The favourites the sidebar paints. The shell owns the store and pushes the snapshot: once at
    /// open, and after every [`BrowserOutcome::BookmarkToggled`]. That is why this is a cache and not
    /// a per-frame [`Session::places`](zenman_core::session::Session::places) — the Places drawer
    /// already pays one clone per frame (`panels::side_panel`), and a second one for a card that lives
    /// for three seconds is a filesystem probe per frame for nothing.
    pub fn set_places(&mut self, places: Vec<Place>) {
        self.places = places;
    }

    /// The recents the two recents sections paint. Pushed by the shell — the owner of the ring is
    /// [`crate::persist`], and the body only reads the snapshot, exactly as with
    /// [`Self::set_places`]: once at open, and after every change the shell recorded (a listing
    /// that landed, a file that was accepted). Never re-read per frame.
    pub fn set_recents(&mut self, recents: Recents) {
        self.recents = recents;
    }

    /// The folder the last successful listing produced, if the shell has not collected it yet.
    /// **The listing is the event, and only a walk the *user* caused is a listing**: a read the
    /// engine refused answers nothing here, so a bad address can never become a recent, and
    /// neither does the **arrival listing** — the first read after [`Self::open`] (the card
    /// defaults to the pane's folder; landing there was not the user choosing to pick in it).
    /// The shell records what it collects in the ring and pushes the fresh snapshot back with
    /// [`Self::set_recents`].
    #[must_use]
    pub fn take_listed(&mut self) -> Option<FsPath> {
        self.listed.take()
    }

    /// Open the address field, holding the path the bar shows — the same thing a click on the bar's
    /// free space or on its pencil does.
    ///
    /// **Test-only today**: the suite cannot always tell this bar's pencil from a pane's. Step 4's
    /// chord (and the Escape door's test) are the callers this is kept public for.
    pub fn open_address(&mut self) {
        self.buffer = self.dir.to_string();
        self.editing = true;
    }

    /// Cancel the address field: forget the buffer, go back to chips. The same close path
    /// [`crate::panels::breadcrumb`] takes when <kbd>Escape</kbd> reaches the field itself —
    /// [`crate::dialogs::file_picker::escape_first`] now takes the key *before* the draw (a card
    /// underneath must never see it), so the cancel happens here.
    pub fn cancel_address(&mut self) {
        self.buffer.clear();
        self.editing = false;
    }

    /// The address field is open (the bar is a text field now, not a trail). `ZenApp`'s Escape door
    /// asks: while the field is up, <kbd>Escape</kbd> belongs to it — the breadcrumb's own rule.
    #[must_use]
    pub fn editing_address(&self) -> bool {
        self.editing
    }

    /// Draw the body and report what it produced.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &BrowserCtx<'_>,
        target: &PickerTarget,
    ) -> BrowserOutcome {
        if self.pending {
            let here = self.dir.clone();
            self.goto(ctx.dirs, here);
        }
        let mut outcome = self.read_keys(ui, ctx, target);
        // The address bar and its star, on ONE line (see [`Self::show_path_bar`]'s note): the
        // star's width is subtracted from the trail's budget *first*, which is the same trick that
        // keeps the pane's pencil button on screen. The bookmark read happens once per frame here
        // and is handed down — `is_bookmarked` allocates the dir's string form, and the frame used
        // to pay that twice.
        let bookmarked = self.is_bookmarked();
        let mut navs: Vec<NavCommand> = Vec::new();
        let mut star = false;
        self.show_path_bar(ui, ctx.tokens, bookmarked, &mut navs, &mut star);
        self.apply_navs(ctx, navs);
        if star {
            // `bookmarked` is the state the user saw when they clicked; one pointer answers one
            // press, so the bar cannot also have moved this frame.
            outcome = outcome.or(BrowserOutcome::BookmarkToggled {
                path: self.dir.clone(),
                on: !bookmarked,
            });
        }
        // Sidebar and listing, side by side. The band is reserved before either column is built, so
        // the scroller has a height to measure against (15c D6: a `ScrollArea` loose in a free
        // `Area` realises one row).
        let list_h = ctx.tokens.row_height * LIST_ROWS;
        let mut navs: Vec<NavCommand> = Vec::new();
        let mut events: Vec<RowEvent> = Vec::new();
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(SIDEBAR_W, list_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    self.show_sidebar(ui, ctx.tokens, list_h, &mut navs);
                },
            );
            ui.separator();
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), list_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    events = self.show_list(ui, ctx, target);
                },
            );
        });
        outcome = outcome.or(self.apply_rows(ctx, target, &events));
        self.apply_navs(ctx, navs);
        self.show_status(ui, ctx.tokens);
        outcome
    }

    // ---------------------------------------------------------------------------- the data

    /// Walk to `path` and list it. A refusal leaves the body exactly where it was, with the reason on
    /// show — which is why the read happens before the `dir` field moves.
    fn goto(&mut self, dirs: &Arc<DirService>, path: FsPath) {
        if path == self.dir && !self.pending {
            // Re-committing the folder that is already shown (the address field reopened holding
            // it, Enter with nothing typed) *is* the user's way of saying "I gave up on that
            // typo" — the listing on screen is the good one, so the error line goes away even
            // though there is nowhere new to walk to.
            self.error = None;
            // The rows on screen *are* the listing the pending selection was aimed at.
            self.adopt_pending_sel();
            return;
        }
        let arrival = self.pending;
        let req = ListDir::first(path.clone());
        match dirs.page(&req) {
            Ok(page) => {
                let here = path.to_string();
                self.dir = path;
                self.pending = false;
                self.dir_listed = true;
                self.entries = page.entries.clone();
                self.next = next_request(&req, &page);
                self.error = None;
                self.sel = None;
                // A folder that lists again is not gone; and a folder that just listed is one the
                // shell should have in its ring (`take_listed`) — *unless* this is the arrival
                // listing the card opened on, which the user did not choose (module doc of
                // `take_listed`).
                self.gone.retain(|gone| gone != &here);
                if !arrival {
                    self.listed = Some(self.dir.clone());
                }
                // Back to the top of a listing the user has not seen yet…
                self.scroll.jump_to_row = Some(0);
                self.scroll.reset_load_more();
                // …unless a recent-files row armed a name to pre-select; this is the landing
                // frame, and the adopted row scrolls itself into view instead.
                self.adopt_pending_sel();
            }
            Err(e) => {
                // The refusal *is* the answer: do not re-`readdir` a directory that said no on every
                // frame, and do not throw away the rows that are still on screen.
                self.pending = false;
                self.error = Some(e.user_message());
                // The engine's verdict on this path: hide its sidebar row (the store keeps the
                // entry — see the module-level note on the two verdicts). Deduped: a refusal that
                // repeats must not repeat the row's burial.
                self.mark_gone(&path.to_string());
                // A pending pre-selection aimed *into* this folder can never land; drop it rather
                // than let it adopt a same-named row in an unrelated listing. One armed for
                // another folder is none of this refusal's business — it keeps its promise.
                if self
                    .pending_sel
                    .as_ref()
                    .is_some_and(|pending| pending.folder == path)
                {
                    self.pending_sel = None;
                }
            }
        }
    }

    /// If a recent-files row armed a name *for this listing*, put the cursor on that row (the
    /// reference's behaviour: jump to the parent *and* pre-select the file). The promise is
    /// scoped to the folder it was armed for — any other listing neither keeps nor breaks it —
    /// and it is held while the engine still owes a page: a name missing from the first page of a
    /// paginated folder has not been refused anything, so the promise survives to the appended
    /// page (`load_more` asks again). Only a miss against a **complete** listing is the engine's
    /// verdict on the file: the entry then joins `gone` (hidden in the sidebar, kept in the
    /// ring — only the cap evicts) and the selection stays empty.
    fn adopt_pending_sel(&mut self) {
        let Some(pending) = self.pending_sel.take() else {
            return;
        };
        if pending.folder != self.dir {
            // The promise was armed for another folder; this listing cannot judge it.
            self.pending_sel = Some(pending);
            return;
        }
        if let Some(ix) = self.row_of_name(&pending.name) {
            self.sel = Some(ix);
            self.scroll.jump_to_row = Some(ix);
            return;
        }
        if self.next.is_some() {
            // A page is still owed: not-found proves nothing yet. Keep the promise and let the
            // next appended page answer for it.
            self.pending_sel = Some(pending);
            return;
        }
        // Every promised page has landed and none carried the name: the verdict.
        self.mark_gone(&pending.raw);
    }

    /// Hide a path's sidebar row — deduped, because `gone` is a `Vec` and a repeated refusal or
    /// a repeated miss must not grow it.
    fn mark_gone(&mut self, raw: &str) {
        if !self.gone.iter().any(|gone| gone == raw) {
            self.gone.push(raw.to_string());
        }
    }

    /// The drawn-list row of the entry called `name`, `None` when the listing has none.
    #[must_use]
    fn row_of_name(&self, name: &str) -> Option<usize> {
        let ix = self.entries.iter().position(|entry| entry.name == name)?;
        Some(ix + usize::from(self.has_parent()))
    }

    /// Append the page after the rows on screen, if the engine says there is one.
    ///
    /// A *failed* page drops the pending request and says so in the error line — the chosen rule
    /// (and the difference from `goto`'s failure, which keeps the old refusal): keeping the latch
    /// armed would strand the rest of the listing in silence, and disarming it for a retry would
    /// re-read the failing directory **every frame** the pointer sits at the bottom (the scroller
    /// fires again as long as `at_bottom` holds). "The rest of this folder is unavailable" is the
    /// honest sentence; walking out and back in (a fresh [`Self::goto`]) is the recovery, and the
    /// test (`a_failed_next_page_says_the_rest_is_unavailable_and_a_reenter_pages_again`) proves
    /// the folder is pageable afterwards.
    fn load_more(&mut self, dirs: &Arc<DirService>) {
        let Some(req) = self.next.clone() else {
            return;
        };
        match dirs.page(&req) {
            Ok(page) => {
                self.entries.extend_from_slice(&page.entries);
                self.next = next_request(&req, &page);
                self.error = None;
                // The latch is per row count: the rows just added may need no scrolling at all, and
                // the bottom must be able to ask again.
                self.scroll.reset_load_more();
                // The appended page gets the chance the landing frame did not: a pending
                // pre-selection whose row lives past the first page adopts here (or, once the
                // listing is complete, answers for itself).
                self.adopt_pending_sel();
            }
            Err(e) => {
                // Drop the request (see the doc): the card says the rest is unavailable rather
                // than quietly never asks for it again.
                self.next = None;
                self.error = Some(format!(
                    "{} — the rest of this folder is unavailable",
                    e.user_message()
                ));
                // The listing is now as complete as it will ever be, so a pending pre-selection
                // aimed here is answered by the rows that did land — the same rule `adopt_pending_sel`
                // states, with the unreadable rest counted as "not there".
                self.adopt_pending_sel();
            }
        }
    }

    // ---------------------------------------------------------------------------- the rows

    /// `true` when row 0 is the `..` row — i.e. when there is somewhere to go up to. At a filesystem
    /// root there is not, and the row is not drawn.
    #[must_use]
    fn has_parent(&self) -> bool {
        self.dir.parent().is_some()
    }

    /// What row `ix` is: the walk-out row, or an entry. `None` for a row that has gone away.
    #[must_use]
    fn row(&self, ix: usize) -> Option<Row<'_>> {
        let entry_ix = if self.has_parent() {
            if ix == 0 {
                return Some(Row::Parent);
            }
            ix - 1
        } else {
            ix
        };
        self.entries.get(entry_ix).map(Row::Entry)
    }

    /// The path of the entry row `ix`, for a pick.
    #[must_use]
    fn row_path(&self, ix: usize) -> Option<FsPath> {
        let Row::Entry(entry) = self.row(ix)? else {
            return None;
        };
        self.dir.join(&entry.name).ok()
    }

    /// The keys the list owns — read here and *taken* here, because `consume_key` deletes the event,
    /// which is the only way the arrow lands on the row cursor and not on the pane underneath.
    ///
    /// A focused text field owns its own keys (the address field, the card's name box) — the shell's
    /// own rule (`ZenApp::handle_keys` stands down for `text_edit_focused`), repeated here so the
    /// caret in an address is not moved by a list the field is sitting on.
    fn read_keys(
        &mut self,
        ui: &mut Ui,
        ctx: &BrowserCtx<'_>,
        target: &PickerTarget,
    ) -> BrowserOutcome {
        if ui.ctx().text_edit_focused() {
            return BrowserOutcome::None;
        }
        if consume_key(ui, Key::ArrowDown) {
            self.move_cursor(1);
        }
        if consume_key(ui, Key::ArrowUp) {
            self.move_cursor(-1);
        }
        if consume_key(ui, Key::Enter) {
            return self
                .activate_cursor(ctx.dirs, target)
                .unwrap_or(BrowserOutcome::None);
        }
        BrowserOutcome::None
    }

    /// Go's arrow rule, borrowed from `quick_find`: the cursor cycles, and from "nothing selected"
    /// Down lands on the first row and Up on the last.
    fn move_cursor(&mut self, delta: i32) {
        let len = match i32::try_from(self.rows()) {
            Ok(len) if len > 0 => len,
            _ => return,
        };
        // "Nothing selected" is not row `-1`: from there Up wraps to the LAST row (the old
        // `-1 + delta` made it land on the third row — `(-2).rem_euclid(len)` — while the doc said
        // "the last"), and Down takes the first.
        let next = match self.sel {
            Some(ix) => (i32::try_from(ix).unwrap_or(0) + delta).rem_euclid(len),
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        self.sel = usize::try_from(next).ok();
        // Bring the row the cursor just landed on into view, whatever the scroller thinks.
        self.scroll.jump_to_row = self.sel;
    }

    /// <kbd>Enter</kbd> on the cursor: walk in, or answer.
    fn activate_cursor(
        &mut self,
        dirs: &Arc<DirService>,
        target: &PickerTarget,
    ) -> Option<BrowserOutcome> {
        let ix = self.sel?;
        self.activate(dirs, target, ix)
    }

    /// The same decision for a row the pointer named.
    fn activate(
        &mut self,
        dirs: &Arc<DirService>,
        target: &PickerTarget,
        ix: usize,
    ) -> Option<BrowserOutcome> {
        match self.row(ix)? {
            Row::Parent => {
                let parent = self.dir.parent()?;
                self.goto(dirs, parent);
                None
            }
            Row::Entry(entry) => {
                if entry.is_dir || is_walkable(entry) {
                    // Dirs walk; so does an extension-less symlink (`is_walkable`: `lstat` says a
                    // link to a directory is not one, and only a walk can find out the truth — a
                    // lie the page read's refusal will tell, in the error line, from the listing
                    // that stayed on screen).
                    let path = self.dir.join(&entry.name).ok()?;
                    self.goto(dirs, path);
                    return None;
                }
                if !target.accepts(entry) {
                    return None;
                }
                let path = self.row_path(ix)?;
                Some(BrowserOutcome::Picked(path))
            }
        }
    }

    /// A single click. On a directory row this **enters it** (module doc: the deliberate deviation);
    /// on a file row it only moves the cursor, and the footer or <kbd>Enter</kbd> answers.
    fn click(
        &mut self,
        dirs: &Arc<DirService>,
        target: &PickerTarget,
        ix: usize,
    ) -> Option<BrowserOutcome> {
        let is_dir_row = match self.row(ix)? {
            Row::Parent => true,
            Row::Entry(entry) => entry.is_dir || is_walkable(entry),
        };
        self.sel = Some(ix);
        if is_dir_row {
            // The deliberate deviation: one click *walks*.
            return self.activate(dirs, target, ix);
        }
        // A file row only moves the cursor. The footer or <kbd>Enter</kbd> answers, which is what
        // leaves the pointer's second click something to be.
        None
    }

    /// Turn the scroller's events into state, and into the outcome the card wants.
    fn apply_rows(
        &mut self,
        ctx: &BrowserCtx<'_>,
        target: &PickerTarget,
        events: &[RowEvent],
    ) -> BrowserOutcome {
        let mut out = BrowserOutcome::None;
        for event in events {
            match event {
                RowEvent::LoadMore => self.load_more(ctx.dirs),
                RowEvent::Select { ix, .. } => {
                    if let Some(picked) = self.click(ctx.dirs, target, *ix) {
                        out = out.or(picked);
                    }
                }
                RowEvent::Activate { ix } => {
                    // The pointer's double-click, gated on the cursor the FIRST click left behind.
                    // Without the gate a double-click on a *folder* row answered for a row the
                    // user never pointed at: release #1 navigated (`sel` reset), and release #2
                    // landed on the NEW listing at the same pointer position — `Activate{ix}` there
                    // is a stray `Picked` (or one more level down in `Folder` mode). The keyboard
                    // path needs no gate; it reads `sel` itself (`activate_cursor`).
                    if self.sel != Some(*ix) {
                        continue;
                    }
                    if let Some(picked) = self.activate(ctx.dirs, target, *ix) {
                        out = out.or(picked);
                    }
                }
                // This list never emits them: no right-click menu, no groups, no drags in a
                // picker, and no Size Tree (a picker lists folders, it does not size them). The
                // key-carrying twins included — a picker has no tree and never resolves a key.
                RowEvent::Context { .. }
                | RowEvent::ContextKey { .. }
                | RowEvent::ActivateKey { .. }
                | RowEvent::DndGrabKey { .. }
                | RowEvent::GroupToggle { .. }
                | RowEvent::NodeToggle { .. }
                | RowEvent::LoadMoreNode { .. }
                | RowEvent::DndGrab { .. }
                | RowEvent::CopyTarget { .. } => {}
            }
        }
        out
    }

    /// Answer the address bar. A refused address keeps the field open — the pane's behaviour is to
    /// close it and toast, see [`breadcrumb`]'s split — and keeps the listing it had.
    fn apply_navs(&mut self, ctx: &BrowserCtx<'_>, navs: Vec<NavCommand>) {
        for nav in navs {
            match nav {
                NavCommand::Navigate(path) => self.goto(ctx.dirs, path),
                NavCommand::BadAddress(msg) => {
                    self.error = Some(msg);
                    self.editing = true;
                }
                // A folder menu belongs to a pane, and this is not one.
                NavCommand::FolderContext { .. } => {}
            }
        }
    }

    // ---------------------------------------------------------------------------- the pieces

    /// The address bar and its star, on **one line**.
    ///
    /// The line is one `ui.horizontal`: `breadcrumb::show_path_bar` allocates its trail through
    /// `allocate_ui_with_layout`, which in a TopDown parent is one whole item — the star drawn
    /// after it would go to the FOLLOWING line, hard-left, the reserved width subtracted for
    /// nothing and the card a `nav_button` taller than designed. Inside the `horizontal` the
    /// trail's box is `available_width - (nav_button + COLUMN_GAP)` and the star sits at the
    /// line's right end (`the_star_shares_the_address_bar_s_line_and_sits_at_its_right_end`).
    fn show_path_bar(
        &mut self,
        ui: &mut Ui,
        tokens: &Tokens,
        bookmarked: bool,
        navs: &mut Vec<NavCommand>,
        star: &mut bool,
    ) {
        let reserved = tokens.nav_button + COLUMN_GAP;
        let mut bar = PathBar {
            path: &self.dir,
            editing: &mut self.editing,
            buffer: &mut self.buffer,
        };
        ui.horizontal(|ui| {
            breadcrumb::show_path_bar(ui, &mut bar, tokens, reserved, &mut |nav| navs.push(nav));
            // Push the star to the right end: the trail's box left `reserved` behind, the star
            // takes `nav_button` of it, and the `COLUMN_GAP` in between is the gap.
            let gap = (ui.available_width() - tokens.nav_button).max(0.0);
            ui.add_space(gap);
            *star = star_button(ui, tokens, bookmarked);
        });
    }

    /// The sidebar: BOOKMARKS, RECENT FOLDERS, RECENT FILES — the reference's three sections, in
    /// its order, in one scrollable column. Each recents list is capped on its own
    /// ([`RECENTS_MAX_H`], the reference's per-list `max-height`) so a full RECENT FOLDERS never
    /// pushes RECENT FILES away; the whole column still scrolls.
    ///
    /// A recents row prints the basename and carries the full path as its hover text (the
    /// reference does exactly this); a folder row walks, a file row walks to its parent and arms
    /// the file for pre-selection ([`FileBrowser::adopt_pending_sel`]). A recents folder that is
    /// also bookmarked wears the star; a row whose path is in [`FileBrowser::gone`] — hidden, not
    /// deleted, because the ring lives in `persist` and only the cap evicts — is one the engine
    /// refused to list, or a name no page of a *complete* listing ever carried (module doc). The
    /// accessible names of these rows are qualified ([`A11Y_RECENT_FOLDER`] and friends): the
    /// painted text stays the bare basename, but the same word can be a list row, a crumb chip
    /// and a sidebar row in one frame, and a screen reader must not hear three identical buttons.
    fn show_sidebar(
        &mut self,
        ui: &mut Ui,
        tokens: &Tokens,
        height: f32,
        navs: &mut Vec<NavCommand>,
    ) {
        let places = std::mem::take(&mut self.places);
        let recents = std::mem::take(&mut self.recents);
        let gone = std::mem::take(&mut self.gone);
        let mut clicked: Option<SidebarClick> = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height(height)
            .show(ui, |ui| {
                section_head(ui, tokens, BOOKMARKS_HEAD);
                if places.is_empty() {
                    empty_note(ui, tokens, NO_BOOKMARKS);
                }
                for place in &places {
                    if place_row(ui, tokens, &place.label, true, None, false, A11Y_BOOKMARK)
                        .clicked()
                    {
                        clicked = Some(SidebarClick::Walk(place.path.clone()));
                    }
                }
                recents_section(
                    ui,
                    tokens,
                    RecentsKind::Folder,
                    &recents.folders,
                    &places,
                    &gone,
                    &mut clicked,
                );
                recents_section(
                    ui,
                    tokens,
                    RecentsKind::File,
                    &recents.files,
                    &places,
                    &gone,
                    &mut clicked,
                );
            });
        self.places = places;
        self.recents = recents;
        self.gone = gone;
        match clicked {
            Some(SidebarClick::Walk(raw)) => {
                if let Ok(path) = resolve_place(&raw) {
                    navs.push(NavCommand::Navigate(path));
                }
            }
            Some(SidebarClick::OpenFile { raw, folder, name }) => {
                // The reference's jump: list the parent, and let the landing frame — or the frame
                // an appended page lands in — put the cursor on the file
                // (`adopt_pending_sel`, through `goto`/`load_more`). The promise is scoped to
                // this folder: no other listing adopts it, and no other listing can break it.
                if let Ok(path) = resolve_place(&folder) {
                    self.pending_sel = Some(PendingSel {
                        name,
                        raw,
                        folder: path.clone(),
                    });
                    navs.push(NavCommand::Navigate(path));
                }
            }
            None => {}
        }
    }

    /// The listing band: the `..` row, then one row per entry, virtualised by the shell's one
    /// scroller.
    fn show_list(
        &mut self,
        ui: &mut Ui,
        ctx: &BrowserCtx<'_>,
        target: &PickerTarget,
    ) -> Vec<RowEvent> {
        let tokens = ctx.tokens;
        let metrics = RowMetrics {
            height: tokens.row_height,
            overscan: tokens.overscan_rows,
            columns: RowColumns::LIST,
        };
        let rows = self.rows();
        let up = self.has_parent();
        let sel = self.sel;
        let has_more = self.next.is_some();
        let id = ui.scope_id().with(LIST_ID);
        let entries = &self.entries;
        let view = RowView {
            entries,
            up,
            sel,
            target,
        };
        virtual_list::show_list(
            ui,
            ListSpec {
                id,
                rows,
                metrics: &metrics,
                has_more,
            },
            move |ix| {
                // The key borrows the entry's name: `&str` hashes exactly as `String` does, so
                // the ids are byte-identical to the old `String` ones, and a frame no longer
                // allocates a name per visible row to key with.
                let name = row_name(view.entries, view.up, ix).unwrap_or_default();
                id.with((ROW_ID, name))
            },
            |ui, ix, hit| paint_row(ui, hit, ix, &view, tokens),
            &mut self.scroll,
        )
    }

    /// The error line. It is a line of the card, not a toast: the refusal is about the folder the bar
    /// shows, and it has to still be readable while the user fixes the address.
    fn show_status(&self, ui: &mut Ui, tokens: &Tokens) {
        if let Some(error) = &self.error {
            ui.label(
                egui::RichText::new(error.as_str())
                    .color(tokens.danger)
                    .size(tokens.font_size),
            );
        }
    }

    /// Is the folder on show one of the favourites the shell handed over?
    #[must_use]
    fn is_bookmarked(&self) -> bool {
        let here = self.dir.to_string();
        self.places.iter().any(|place| place.path == here)
    }
}

/// What one row of the list is.
enum Row<'a> {
    /// Row 0: walk out of the current folder.
    Parent,
    /// One entry of the listing.
    Entry(&'a FileEntry),
}

/// The request that would fetch the page after `page`, `None` when the engine says it is done.
fn next_request(req: &ListDir, page: &DirPage) -> Option<ListDir> {
    if !page.has_more {
        return None;
    }
    Some(ListDir {
        cursor: Some(page.cursor),
        ..req.clone()
    })
}

/// The name a row is keyed by, so a page landing cannot move a click from one entry to another.
/// Borrowed from the entry — `(Id, &str)` and `(Id, String)` hash identically, so switching this
/// from a `String` did not move a single row id (the ids are a widget's identity across frames;
/// changing them would re-allocate every row's response).
fn row_name(entries: &[FileEntry], up: bool, ix: usize) -> Option<&str> {
    if up && ix == 0 {
        return Some(PARENT_LABEL);
    }
    let entry_ix = ix.checked_sub(usize::from(up))?;
    entries.get(entry_ix).map(|entry| entry.name.as_str())
}

/// The symlink that walks like a folder: `lstat` reports a link to a directory as `is_dir: false`
/// (`zenman_core::services::dirs`'s `FsSource`), and a link whose *name* carries no extension can
/// never be a pick for any target — so the only useful reading is "walk", and the page read is the
/// arbiter (a link to a plain file refuses, the error line says so, the listing stays).
#[must_use]
fn is_walkable(entry: &FileEntry) -> bool {
    entry.is_symlink && !entry.is_dir && entry.name.rsplit_once('.').is_none()
}

/// Resolve a sidebar path (a `Place::path`, or a recent folder's display form) into the store's own
/// type. Every one of them is absolute, so the `cwd` only has to be a root the clamp cannot escape.
fn resolve_place(raw: &str) -> Result<FsPath, CoreError> {
    FsPath::resolve(raw, std::path::Path::new("/"), None)
}

/// What the drawn rows are: the listing, whether row 0 is the walk-out row, the cursor, and the
/// target that decides which rows are live. One struct because the crate denies `too_many_arguments`
/// and these four *are* one thing — the frame's view of the list.
struct RowView<'a> {
    entries: &'a [FileEntry],
    up: bool,
    sel: Option<usize>,
    target: &'a PickerTarget,
}

/// Draw one row and read its click. Compact by design: a glyph and the name, no size, no date — and
/// deliberately **not** [`crate::widgets::entry_row::paint_list_row`], whose four columns and
/// selection/cut model belong to the pane.
fn paint_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    ix: usize,
    view: &RowView<'_>,
    tokens: &Tokens,
) -> Option<RowEvent> {
    let RowView {
        entries,
        up,
        sel,
        target,
    } = *view;
    // The label is *borrowed* from the entry: the old code cloned a `String` here, cloned it
    // again for the closure, and `widget_info` cloned a third time, per visible row per frame.
    // The one allocation that remains is the `String` the a11y node itself owns —
    // `WidgetInfo::label` cannot borrow (the `Fn()` closure clones per call).
    let (label, icon, allowed, is_dir) = if up && ix == 0 {
        (PARENT_LABEL, Some("arrow-up"), true, true)
    } else {
        let entry_ix = ix.checked_sub(usize::from(up))?;
        let entry = entries.get(entry_ix)?;
        (
            entry.name.as_str(),
            Some(icons::icon_for(entry)),
            // A walkable symlink is a folder as far as this body cares (module doc), so it is never
            // muted and never inert.
            target.accepts(entry) || is_walkable(entry),
            entry.is_dir,
        )
    };
    let selected = sel == Some(ix);
    let hovered = hit.response.hovered();
    // The decoration is paint only: the scroller already allocated the row's one interaction rect.
    if ui.is_rect_visible(hit.rect) {
        if selected {
            ui.painter()
                .rect_filled(hit.rect, CornerRadius::ZERO, tokens.selected_row_bg);
        } else if hovered {
            ui.painter()
                .rect_filled(hit.rect, CornerRadius::ZERO, tokens.bg_hover);
        }
        let tint = if !allowed {
            // The muted row: `Tokens::disabled_text` is the shell's existing word for "this one does
            // not answer" (the same token the drawer's unavailable place and the pane's greyed
            // history button wear).
            tokens.disabled_text
        } else if selected {
            tokens.text_active
        } else {
            tokens.text_main
        };
        let x = hit.rect.min.x + ROW_INSET;
        let box_rect = Rect::from_center_size(
            Pos2::new(x + PLACE_ICON / 2.0, hit.rect.center().y),
            Vec2::splat(PLACE_ICON),
        );
        if let Some(icon) = icon {
            // A folder keeps the pane's folder colour; a refused row keeps the muted one.
            let glyph = if is_dir && allowed {
                tokens.warning
            } else {
                tint
            };
            icons::paint(ui, box_rect, icon, PLACE_ICON, glyph);
        }
        let text_x = box_rect.max.x + PLACE_ICON_GAP;
        let width = (hit.rect.max.x - text_x - ROW_INSET).max(0.0);
        ui.painter().text(
            Pos2::new(text_x, hit.rect.center().y),
            Align2::LEFT_CENTER,
            fit_text(ui, label, width, tokens),
            tokens.font(),
            tint,
        );
    }
    // One accessible node per row, named what the user reads (the pane's rule: decoration paints, the
    // row answers). This is what lets a test count and click the picker's rows. The closure borrows
    // the label and allocates the one `String` the node owns.
    if is_dir && label == PARENT_LABEL {
        // The row prints `..`; the hover text says what it does. The accessible *name* stays the
        // printed label, which is the one word the user, the test and a screen reader all share.
        hit.response.clone().on_hover_text(PARENT_HINT);
    }
    hit.response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(label.to_string());
        info
    });
    // The picker's own reading of a click, in the pane's order: a double answers before the single
    // that came with it.
    if hit.response.double_clicked() {
        return Some(RowEvent::Activate { ix });
    }
    if hit.response.clicked() {
        // A row the target refuses answers nothing at all — not even the cursor, so <kbd>Enter</kbd>
        // can never land on a row the footer would refuse to take.
        return allowed.then_some(RowEvent::Select {
            ix,
            kind: SelKind::Single,
        });
    }
    None
}

/// Trim a name to the room its cell has. A painted galley has no clip rect in this fork, so an
/// over-long name would run out of the card.
///
/// **Crate-visible** because the picker card's title elides through this same measure — the brief's
/// rule is one `fit_text`, not two.
///
/// The cut point is **binary-searched**: the measure is a real galley (unlike
/// [`crate::dialogs::quick_find`]'s estimate — see the note there for why the two differ), and the
/// old linear scan built ~700 galleys per frame on twelve long rows where `log2` builds ~10. The
/// answer is the same string: fit is monotonic in the prefix length.
pub(crate) fn fit_text(ui: &Ui, text: &str, max: f32, tokens: &Tokens) -> String {
    if text.is_empty() || max <= 0.0 {
        return String::new();
    }
    let width = |text: &str| {
        let job = egui::text::LayoutJob::simple(
            text.to_owned(),
            tokens.font(),
            tokens.text_main,
            f32::INFINITY,
        );
        ui.painter().layout_job(job).size().x
    };
    if width(text) <= max {
        return text.to_owned();
    }
    let chars = text.chars().count();
    let fits = |keep: usize| {
        let head: String = text.chars().take(keep).collect();
        let trial = format!("{head}{ELLIPSIS}");
        width(&trial) <= max
    };
    // The largest `keep` in `1..chars` whose `head + ELLIPSIS` fits: `fits` is monotonic (a longer
    // prefix is never narrower), so bisect it. `lo` stays the last known-good, `hi` the first
    // known-too-wide.
    let (mut lo, mut hi) = (0usize, chars); // `lo = 0`: bare `ELLIPSIS` is the fallback answer
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        return ELLIPSIS.to_string();
    }
    let head: String = text.chars().take(lo).collect();
    format!("{head}{ELLIPSIS}")
}

/// The star at the end of the address bar: "this folder is a bookmark".
///
/// Its width is reserved by the caller every frame, hover or no hover (DECISION §5.7: a hover-reveal
/// star that is not reserved makes the bar resize under the pointer).
fn star_button(ui: &mut Ui, tokens: &Tokens, on: bool) -> bool {
    let side = tokens.nav_button;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    if ui.is_rect_visible(rect) {
        if response.hovered() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(tokens.crumb_corner_radius),
                tokens.bg_hover,
            );
        }
        let tint = if on {
            tokens.warning
        } else if response.hovered() {
            tokens.text_active
        } else {
            tokens.text_muted
        };
        icons::paint(ui, rect, "star", tokens.row_icon_size, tint);
    }
    let tip = if on { STAR_ON } else { STAR_OFF };
    let response = response.on_hover_text(tip);
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(tip.to_string());
        info
    });
    response.clicked()
}

/// A sidebar section's heading (the drawer's, in the drawer's colours).
fn section_head(ui: &mut Ui, tokens: &Tokens, title: &str) {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), SECTION_HEAD_H), Sense::hover());
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Heading);
        info.label = Some(title.to_string());
        info
    });
    if ui.is_rect_visible(rect) {
        ui.painter().text(
            Pos2::new(rect.min.x + ROW_INSET, rect.center().y),
            Align2::LEFT_CENTER,
            title.to_uppercase(),
            egui::FontId::proportional(tokens.font_size - 1.0),
            tokens.text_muted,
        );
    }
}

/// The sidebar's "nothing here yet" line — muted and *italic*, the reference's empty-state style.
fn empty_note(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(ROW_INSET);
        ui.label(
            egui::RichText::new(text)
                .color(tokens.text_muted)
                .size(tokens.font_size - 1.0)
                .italics(),
        );
    });
}

/// One sidebar row: an icon box, a label, one click target (the drawer's `show_row` shape, without
/// the drawer's remove button — the star on the bar is the picker's way in and out).
///
/// A recents row passes its full path as `hover` (the reference's hover text) and whether the
/// folder is also bookmarked (`starred`) — the marker's width is reserved on **every** row
/// ([`STAR_MARK_W`]), starred or not, so the label never resizes (DECISION §5.7).
///
/// `a11y_suffix` qualifies the *accessible* name ("`<basename>` (recent folder)" and friends):
/// the painted text is the bare `label`, the node a screen reader reads is `label + suffix`, so a
/// sidebar row, a list row and a crumb chip that share a basename stay tellable apart — by an
/// assistive tech, and by a test's `get_by_label`.
fn place_row(
    ui: &mut Ui,
    tokens: &Tokens,
    label: &str,
    folder: bool,
    hover: Option<&str>,
    starred: bool,
    a11y_suffix: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), tokens.row_height),
        Sense::click(),
    );
    let hovered = response.hovered();
    if ui.is_rect_visible(rect) {
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, tokens.bg_hover);
        }
        let box_rect = Rect::from_center_size(
            Pos2::new(rect.min.x + ROW_INSET + PLACE_ICON / 2.0, rect.center().y),
            Vec2::splat(PLACE_ICON),
        );
        icons::paint(
            ui,
            box_rect,
            if folder { "folder" } else { "file" },
            PLACE_ICON,
            if folder {
                tokens.warning
            } else {
                tokens.text_muted
            },
        );
        let text_x = box_rect.max.x + PLACE_ICON_GAP;
        let width = (rect.max.x - text_x - ROW_INSET - STAR_MARK_W).max(0.0);
        ui.painter().text(
            Pos2::new(text_x, rect.center().y),
            Align2::LEFT_CENTER,
            fit_text(ui, label, width, tokens),
            tokens.font(),
            if hovered {
                tokens.text_main
            } else {
                tokens.text_muted
            },
        );
        if starred {
            // The reference's marker for "this recent folder is also a bookmark" — the bar's star,
            // small, at the row's right edge, in the star's own amber. Its box was reserved on
            // every row, so nothing shifts.
            let mark = Rect::from_center_size(
                Pos2::new(rect.max.x - ROW_INSET - STAR_MARK_W / 2.0, rect.center().y),
                Vec2::splat(STAR_MARK_W),
            );
            icons::paint(ui, mark, "star", tokens.row_icon_size, tokens.warning);
        }
    }
    let name = format!("{label}{a11y_suffix}");
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(name.clone());
        info
    });
    match hover {
        Some(path) => response.on_hover_text(path.to_string()),
        None => response,
    }
}

/// A recent-file row's armed promise: the file to pre-select, the **one** listing that may keep
/// it, and the ring entry a verdict marks as [`FileBrowser::gone`].
struct PendingSel {
    /// The basename to find in the listing.
    name: String,
    /// The file as the ring holds it — the string a missed adoption marks as gone (a refusal of
    /// the *folder* marks the folder's own entry, not this one).
    raw: String,
    /// The folder the promise was armed for: only this listing may judge it.
    folder: FsPath,
}

/// What one click in the sidebar asked for: walk to a folder, or walk to a file's parent and
/// pre-select the file. The body reports; the navigation runs through the frame's own
/// [`NavCommand`] sink so one frame's walks stay in one place.
enum SidebarClick {
    /// A bookmark or recent-folder row: list this path.
    Walk(String),
    /// A recent-file row: list `folder`, then put the cursor on `name`. `raw` is the entry as the
    /// ring holds it — the string a missed adoption marks as [`FileBrowser::gone`] (a refused
    /// `folder` marks the folder's entry instead).
    OpenFile {
        raw: String,
        folder: String,
        name: String,
    },
}

/// Which recents section is being painted — the same row shape, two icons. One type carries the
/// heading, the empty note and the icon's folder-ness so the section painter stays under the
/// crate's `too_many_arguments` ceiling (the `RowView` note: these *are* one thing).
#[derive(Clone, Copy)]
enum RecentsKind {
    Folder,
    File,
}

impl RecentsKind {
    /// The section's heading text, its empty note, and whether its rows are folders.
    const fn words(self) -> (&'static str, &'static str, bool) {
        match self {
            Self::Folder => (RECENT_FOLDERS_HEAD, NO_RECENT_FOLDERS, true),
            Self::File => (RECENT_FILES_HEAD, NO_RECENT_FILES, false),
        }
    }
}

/// One recents section: the heading, the capped scroll of rows, the italic empty note. Rows whose
/// paths are in [`FileBrowser::gone`] — a listing the engine refused, or a name no page of a
/// complete listing carried — are skipped: hidden, never deleted (the ring is the store's, and
/// only the cap evicts). Not virtualised; see the honest bound on [`RECENTS_MAX_H`].
fn recents_section(
    ui: &mut Ui,
    tokens: &Tokens,
    kind: RecentsKind,
    paths: &[String],
    places: &[Place],
    gone: &[String],
    clicked: &mut Option<SidebarClick>,
) {
    let (head, empty, folder) = kind.words();
    section_head(ui, tokens, head);
    let shown: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|raw| !gone.iter().any(|g| g == raw))
        .collect();
    if shown.is_empty() {
        empty_note(ui, tokens, empty);
        return;
    }
    ScrollArea::vertical()
        // A salted id: an id-less `ScrollArea` takes the persistent id `"scroll_area"` in its
        // parent ui, and the two sections share one parent — egui reports one id at two rects
        // as an a11y clash (the `action_editor::panel` note says how that ends).
        .id_salt(match kind {
            RecentsKind::Folder => "zenman-recents-folders",
            RecentsKind::File => "zenman-recents-files",
        })
        .auto_shrink([false, true])
        .max_height(RECENTS_MAX_H)
        .show(ui, |ui| {
            for raw in shown {
                let Some((name, parent)) = split_recent(raw) else {
                    continue;
                };
                let starred = folder && places.iter().any(|place| place.path == raw);
                let row = place_row(
                    ui,
                    tokens,
                    name,
                    folder,
                    Some(raw),
                    starred,
                    match kind {
                        RecentsKind::Folder => A11Y_RECENT_FOLDER,
                        RecentsKind::File => A11Y_RECENT_FILE,
                    },
                );
                if clicked.is_none() && row.clicked() {
                    *clicked = Some(match kind {
                        RecentsKind::Folder => SidebarClick::Walk(raw.to_string()),
                        RecentsKind::File => SidebarClick::OpenFile {
                            raw: raw.to_string(),
                            folder: parent.to_string(),
                            name: name.to_string(),
                        },
                    });
                }
            }
        });
}

/// Split a stored absolute path into its basename and its parent's display form — the row's label
/// and the folder a click walks to. A recents entry always comes from [`FsPath::to_string`], so
/// the last `/` is the seam; `/x` parents to `/`, and a path with no seam at all (not an
/// absolute path the body could resolve) paints nothing.
fn split_recent(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    if trimmed.is_empty() {
        // The volume root itself — label and walk target are both `/`.
        return Some(("/", "/"));
    }
    let (head, name) = trimmed.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    let parent = if head.is_empty() { "/" } else { head };
    Some((name, parent))
}

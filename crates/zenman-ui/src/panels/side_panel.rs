//! The side panels (plan §5.8 `panels/side_panel.rs`, §7 row 15; defects D8/D9 of §9.2 step-15a).
//!
//! **Left** — Go's `aside.sidebar` (`index.html:19-34`, `frontend/js/sidebar.js`): four sections —
//! *Places* (Home, Root, Downloads, Documents, Desktop), the port-only *Quick Launch*
//! (`docs/quick-launch-plan.md`), *Bookmarks* (this port's **favourites**, with the `+` of
//! `index.html:29` and the hover-revealed `×` of `sidebar.js:78-92`), and *Mounted Drives*, the first
//! three in Go's order. The rows come from `Session::places` (`services/places.rs`), so the list is
//! the platform's answer and the persisted config, never a UI-side guess.
//!
//! Every section header is also its own fold control (`state::SectionFold`): clicking the line folds
//! the section to its header alone, which is how the drawer survives a long bookmarks list on a short
//! screen without the panel itself growing a scrollbar nobody asked for.
//!
//! **Right** — Go's `aside.right-sidebar` (`index.html:425-487`): the **Custom Actions** manager.
//! That is what Go shows there, which is why the disks left this panel: they are Go's *left* drawer
//! content (`index.html:33`), and the header keeps the meter every reference screenshot shows.
//!
//! # Geometry (D9)
//!
//! Every row is one allocated rect (the only click target) with the icon, the label and the
//! right-hand column painted inside it, at Go's own columns (`sidebar.css:43-77`): nav padding,
//! the row's `10px 12px` padding, an 18 px icon box with a 10 px margin, then the text. The label is
//! **pixel-measured and ellipsised to the width that is left** after the right-hand column, and the
//! whole row lives inside its rect, so a long volume name can never reach the window edge. A mounted
//! drive's `X free of Y` is therefore painted as a bar with the numbers in the row's tooltip — the
//! 250 px panel has no single line that holds both. The `×` is a second, later interaction rect
//! overlapping the row's right end (last-allocated-wins, plan §9.2 step 8), so it answers instead of
//! navigating.
//!
//! A row the user can move (`RowSpec::drag`) gains one column at the **start**: the grip's glyph box
//! (`GRIP_SIZE`) and its gap, with the icon box and the label's `text_x` shifted right behind it, so
//! the handle is the first thing on the line and the fixed lists — Places, Mounted Drives — keep Go's
//! own 50 px text column untouched. The grip's hit rect is the glyph box widened to the row's full
//! height and given its gap, because a handle you have to aim at is a handle that starts a
//! navigation instead; it is allocated after the row like the other two, and it is the only rect in
//! the drawer with `Sense::click_and_drag()` (plan §12).
//!
//! # Navigation
//!
//! A row answers `PaneCommand::Navigate` for the **active** pane (the same seam the breadcrumb uses);
//! a place that is not reachable still renders, still navigates (the pane then shows core's own typed
//! directory error), and says why in its own line — a typed state, not a dead row.

use egui::{
    Align2, CornerRadius, FontId, Layout, Pos2, Rect, RichText, ScrollArea, Sense, Ui, Vec2, vec2,
};

use zenman_core::metrics::ByteSize;
use zenman_core::path::FsPath;
use zenman_core::services::actions::roles;
use zenman_core::services::places::{Disk, Place, PlaceKind, Places, bookmark_label};
use zenman_core::store::config::{CustomAction, PaneSlot, QuickLaunch};

use crate::app::{RowDrag, ZenApp};
use crate::dialogs::Dialog;
use crate::icons;
use crate::panels::file_pane::PaneCommand;
use crate::panels::nav_bar;
use crate::sidebars::Sidebar;
use crate::state::{DrawerSection, DropSlot, RowKey, SectionFold};
use crate::theme::Tokens;
use crate::widgets::{disk_meter, toast};

/// What a click in either drawer means. The shell answers it; the panel never touches the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum SidePanelCommand {
    /// List this place in the active pane.
    Navigate(FsPath),
    /// Right-click on a place / favourite / drive row: the folder menu for **that** row's path.
    ///
    /// Go attaches one handler to every `.sidebar-item` — places (`sidebar.js:32-37`), bookmarks
    /// (`:90-95`), mounts (`:129-134`) — and all three call the same `showFolderContextMenu(e, path,
    /// pane, 'sidebar')`, so the drawer's menu is the breadcrumb chip's menu and not the listing's.
    FolderContext {
        /// The row's path.
        path: FsPath,
        /// Where the pointer was.
        at: egui::Pos2,
    },
    /// Favourite the active pane's directory (Go's `addCurrentToBookmarks`, `sidebar.js:135-150`).
    AddCurrent,
    /// Drop one favourite (Go's `{"action":"remove"}`, `api/places.go:176-186`).
    RemoveFavourite(String),
    /// The `+` in the right drawer's header (Go's `#btn-add-action`).
    NewAction,
    /// Edit one custom action (Go's per-row edit).
    EditAction(CustomAction),
    /// Fold or unfold one section of the left drawer — the section header is the click target, and
    /// the fold is shell view state (`state::SectionFold`), so the drawer reports the intent and the
    /// shell owns the answer.
    ToggleSection(DrawerSection),
    /// The `+` in the Quick Launch section header: open the card on a **new** row
    /// (`docs/quick-launch-plan.md` §3).
    AddQuickLaunch,
    /// The hover-revealed `edit` glyph on a Quick Launch row: re-open the card seeded with the
    /// entry, which the row carries because the drawer drew it (`docs/quick-launch-plan.md` §3).
    EditQuickLaunch {
        /// The row's id — its address, which a reorder cannot invalidate (plan §9).
        id: String,
        /// The stored entry, handed over as the card's draft.
        entry: QuickLaunch,
    },
    /// The `×` on a Quick Launch row: drop the row with this id (`docs/quick-launch-plan.md` §3).
    RemoveQuickLaunch(String),
    /// Click on a Quick Launch row: run the program the entry names
    /// (`docs/quick-launch-plan.md` §4).
    RunQuickLaunch(String),
    /// The grip on a draggable row was pressed and moved: the shell carries the row from here on
    /// (`ZenApp::row_drag`, plan §12). The panel owns the grip's rect; the shell owns the drag,
    /// because both drawers can be on screen and only one of them holds the row.
    BeginRowDrag(RowKey),
    /// The row the grip is carrying was let go over a gap in **its own list**: put it there
    /// (plan §12). A release outside every row of that list emits nothing — the drag is cancelled
    /// and the order is untouched, because a guess at a position is worse than the drag not having
    /// happened (`ZenApp::ui`'s release pass clears the state).
    MoveRow {
        /// The row the grip carried.
        moved: RowKey,
        /// The gap the pointer was over when the button came up.
        target: DropSlot,
    },
    /// The row the grip carried was let go **inside the other user list's section**: move it out of
    /// the one and into the other (`docs/quick-launch-plan.md` §13). The bookmark ⇄ Quick Launch
    /// pair only — a custom action has no list to join (the right drawer draws no target, and the
    /// conversion would have to invent a `command` the user never wrote), and the two fixed lists
    /// are never named by the frame that produced this command.
    ConvertRow {
        /// The row the grip carried, and the list it is leaving.
        from: RowKey,
        /// The section the pointer came up inside, and the list the row is joining.
        into: DrawerSection,
    },
}

/// One drawer row's content: Go's `.sidebar-item` — an icon, a label, and a right-hand column.
///
/// The column is either short text (a custom action's role) or a capacity meter (a mounted drive).
/// The meter is what the 250 px panel can actually afford: Go's own row prints only the volume name
/// (`sidebar.js:114-117`), and the port's numbers — `397.1 GB free of 983.3 GB` — are twice the
/// width of the longest name, so they become a bar plus the row's tooltip instead of a second line.
struct RowSpec {
    /// The row's glyph: a built-in name, or — on a custom-action row — a stored user icon
    /// (`.scratch/PLAN_file-picker.md` step 2).
    icon: icons::Glyph,
    label: String,
    trailing: Option<String>,
    /// The used fraction of a volume, painted as a bar on the row's right.
    meter: Option<f32>,
    note: Option<String>,
    /// The tooltip: the numbers the meter stands for, or why a place is not there.
    hover: Option<String>,
    muted: bool,
    activate: Option<SidePanelCommand>,
    remove: Option<SidePanelCommand>,
    /// The hover-revealed `edit` glyph: a row the user can re-open (Quick Launch), `None` for a
    /// row that only ever navigates or launches.
    edit: Option<SidePanelCommand>,
    /// What the `×` says it removes. Bookmarks keep the panel's original `"Remove Bookmark"` by
    /// leaving this `None`; a Quick Launch row overrides it, because a launcher is not a bookmark
    /// and a `×` that claims otherwise teaches the user the wrong word for what they clicked.
    remove_hint: Option<&'static str>,
    /// The path a right-click on this row opens the folder menu for — `Some` for a row that **is** a
    /// folder (place, favourite, mount), `None` for the right drawer's custom-action rows.
    folder: Option<FsPath>,
    /// The row a grip can carry (plan §12): `Some` for the three lists the user owns — bookmarks,
    /// Quick Launch, custom actions — and `None` for the two the platform owns (places, mounted
    /// drives), which are fixed lists with nothing to reorder.
    drag: Option<RowKey>,
}

impl RowSpec {
    fn new(icon: impl Into<icons::Glyph>, label: impl Into<String>) -> Self {
        Self {
            icon: icon.into(),
            label: label.into(),
            trailing: None,
            meter: None,
            note: None,
            hover: None,
            muted: false,
            activate: None,
            remove: None,
            edit: None,
            remove_hint: None,
            folder: None,
            drag: None,
        }
    }

    /// Ask for the folder menu on right-click, on the same path the row navigates to. A path that will
    /// not parse gets no menu, which is also what `activate` means for the row (`navigate` refuses it).
    fn for_folder(mut self, path: &str) -> Self {
        self.folder = SidePanelCommand::folder(path);
        self
    }
}

/// Draw the left drawer: places, quick launch, favourites, mounted drives.
pub fn show_left(app: &mut ZenApp, ui: &mut Ui) {
    let tokens = app.tokens;
    let places = app.places_cached();
    // The fold is read once for the frame: a header click reports [`SidePanelCommand::ToggleSection`],
    // the shell flips it, and the *next* frame draws the folded section.
    let fold = app.model.left_sections;
    // The row the shell is carrying, read *before* the drawer borrows `app`: the rows need it to
    // mute the dragged one and to know which list a drop belongs to, and the clone is the price of
    // the panel keeping `app` behind a command list rather than a borrow (plan §12).
    let drag = app.row_drag.clone();
    let mut slots = RowSlots::default();
    let mut out: Vec<SidePanelCommand> = Vec::new();
    if let Some(command) = drawer(app, ui, &tokens, Sidebar::Places, "Zen-Man", None, |ui| {
        section(
            ui,
            &tokens,
            &fold,
            DrawerSection::Places,
            None,
            &mut out,
            |ui, out| {
                for place in &places.user {
                    show_row(
                        ui,
                        &tokens,
                        &place_spec(place),
                        drag.as_ref(),
                        &mut slots,
                        out,
                    );
                }
            },
        );
        // The header is drawn whether or not the section has rows: the fold and the `+` live in
        // it, so an empty Quick Launch is still a section the user can reach and fill.
        let quick_header = section(
            ui,
            &tokens,
            &fold,
            DrawerSection::QuickLaunch,
            Some((SidePanelCommand::AddQuickLaunch, "Add a Quick Launch app")),
            &mut out,
            |ui, out| {
                if places.quick.is_empty() {
                    empty_note(ui, &tokens, "No quick launch");
                }
                for entry in &places.quick {
                    show_row(
                        ui,
                        &tokens,
                        &quick_spec(entry),
                        drag.as_ref(),
                        &mut slots,
                        out,
                    );
                }
            },
        );
        // §13: the two user lists are each other's conversion target, so while a row is in the air
        // each records the band the other one would have been dropped into.
        if drag.is_some() {
            let band = section_band(quick_header, ui.cursor().min);
            slots.push_section(DrawerSection::QuickLaunch, band);
        }
        let bookmark_header = section(
            ui,
            &tokens,
            &fold,
            DrawerSection::Bookmarks,
            // Go's `#btn-add-bookmark` (`index.html:29`), whose `title` is this sentence.
            Some((SidePanelCommand::AddCurrent, "Add Current to Bookmarks")),
            &mut out,
            |ui, out| {
                if places.favourites.is_empty() {
                    empty_note(ui, &tokens, "No bookmarks");
                }
                for place in &places.favourites {
                    show_row(
                        ui,
                        &tokens,
                        &favourite_spec(place),
                        drag.as_ref(),
                        &mut slots,
                        out,
                    );
                }
            },
        );
        if drag.is_some() {
            let band = section_band(bookmark_header, ui.cursor().min);
            slots.push_section(DrawerSection::Bookmarks, band);
        }
        section(
            ui,
            &tokens,
            &fold,
            DrawerSection::Drives,
            None,
            &mut out,
            |ui, out| {
                if places.disks.is_empty() {
                    empty_note(ui, &tokens, "No mounted drives");
                }
                for disk in &places.disks {
                    show_row(
                        ui,
                        &tokens,
                        &disk_spec(disk),
                        drag.as_ref(),
                        &mut slots,
                        out,
                    );
                }
            },
        );
    }) {
        out.push(command);
    }
    // **After** the body: the bar that says where the dragged row will land, and the release that
    // decides (`show_drag`'s doc says why this cannot be part of the row's own draw).
    show_drag(ui, &tokens, &slots, drag.as_ref(), &mut out);
    run(app, out);
}

/// Draw the right drawer: Go's Custom Actions manager.
pub fn show_right(app: &mut ZenApp, ui: &mut Ui) {
    let tokens = app.tokens;
    let actions = app.session.config().custom_actions;
    // The same two pieces the left drawer keeps: the row in flight, and the rects of the rows this
    // frame drew. The right drawer has one list, so a drop can only ever mean "another action".
    let drag = app.row_drag.clone();
    let mut slots = RowSlots::default();
    let mut out: Vec<SidePanelCommand> = Vec::new();
    // Go's right drawer has no section title at all: its `.sidebar-header` *is* the title, with the
    // `+` (`#btn-add-action`) beside it (`index.html:426-429`).
    if let Some(command) = drawer(
        app,
        ui,
        &tokens,
        Sidebar::Actions,
        "Custom Actions",
        Some((SidePanelCommand::NewAction, "Add New Action")),
        |ui| {
            if actions.is_empty() {
                empty_note(ui, &tokens, "No custom actions");
                empty_note(
                    ui,
                    &tokens,
                    "add one to run a program on the selected files",
                );
            }
            for action in &actions {
                let mut spec = RowSpec::new(icons::glyph_for_action(action), &action.name);
                // Go printed the raw `role` string here (`custom-actions.js`'s sidebar row), which is
                // how `files|dirs` reached a user who never typed a pipe.
                spec.trailing = Some(zenman_core::services::actions::describe_roles(&roles(
                    action,
                )));
                spec.note = (!action.patterns.trim().is_empty()).then(|| action.patterns.clone());
                spec.hover = Some(format!(
                    "{}\n{}\nshown on: {}",
                    action.name,
                    action.command,
                    if action.patterns.trim().is_empty() {
                        "any name"
                    } else {
                        action.patterns.as_str()
                    }
                ));
                spec.activate = Some(SidePanelCommand::EditAction(action.clone()));
                // The action list reorders by grip like the two user lists of the left drawer
                // (plan §12); it converts into nothing, and nothing converts into it (§13).
                spec.drag = Some(RowKey::Action(action.id.clone()));
                show_row(ui, &tokens, &spec, drag.as_ref(), &mut slots, &mut out);
            }
        },
    ) {
        out.push(command);
    }
    // The same pass the left drawer runs, for the same reasons: the actions are one list, so the
    // only gap a drop can name is another action's.
    show_drag(ui, &tokens, &slots, drag.as_ref(), &mut out);
    run(app, out);
}

/// A drawer: Go's `.sidebar-header` (`sidebar.css:29-39` — 20 px padding, an 1.2rem title, a bottom
/// border, and on the right the section's own action button) above the scrolling body.
///
/// The header's right corner is the frame's, not the drawer's: [`crate::sidebars::header_buttons`]
/// draws the state lamp and the close button that every one of the three sidebars carries, and the
/// drawer's own action — Go's `.btn-sidebar-action` `+` — wears the same square beside them. Three
/// sidebars, one design of header, and the two verbs (auto-hide, gone) reachable from the bar itself
/// rather than only from the ribbon a floating bar is busy covering.
fn drawer(
    app: &mut ZenApp,
    ui: &mut Ui,
    tokens: &Tokens,
    side: Sidebar,
    title: &str,
    add: Option<(SidePanelCommand, &str)>,
    body: impl FnOnce(&mut Ui),
) -> Option<SidePanelCommand> {
    let mut clicked = None;
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let (rect, head_response) = ui.allocate_exact_size(
                vec2(ui.available_width(), tokens.drawer_header_height),
                Sense::hover(),
            );
            // The title is paint, but it is still the panel's name in the accessibility tree (Go's
            // `<h2>` is a heading, not a decoration).
            head_response.widget_info(|| {
                let mut info = egui::WidgetInfo::new(egui::Role::Heading);
                info.label = Some(title.to_owned());
                info
            });
            let head = Rect::from_min_max(
                Pos2::new(rect.min.x + tokens.drawer_head_pad_x, rect.min.y),
                Pos2::new(rect.max.x - tokens.drawer_head_pad_x, rect.max.y),
            );
            // The buttons own the corner; the two titles this drawer can be given ("Zen-Man", "Custom
            // Actions") stop well short of it at either drawer's width.
            let strip = header_strip(tokens, add.is_some());
            ui.painter().text(
                Pos2::new(head.min.x, rect.center().y),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(tokens.drawer_title_size),
                tokens.text_active,
            );
            let buttons = Rect::from_min_max(
                Pos2::new(head.max.x - strip, rect.min.y),
                Pos2::new(head.max.x, rect.max.y),
            );
            crate::widgets::in_rect(
                ui,
                buttons,
                Layout::right_to_left(egui::Align::Center),
                |ui| {
                    crate::sidebars::header_buttons(ui, app, side, tokens);
                    if let Some((command, hint)) = add {
                        let response = nav_bar::icon_button_state(
                            ui,
                            tokens,
                            "plus",
                            hint,
                            None,
                            None,
                            Some(hint),
                        );
                        if response.clicked() {
                            clicked = Some(command);
                        }
                    }
                },
            );
            ui.painter()
                .hline(rect.min.x..=rect.max.x, rect.max.y, tokens.hairline());
            ui.add_space(tokens.drawer_section_gap);
            // `.sidebar-nav { gap: 5px }` — the rows of a section sit 5 points apart.
            ui.spacing_mut().item_spacing.y = tokens.drawer_row_gap;
            body(ui);
        });
    clicked
}

/// The width the header's button row takes: the two buttons every sidebar has, plus the drawer's own
/// action when it has one, in the ribbon's own square and gap ([`crate::panels::nav_bar`]).
fn header_strip(tokens: &Tokens, has_add: bool) -> f32 {
    let count = usize::from(has_add) + SIDEBAR_BUTTONS_IN_HEADER;
    (tokens.nav_button + tokens.nav_gap) * count as f32 - tokens.nav_gap
}

/// The buttons [`crate::sidebars::header_buttons`] draws: the state lamp and the close button.
const SIDEBAR_BUTTONS_IN_HEADER: usize = 2;

fn run(app: &mut ZenApp, commands: Vec<SidePanelCommand>) {
    for command in commands {
        app.run_side_panel_command(command);
    }
}

/// A section — Go's `.sidebar-section-title` (uppercase, muted, `+` on the right) — and the drawer's
/// fold control in the same line.
///
/// The whole header rect is the toggle: the chevron alone is a 12 px target nobody aims at, and a
/// section title that only half of it answers a click is the mistake this file's rows already avoid
/// (see [`show_row`]'s one rect, everything painted inside it). `body` is the section's rows, and it
/// is *called* only while the section is unfolded — a folded section draws its header and nothing
/// else, which is the rule in one place rather than at every call site.
///
/// The header's accessibility node is a button named exactly `title().to_uppercase()`: that string is
/// how the tests (and a screen reader) address a section, so it survives the fold. The title itself is
/// *painted*, never `ui.label`ed — a label would put a second node of the same name in the tree, and
/// `Harness::get_by_label` refuses an ambiguous name.
///
/// Returns the header's own rect, which is the **top** of the band the section occupies: the caller
/// that records a conversion target needs it, and the bottom is wherever the cursor is once the body
/// has been drawn (see [`section_band`]).
fn section(
    ui: &mut Ui,
    tokens: &Tokens,
    fold: &SectionFold,
    at: DrawerSection,
    add: Option<(
        SidePanelCommand,
        &str, /*the hover text Go's `title` attribute carries*/
    )>,
    out: &mut Vec<SidePanelCommand>,
    body: impl FnOnce(&mut Ui, &mut Vec<SidePanelCommand>),
) -> Rect {
    let folded = fold.is_folded(at);
    ui.add_space(tokens.drawer_section_top);
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), section_height(tokens)),
        Sense::click(),
    );
    let hovered = response.hovered();
    // The highlight wears the section title's own CSS inset — `.sidebar-section-title { padding:
    // 15px 20px 5px 20px }` — 2 points wider than a row's band because Go styles the two elements
    // apart. The hit-area is wider than the band, because it is the whole line.
    let edge = tokens.drawer_section_pad_x;
    let band = Rect::from_min_max(
        egui::pos2(rect.min.x + edge, rect.min.y),
        egui::pos2(rect.max.x - edge, rect.max.y),
    );
    let title = at.title().to_uppercase();
    if ui.is_rect_visible(rect) {
        if hovered {
            ui.painter().rect_filled(
                band,
                CornerRadius::same(tokens.drawer_row_corner),
                tokens.bg_hover,
            );
        }
        // Go's section title had one colour; the fold gives it two states, and the row's own
        // muted → active swap on hover is the one the rows already teach.
        let ink = if hovered {
            tokens.text_active
        } else {
            tokens.text_muted
        };
        let chevron = Rect::from_min_size(
            egui::pos2(band.min.x, rect.center().y - CHEVRON_SIZE / 2.0),
            Vec2::splat(CHEVRON_SIZE),
        );
        icons::paint(
            ui,
            chevron,
            if folded {
                "chevron-right"
            } else {
                "chevron-down"
            },
            CHEVRON_SIZE,
            ink,
        );
        ui.painter().text(
            egui::pos2(chevron.max.x + CHEVRON_GAP, rect.center().y),
            Align2::LEFT_CENTER,
            &title,
            FontId::proportional(tokens.font_size - 1.0),
            ink,
        );
    }

    // The `+` is drawn *inside* the header, and allocated after it: the later rect is the one that
    // answers, so adding a bookmark never folds the section it lives in.
    if let Some((command, hint)) = add {
        crate::widgets::in_rect(ui, rect, Layout::right_to_left(egui::Align::Center), |ui| {
            let plus = ui
                .button(RichText::new("+").color(tokens.text_muted))
                .on_hover_text(hint);
            // The visible glyph stays a bare `+` and the hover behaviour stays `on_hover_text`;
            // what the button *adds* is an accessible name equal to the hover text, because the
            // drawer has two `+` buttons and `sidebars.rs`' rule is that a test or a screen
            // reader must be able to tell two controls apart — a tooltip only names one while
            // the pointer is on it, and the two suites that resolve these buttons had been
            // paying for the missing name with header-band geometry filters.
            plus.clone().widget_info(|| {
                let mut info = egui::WidgetInfo::new(egui::Role::Button);
                info.label = Some(hint.to_string());
                info
            });
            if plus.clicked() {
                out.push(command);
            }
        });
    }

    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(title.clone());
        info
    });
    if response.clicked() {
        out.push(SidePanelCommand::ToggleSection(at));
    }
    if !folded {
        body(ui, out);
    }
    rect
}

/// The band a section occupies, as a drop target, in the two shapes it is used in: [`paint`] is what
/// the standing hint outlines, [`hit`] is what a release is measured against.
///
/// [`paint`]: SectionBand::paint
/// [`hit`]: SectionBand::hit
#[derive(Clone, Copy, Debug)]
struct SectionBand {
    /// From the **top of the section's header** to the bottom of the last thing its body drew. This
    /// is the picture plan §13 chose: the outline says *this list would take your row*, and a box
    /// that stopped under the header would read as a line rather than as a list.
    paint: Rect,
    /// The same band with its header cut off the top: from the **bottom of the header** down. A
    /// header is the fold control of §2, and the strip between one and the list above it is the
    /// "drop at the end of my list" area — so the pixels a conversion may claim start where the
    /// other list's *rows* do, not where its title does.
    hit: Rect,
}

/// The band a section occupies, as a drop target: the last thing its body drew is `ui.cursor()`
/// where the drawer stands once [`section`] has returned, and the two tops are the header's own two
/// edges (see [`SectionBand`] for what each one is used for).
///
/// The 15 px of section spacing *above* the header is in neither rect — that gap belongs to the
/// space between two sections, and it is where the [`DropSlot::End`] rule for the list above still
/// answers. What is included is the header, every row, and the empty-note line of a list with none,
/// so a list the user has just emptied stays as droppable as a full one, and §13 unfolds a folded
/// destination after it lands there. A *folded* section, though, has no rows: its `hit` is the
/// [`Tokens::drawer_row_gap`] of 5 px between its header and the next thing in the drawer. Thin, and
/// thin on purpose — the 23 px above it answer a fold, and the strip above those belongs to the list
/// the user is actually holding a row of.
///
/// The arithmetic, in the drawer's own tokens (`row_height` 40, `drawer_row_gap` 5,
/// `drawer_section_top` 15, `font_size` 13 → [`section_height`] 23): a Quick Launch list whose last
/// row ends at **y = 429** is followed by BOOKMARKS at 429 + 5 + 15 = **449**, whose header runs to
/// 449 + 23 = **472**. So `paint` is 449 … , `hit` is **472** …, and the list above gets 429-472 —
/// **43 px** of clear space under its own tail, which is what [`RowSlots::end_reach`] cuts its 60 px
/// ceiling to. The pixel at 472 belongs to the band, both because [`RowSlots::target`] tries that
/// answer first and because `Rect::contains` is inclusive on both sides.
fn section_band(header: Rect, cursor_min: Pos2) -> SectionBand {
    let bottom = cursor_min.y.max(header.min.y);
    SectionBand {
        paint: Rect::from_min_max(header.min, egui::pos2(header.max.x, bottom)),
        hit: Rect::from_min_max(
            egui::pos2(header.min.x, header.max.y.min(bottom)),
            egui::pos2(header.max.x, bottom),
        ),
    }
}

/// A section header's line: the title's own height plus the row gap above and below it, which is what
/// the label sat in while the header was a plain `ui.horizontal`.
fn section_height(tokens: &Tokens) -> f32 {
    tokens.font_size + tokens.drawer_row_gap * 2.0
}

/// The fold chevron's side. Smaller than a row's [`Tokens::drawer_icon_size`] glyph on purpose: it
/// labels a group of rows, it does not compete with them.
const CHEVRON_SIZE: f32 = 12.0;

/// The gap between the chevron and the section title it belongs to.
const CHEVRON_GAP: f32 = 6.0;

/// The grip's own box. Smaller than a row's [`Tokens::drawer_icon_box`] on purpose, like the
/// chevron above it: it labels a gesture on the row, it does not compete with the glyph that says
/// what the row runs or navigates to.
const GRIP_SIZE: f32 = 12.0;

/// The gap between the grip and the icon box that follows it. [`Tokens::row_icon_gap`] is the
/// icon's margin from its label; this one belongs to the handle, which Go never had.
const GRIP_GAP: f32 = 6.0;

/// How far past the last row of its list a pointer still means "the end of it", in row heights.
///
/// A *multiple* of the row's own height, so the rule survives a zoom or a theme that does not draw
/// 40 px rows: one row of empty drawer under the list is the gap the user is aiming at, and past
/// that the pointer has left the list — a cancelled drag, not a guess.
///
/// This is the **ceiling**, not the answer: [`RowSlots::end_reach`] cuts it at the line where the
/// other list's rows begin, which is what makes the two areas disjoint.
const DROP_END_REACH: f32 = 1.5;

fn empty_note(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(tokens.drawer_pad_x + tokens.drawer_row_pad_x - tokens.row_icon_gap);
        ui.label(
            RichText::new(text)
                .color(tokens.text_muted)
                .size(tokens.font_size - 1.0),
        );
    });
}

/// The draggable rows one drawer laid out this frame, with the rect each one took.
///
/// The missing half of plan §12. The rects already existed — [`RowColumns`] is planned per row, and
/// thrown away with it — which is why a drop had nothing to be hit-tested against: the pointer knows
/// where it is, and only the frame's own layout knows where the rows *are*. So the rows report in
/// while they are drawn, and [`show_drag`] reads the same list the pixels came from — the tab
/// strip's [`StripLayout`](super::tab_bar::StripLayout) idea, one field smaller.
///
/// A second vector rides along: the two convertible **sections** of the left drawer (plan §13) —
/// the band each user list occupies, header to last drawn row, which is what a drop that means
/// "put this row in the other list" is hit-tested against (in the shape of [`SectionBand`]: the
/// band that is *outlined* is one header taller than the band that *answers*). The right drawer
/// records none, and the two fixed left sections (Places, Mounted Drives) are never recorded, so a
/// section that cannot answer a conversion has no rect to answer from.
///
/// Built **in-frame** (one `Vec` per drawer per dragging frame, filled by [`show_row`]) rather than
/// kept on the app model: the layout is only true for the frame that drew it, and a stale rect is
/// precisely the bug this whole file is written against.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowSlots {
    entries: Vec<(RowKey, Rect)>,
    sections: Vec<(DrawerSection, SectionBand)>,
}

impl RowSlots {
    /// Record one draggable row's rect. The rows come in draw order, which is the list's order —
    /// the [`DropSlot::End`] rule depends on that.
    fn push(&mut self, key: RowKey, rect: Rect) {
        self.entries.push((key, rect));
    }

    /// Record the band one convertible section took this frame — header, rows and the empty-note
    /// line of a list with none, so a section the user has just emptied stays exactly as droppable as
    /// a full one (§13 unfolds the destination afterwards; for a *folded* section, see
    /// [`section_band`]).
    fn push_section(&mut self, section: DrawerSection, band: SectionBand) {
        self.sections.push((section, band));
    }

    /// The section a row of `dragged`'s kind would be **converted into** by a pointer at `at`,
    /// `None` when the pointer is not inside a section that could take it.
    ///
    /// Measured against [`SectionBand::hit`] — the band without its header — while the hint is drawn
    /// on [`SectionBand::paint`], the band with it. Which pixels the difference costs is the subject
    /// of [`RowSlots::end_reach`].
    ///
    /// Three refusals, all of them plan §13's, and all decided by which rects exist rather than by
    /// a check bolted onto the answer: an action row has no section to leave (the right drawer
    /// records none, and its rows record no key this drawer could pair with a section); the section
    /// the row already sits in is a reorder, not a move; and PLACES and MOUNTED DRIVES were never
    /// recorded, because a fixed list accepts nothing.
    fn conversion_target(&self, dragged: &RowKey, at: Pos2) -> Option<DrawerSection> {
        let from = dragged.section()?;
        self.sections
            .iter()
            .find(|(_, band)| band.hit.contains(at))
            .map(|(section, _)| *section)
            .filter(|section| *section != from)
    }

    /// The rect one row took, when this frame drew it.
    fn rect_of(&self, want: &RowKey) -> Option<Rect> {
        self.entries
            .iter()
            .find(|(key, _)| key == want)
            .map(|(_, rect)| *rect)
    }

    /// The section a row of `dragged`'s kind could move **into**, and the band it takes: the one
    /// candidate the running drag outlines, wherever the pointer happens to be. `None` for a row
    /// that cannot convert at all (a custom action, plan §13) and for a drawer that recorded no
    /// sections this frame (the right one, which has nothing to be dropped into).
    ///
    /// The answer is [`SectionBand::paint`] — the outline is drawn round the whole section, header
    /// included, while the hit-test that decides the drop uses the band without it. That is the one
    /// place the two rects are allowed to disagree, and it is deliberate: the *picture* a user aims
    /// at is the list they can see, title and all, and the *pixels a destructive answer may claim*
    /// are its rows.
    fn candidate(&self, dragged: &RowKey) -> Option<(DrawerSection, Rect)> {
        let from = dragged.section()?;
        self.sections
            .iter()
            .find(|(section, _)| *section != from)
            .map(|(section, band)| (*section, band.paint))
    }

    /// The rect of the **last** row of `dragged`'s list — the tail the [`DropSlot::End`] bar is
    /// drawn against. The rows are pushed in draw order, so the last of the list is its last.
    fn tail(&self, dragged: &RowKey) -> Option<Rect> {
        self.entries
            .iter()
            .rev()
            .find(|(key, _)| key.same_list(dragged))
            .map(|(_, rect)| *rect)
    }

    /// How far below `last` (the tail of the dragged row's own list) a pointer still means
    /// [`DropSlot::End`], in points: [`DROP_END_REACH`] row-heights, cut short by the first
    /// conversion band that starts below the tail.
    ///
    /// The cut is the whole point of the function. A "drag to the end" and a "drop it in the other
    /// list" both aim at the empty drawer under the row, and the destructive answer must not be the
    /// one that wins the pixels the user was still pointing at their own list with. With the
    /// drawer's tokens (`row_height` 40 → a reach of 60 px) and a Quick Launch list that ends at
    /// y = 429 over an open BOOKMARKS section (header 449-472, per [`section_band`]'s arithmetic):
    ///
    /// ```text
    ///   429  ───────────────  the tail of the dragged row's list
    ///   429 … 472   End        43 px = min(60, 472 − 429)
    ///   472 …         Into     the other list's rows start here
    /// ```
    ///
    /// — so the boundary the user can re-derive is `tail.max.y + min(60, band hit top − tail.max.y)`
    /// = **472**, and the pixel it lands on belongs to the band ([`Self::target`] tries that answer
    /// first, and `Rect::contains` is inclusive on both sides). Before the cut, the band began at the
    /// header's top (449) and `End` was left with 20 px, which is what made a release 21 px past the
    /// tail quietly rebuild the row as a bookmark.
    ///
    /// A band that starts *above* the tail — the other section, when the dragged list is the lower
    /// one — is no contest at all: `End` only answers below the tail, so it cannot reach upward and
    /// the rule keeps the full 60 px.
    fn end_reach(&self, last: &Rect) -> f32 {
        self.sections
            .iter()
            .map(|(_, band)| band.hit.min.y)
            .filter(|top| *top > last.max.y)
            .fold(last.height() * DROP_END_REACH, |reach, top| {
                reach.min(top - last.max.y)
            })
    }

    /// Where a row of `dragged`'s own list, released at `at`, would land — `None` when nothing
    /// about the pointer says "a gap in that list", or "the other list".
    ///
    /// Three answers, in this order, and the order is the whole design:
    ///
    /// 1. **A gap in the dragged row's own list** — the tab strip's rule (`panels/tab_bar.rs`'s
    ///    `drop_target`): the pointer in the **upper half** of a row means *before it*, in the lower
    ///    half *after it*. It is tried first because it is what the grip was built for, and because
    ///    a row of one list always sits inside the band of its own section: a pointer over the row
    ///    the user is pointing at must never be read as "move it into the other list".
    /// 2. **The other user list's section** — plan §13's conversion, [`Self::conversion_target`].
    /// 3. **The end of the dragged row's own list**, below its tail.
    ///
    /// Nothing else is a target:
    ///
    /// * the dragged row itself is not — dropping a row beside itself is "put it back", which is a
    ///   cancel, and writing the config to change nothing is not a reorder. It cancels rather than
    ///   falling through to the section under it, because the row's own slot is the one place a
    ///   pointer is *definitely* not aiming at the other list;
    /// * a pointer below the tail is [`DropSlot::End`] only within [`Self::end_reach`] of it —
    ///   further than that the pointer has left the list, and a cancelled drag is an honest answer
    ///   where a guessed position is not;
    /// * a pointer in a fixed list (Places, Mounted Drives) or outside the drawer is nothing at all.
    ///
    /// Why the section is tried *before* the `End` rule, and why that costs nothing now: the two
    /// areas are **disjoint by construction**. The band's hit rect starts under the other section's
    /// header ([`section_band`]) and `End`'s reach is cut at exactly that line
    /// ([`Self::end_reach`]), so no pixel is ever claimed twice and the order only decides the one
    /// boundary row of pixels — which belongs to the list the pointer is inside.
    fn target(&self, dragged: &RowKey, at: Pos2) -> Option<DropSlot> {
        if let Some((key, rect)) = self
            .entries
            .iter()
            .find(|(key, rect)| key.same_list(dragged) && rect.contains(at))
        {
            if key == dragged {
                return None;
            }
            return Some(if at.y < rect.center().y {
                DropSlot::Before(key.clone())
            } else {
                DropSlot::After(key.clone())
            });
        }
        if let Some(section) = self.conversion_target(dragged, at) {
            return Some(DropSlot::Into(section));
        }
        // The rows are pushed in draw order, so the last entry of the list *is* its tail.
        let (_, last) = self
            .entries
            .iter()
            .rfind(|(key, _)| key.same_list(dragged))?;
        let in_the_column = at.x >= last.min.x && at.x <= last.max.x;
        let past_the_tail = at.y > last.max.y;
        let within_reach = at.y - last.max.y <= self.end_reach(last);
        (in_the_column && past_the_tail && within_reach).then_some(DropSlot::End)
    }
}

/// The row itself: one rect, one click target, and everything else painted inside it.
///
/// Go's `.sidebar-item` is a single flex line — 10/12 px padding, an 18 px icon box with a 10 px
/// margin, the label, then the right-hand column (`sidebar.css:55-77`). That is why this is one
/// allocation plus paint rather than an `egui::Button`: a button *centres* what it is given, and a
/// centred label beside a left-aligned icon is exactly the dead space this row must not have.
///
/// Up to three further rects are allocated *after* the row, each with its own id and its own
/// accessibility name — the `×`, the `edit` glyph, and the grip — because in this fork the
/// last-allocated overlapping rect is the one that answers, which is the only way a glyph drawn on
/// top of a row can be clicked instead of the row. Only the grip drags (`Sense::click_and_drag()`);
/// the row body keeps plain `Sense::click()`, so a row that launches a program never starts a drag
/// from the place the user aims at to launch it.
fn show_row(
    ui: &mut Ui,
    tokens: &Tokens,
    spec: &RowSpec,
    drag: Option<&RowDrag>,
    slots: &mut RowSlots,
    out: &mut Vec<SidePanelCommand>,
) {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), tokens.row_height),
        Sense::click(),
    );
    let hovered = response.hovered();
    // The row the shell is carrying draws muted — the same word an unreachable place uses, for the
    // same reason: this row is *not the thing to click right now*. Its slot stays where it is: the
    // list is not reordered while the pointer is down (plan §12, and the tab strip's rule).
    let carried = drag.is_some_and(|drag| spec.drag.as_ref() == Some(&drag.key));
    // A draggable row reports its rect to the frame, but only while a drag is in flight: nothing
    // else asks for the rects, so collecting them costs a `Vec` push and a key clone per draggable
    // row per *dragging* frame — and nothing at all on an ordinary frame.
    if drag.is_some()
        && let Some(key) = &spec.drag
    {
        slots.push(key.clone(), rect);
    }
    let columns = RowColumns::plan(ui, rect, spec, tokens);
    if ui.is_rect_visible(rect) {
        paint_row(ui, &columns, spec, hovered, carried, tokens);
    }

    // The `×`, allocated *after* the row: in this egui fork the last-allocated overlapping rect is
    // the one that answers (`remove` therefore steals the click from `activate`, which is the only
    // order that can work — plan §9.2 step 8).
    let mut remove_hovered = false;
    if let Some(command) = &spec.remove {
        let hit = columns.remove;
        let remove = ui
            .interact(hit, response.id.with("zenman-row-remove"), Sense::click())
            .on_hover_text(spec.remove_hint.unwrap_or("Remove Bookmark"));
        remove_hovered = remove.hovered();
        remove.widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::Role::Button);
            info.label = Some(format!("remove {}", spec.label));
            info
        });
        if remove.clicked() {
            out.push(command.clone());
        }
        // Go's delete button has no `contextmenu` handler of its own, so the event bubbles to the row
        // and the folder menu opens from over the `×` too.
        if remove.secondary_clicked()
            && let Some(command) =
                folder_menu(spec, remove.interact_pointer_pos().unwrap_or(hit.min))
        {
            out.push(command);
        }
    }

    // The `edit` glyph, a sibling of the `×` in every respect: allocated after the row so it
    // answers for itself, hover-revealed while its slot is always reserved (`RowColumns::plan`
    // walks right-to-left, parks `remove` at the content edge and `edit` one gap inside it), and
    // is given its own id and a11y name so the two affordances never shadow each other.
    let mut edit_hovered = false;
    if let Some(command) = &spec.edit {
        let hit = columns.edit;
        let edit = ui
            .interact(hit, response.id.with("zenman-row-edit"), Sense::click())
            .on_hover_text("Edit quick launch");
        edit_hovered = edit.hovered();
        edit.widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::Role::Button);
            info.label = Some(format!("edit {}", spec.label));
            info
        });
        if edit.clicked() {
            out.push(command.clone());
        }
        // The `edit` slot deliberately does *not* bubble a right-click to the folder menu the way
        // the `×` above does: a Quick Launch row's path is a program, not a directory (`quick_spec`
        // leaves `folder` `None` for exactly that reason), so there is no folder menu to open.
    }

    // The grip, the row's *third* interaction rect and the only one that drags: allocated after the
    // row (last-allocated-wins, so it owns its own corner of the line), on `Sense::click_and_drag()`
    // so a press that moves starts a drag and a press that does not simply costs the row its click.
    // The row body itself keeps plain `Sense::click()`: a row that launches a program must never
    // start a drag from the place you aim at to launch it (plan §12).
    let mut grip_hovered = false;
    if let Some(key) = &spec.drag {
        let hit = columns.grip_hit;
        let grip = ui
            .interact(
                hit,
                response.id.with("zenman-row-drag"),
                Sense::click_and_drag(),
            )
            .on_hover_text("Drag to reorder · drop on the other list to move it there");
        grip_hovered = grip.hovered();
        grip.widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::Role::Button);
            info.label = Some(format!("move {}", spec.label));
            info
        });
        // The panel starts the drag and the shell carries it: the target is recomputed from the
        // rects every following frame, and the release is answered by [`show_drag`].
        if grip.drag_started() {
            out.push(SidePanelCommand::BeginRowDrag(key.clone()));
        }
    }

    let label = spec.label.clone();
    let response = match &spec.hover {
        Some(hint) => response.on_hover_text(hint.clone()),
        None => response,
    };
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::Button);
        info.label = Some(label.clone());
        info
    });
    if response.clicked()
        && let Some(command) = &spec.activate
    {
        out.push(command.clone());
    }
    // Right-click is the folder menu (`sidebar.js:32-37`). It is the row's own gesture, not a variant of
    // `activate`: the selection and the listing are left exactly as they were, and the menu is about the
    // row's path — which is not necessarily the pane's directory.
    if response.secondary_clicked()
        && let Some(command) =
            folder_menu(spec, response.interact_pointer_pos().unwrap_or(rect.min))
    {
        out.push(command);
    }

    // Go reveals the `×` on hover with `opacity: 0 → 1` (`sidebar.js:93-100`); the slot is always
    // there, so the row never changes width between frames. The `edit` glyph and the grip follow the
    // same rule — and the grip is revealed by the drag too, because egui suppresses hover on every
    // widget while one is being dragged, and a row being moved whose handle has vanished looks like a
    // row that has stopped being moved.
    let revealed = hovered || remove_hovered || edit_hovered || grip_hovered || carried;
    // The ink the hover-revealed glyphs wear: the row's own "not clickable right now" colour when
    // the row is unreachable or is the one under the pointer.
    let glyph_ink = if spec.muted || carried {
        tokens.disabled_text
    } else {
        tokens.text_main
    };
    if spec.remove.is_some() && revealed && ui.is_rect_visible(columns.remove) {
        ui.painter().text(
            columns.remove.center(),
            Align2::CENTER_CENTER,
            "×",
            FontId::proportional(tokens.font_size),
            glyph_ink,
        );
    }
    if spec.edit.is_some() && revealed && ui.is_rect_visible(columns.edit) {
        icons::paint(ui, columns.edit, "edit", tokens.drawer_icon_size, glyph_ink);
    }
    if spec.drag.is_some() && revealed && ui.is_rect_visible(columns.grip) {
        icons::paint(ui, columns.grip, "grip", GRIP_SIZE, glyph_ink);
    }

    if let Some(note) = &spec.note {
        // D8's one-line "why" — under the row, at its text column, in the muted size.
        let (note_rect, _) = ui.allocate_exact_size(
            vec2(rect.width(), tokens.font_size + tokens.drawer_row_pad_x),
            Sense::hover(),
        );
        if ui.is_rect_visible(note_rect) {
            ui.painter().text(
                egui::pos2(columns.text_x, note_rect.center().y),
                Align2::LEFT_CENTER,
                note.clone(),
                FontId::proportional(tokens.font_size - 1.0),
                tokens.text_muted,
            );
        }
    }
}

/// The row drag's own pass: the bar that says where the row will land, and the release that
/// decides.
///
/// Drawn **after** the body, for the tab strip's two reasons (`panels::tab_bar.rs`'s `show_drag`):
/// the bar has to read over the rows' edges instead of under their hover fill, and egui suppresses
/// hover on every other widget while one is being dragged — which is exactly when the target is
/// needed. So this reads the raw pointer against the frame's [`RowSlots`], never a `hovered()`
/// response, and the list is not reordered while the pointer is down: one [`SidePanelCommand::MoveRow`]
/// on release over a gap, one [`SidePanelCommand::ConvertRow`] on release inside the other user
/// list's band (plan §13), or none at all.
///
/// A release with no target emits no command, which is the cancel; the shell lets go of the row at
/// the end of the frame that could not answer it (`ZenApp::ui`'s release pass, next to the file
/// drag's), so a pointer that came up over the pane, over a section folded mid-drag, or in a drawer
/// that auto-hid itself does not leave a muted row and a drop bar stranded on screen.
fn show_drag(
    ui: &Ui,
    tokens: &Tokens,
    slots: &RowSlots,
    drag: Option<&RowDrag>,
    out: &mut Vec<SidePanelCommand>,
) {
    let Some(drag) = drag else {
        return;
    };
    let pointer = ui.input(|i| i.pointer.interact_pos());
    let target = pointer.and_then(|at| slots.target(&drag.key, at));
    // §13's standing hint, drawn before the bar so a gap that wins the pointer paints over it: the
    // band that would *take* this row says so for the whole drag, and gets the accent outline the
    // moment the pointer is actually on it. Nothing to say for a custom action (it has no section to
    // leave) or for the right drawer (it records no sections at all).
    if let Some((section, band)) = slots.candidate(&drag.key)
        && ui.is_rect_visible(band)
    {
        let aimed = matches!(&target, Some(DropSlot::Into(aimed)) if *aimed == section);
        paint_candidate(ui, tokens, band, aimed);
    }
    if let Some(target) = &target {
        if let Some(rect) = gap_bar(slots, &drag.key, target, tokens)
            // A list scrolled so that its tail is off-screen has no visible gap to mark: painting
            // outside the drawer's viewport would be a line drawn over someone else's panel.
            && ui.is_rect_visible(rect)
        {
            crate::drag_drop::paint_drop_bar(ui, tokens, rect);
        }
        if ui.input(|i| i.pointer.any_released()) {
            // A gap is a reorder; a section is plan §13's move from one list to the other.
            out.push(match target {
                DropSlot::Into(into) => SidePanelCommand::ConvertRow {
                    from: drag.key.clone(),
                    into: *into,
                },
                slot => SidePanelCommand::MoveRow {
                    moved: drag.key.clone(),
                    target: slot.clone(),
                },
            });
        }
    }
}

/// The band a conversion candidate wears: [`drag_drop::paint_drop_target`]'s accent outline when the
/// pointer is over it — the same decoration a file drop puts on the row or pane that would take it,
/// for the same sentence: *this is what your drop will land in* — and a whisper of the same accent
/// while the band is merely available, so the user can see where the row may go before aiming.
///
/// Painted, never allocated: the section's header already owns the click, and a target that ate one
/// would take the fold away from the user mid-gesture.
fn paint_candidate(ui: &Ui, tokens: &Tokens, rect: Rect, aimed: bool) {
    if aimed {
        crate::drag_drop::paint_drop_target(ui, tokens, rect);
        return;
    }
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(tokens.corner_radius),
        egui::Stroke::new(1.0, tokens.selected_row_border),
        egui::StrokeKind::Inside,
    );
}

/// The gap the drop bar points at, as the rect to paint: [`Tokens::group_drop_bar`] thick, across
/// the width of the row the target names.
///
/// The gap *straddles* the edge of that row — half over the row, half in the 5 px between it and its
/// neighbour (`drawer_row_gap`) — which is why 3 px reads as a line **between** two rows rather than
/// as a stripe painted on one of them. Painting itself is [`drag_drop::paint_drop_bar`]'s: the strip
/// and the drawer work out their own geometry and share the one decision about what the accent at a
/// drop site looks like.
///
/// [`drag_drop::paint_drop_bar`]: crate::drag_drop::paint_drop_bar
fn gap_bar(slots: &RowSlots, dragged: &RowKey, target: &DropSlot, tokens: &Tokens) -> Option<Rect> {
    let gap = |rect: Rect, above: bool| {
        let edge = if above { rect.min.y } else { rect.max.y };
        Rect::from_min_size(
            egui::pos2(rect.min.x, edge - tokens.group_drop_bar / 2.0),
            vec2(rect.width(), tokens.group_drop_bar),
        )
    };
    match target {
        DropSlot::Before(row) => slots.rect_of(row).map(|rect| gap(rect, true)),
        DropSlot::After(row) => slots.rect_of(row).map(|rect| gap(rect, false)),
        // Past the tail: under the last row of the dragged row's list. The fallback to the dragged
        // row's own rect is the one-row case — a list of one has its tail and its head in the same
        // line, and a `tail()` that found the dragged row would already have answered.
        DropSlot::End => slots
            .tail(dragged)
            .map(|rect| gap(rect, false))
            .or_else(|| slots.rect_of(dragged).map(|rect| gap(rect, false))),
        // A drop inside the other list's band is not a gap in *this* one, and the band is what gets
        // the decoration ([`paint_candidate`]) — a bar drawn under a section header would promise a
        // reorder the shell has no intention of performing.
        DropSlot::Into(_) => None,
    }
}

/// Where a row's pieces go. Planned before anything is painted so the label is ellipsised to the
/// width that is genuinely left, and nothing can reach the panel's edge (defect D9).
struct RowColumns {
    /// The row's rect, shrunk by Go's `padding: 10px 12px` (and by the nav's own 10 px inset).
    content: Rect,
    /// The 18 px icon box, centred on the row's line like Go's `text-align: center`.
    icon: Rect,
    /// The label's left edge.
    text_x: f32,
    /// The right-hand column's right edge — the label may not pass it.
    trailing_right: f32,
    /// The `×` slot, `Some` only for a removable row.
    remove: Rect,
    /// The `edit` slot, drawn only for a row that has the affordance (Quick Launch).
    edit: Rect,
    /// The meter slot, `Some` only for a volume with a capacity.
    meter: Option<Rect>,
    /// The grip's glyph box, on the row's left, `Some` only for a row that can move. Like `remove`
    /// and `edit`, a row without the affordance still gets a rect parked where it would sit.
    grip: Rect,
    /// The grip's *hit* rect: the glyph box, widened to the full height of the row and given the
    /// gap that separates it from the icon box, because a handle you have to aim at is a handle
    /// that starts a navigation instead.
    grip_hit: Rect,
}

impl RowColumns {
    fn plan(ui: &Ui, rect: Rect, spec: &RowSpec, tokens: &Tokens) -> Self {
        let edge = tokens.drawer_pad_x + tokens.drawer_row_pad_x;
        let content = Rect::from_min_max(
            egui::pos2(rect.min.x + edge, rect.min.y),
            egui::pos2(rect.max.x - edge, rect.max.y),
        );
        // The grip is the *first* column, not a slot on the right: it is the one affordance the row
        // needs a place of its own for (the plan's words, §12), and the left is where a handle
        // belongs — the icon and the label both shift right by its width, and the row stays readable
        // top to bottom. Only a row that can move pays for it, so Places and Mounted Drives keep
        // Go's own 50 px text column.
        let grip_w = if spec.drag.is_some() {
            GRIP_SIZE + GRIP_GAP
        } else {
            0.0
        };
        let grip = Rect::from_min_size(
            egui::pos2(content.min.x, rect.center().y - GRIP_SIZE / 2.0),
            vec2(GRIP_SIZE, GRIP_SIZE),
        );
        let grip_hit = Rect::from_min_max(
            egui::pos2(grip.min.x, rect.min.y),
            egui::pos2(grip.max.x + GRIP_GAP, rect.max.y),
        );
        let icon = Rect::from_min_size(
            egui::pos2(
                content.min.x + grip_w,
                rect.center().y - tokens.drawer_icon_box / 2.0,
            ),
            Vec2::splat(tokens.drawer_icon_box),
        );
        let text_x = icon.min.x + tokens.drawer_icon_box + tokens.row_icon_gap;
        let side = (tokens.row_height - tokens.drawer_row_pad_x).max(tokens.drawer_icon_box);
        // The right-to-left walk: the two hover-revealed glyph slots first — `remove` outermost,
        // at the row's content right edge (the *same* rect a bookmark's `×` gets, so the delete
        // glyphs line up across sections), then `edit` one `side + drawer_trailing_gap` inside
        // it — then the trailing text, then the meter. The row therefore reads `name ✎ ×`, the
        // edit button *before* the x button. A slot is only *reserved* (only paid for out of the
        // label's ellipsis budget) when the row has that affordance; a row without one still gets
        // a rect here, parked where the slot would sit, because nothing paints or interacts with
        // it (`show_row` guards on the `Option`, not the `Rect`).
        let mut right = content.max.x;
        let reserve = |right: &mut f32| -> Rect {
            let slot = Rect::from_min_max(
                egui::pos2(*right - side, rect.min.y),
                egui::pos2(*right, rect.max.y),
            );
            *right -= side + tokens.drawer_trailing_gap;
            slot
        };
        let remove = if spec.remove.is_some() {
            reserve(&mut right)
        } else {
            Rect::from_min_max(
                egui::pos2(right - side, rect.min.y),
                egui::pos2(right, rect.max.y),
            )
        };
        let edit = if spec.edit.is_some() {
            reserve(&mut right)
        } else {
            Rect::from_min_max(
                egui::pos2(right - side, rect.min.y),
                egui::pos2(right, rect.max.y),
            )
        };
        let trailing_width = spec.trailing.as_deref().map_or(0.0, |text| {
            measure_text(ui, text, tokens.font_size - 1.0, tokens)
        });
        if trailing_width > 0.0 {
            right -= trailing_width + tokens.drawer_trailing_gap;
        }
        let meter = spec.meter.map(|_| {
            let bar = Rect::from_min_size(
                egui::pos2(
                    right - tokens.drawer_meter_width,
                    rect.center().y - tokens.drawer_meter_height / 2.0,
                ),
                vec2(tokens.drawer_meter_width, tokens.drawer_meter_height),
            );
            right -= tokens.drawer_meter_width + tokens.drawer_trailing_gap;
            bar
        });
        Self {
            content,
            icon,
            text_x,
            trailing_right: right,
            remove,
            edit,
            meter,
            grip,
            grip_hit,
        }
    }

    /// How much room the label has, never less than one glyph's worth.
    fn label_width(&self, tokens: &Tokens) -> f32 {
        (self.trailing_right - self.text_x - tokens.drawer_trailing_gap).max(1.0)
    }
}

/// The unbounded width of a string in this theme's font — measured as a galley, never estimated.
/// The colour is a token's because the measure does not depend on it and the colour guard does.
fn measure_text(ui: &Ui, text: &str, size: f32, tokens: &Tokens) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            FontId::proportional(size),
            tokens.text_muted,
        )
        .size()
        .x
}

/// Draw one row inside its planned columns. Paint-only: [`show_row`] owns the interaction rects.
fn paint_row(
    ui: &mut Ui,
    c: &RowColumns,
    spec: &RowSpec,
    hovered: bool,
    carried: bool,
    tokens: &Tokens,
) {
    if hovered {
        ui.painter().rect_filled(
            c.content,
            CornerRadius::same(tokens.drawer_row_corner),
            tokens.bg_hover,
        );
    }
    icons::paint_glyph(
        ui,
        c.icon,
        &spec.icon,
        tokens.drawer_icon_size,
        if spec.muted || carried {
            tokens.disabled_text
        } else {
            tokens.text_muted
        },
    );
    // Go's `.sidebar-item:hover` swaps the *text* to `--text-active` too, which is what makes a
    // hovered row read as a target rather than as a highlight behind dead text.
    let colour = if spec.muted || carried {
        tokens.disabled_text
    } else if hovered {
        tokens.text_active
    } else {
        tokens.text_main
    };
    let label = ellipsize_to_width(ui, &spec.label, c.label_width(tokens), tokens);
    ui.painter().text(
        egui::pos2(c.text_x, c.content.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(tokens.font_size),
        colour,
    );
    if let Some(trailing) = &spec.trailing {
        ui.painter().text(
            egui::pos2(
                c.trailing_right + tokens.drawer_trailing_gap,
                c.content.center().y,
            ),
            Align2::LEFT_CENTER,
            trailing.clone(),
            FontId::proportional(tokens.font_size - 1.0),
            tokens.text_muted,
        );
    }
    if let (Some(bar), Some(frac)) = (c.meter, spec.meter) {
        crate::widgets::disk_meter::paint_bar(ui.painter(), bar, tokens, frac);
    }
}

/// Trim `text` to what `width` points of this theme's font can actually hold, with the ellipsis the
/// file rows use (`entry_row`'s `max_rows: 1` + `overflow_character`). Pixel-measured, not estimated:
/// an estimate of one point per character cut `Midgard Survivors` to eight characters in a column
/// that easily holds sixteen, which is what made the drawer rows look empty on their left half.
#[must_use]
pub fn ellipsize_to_width(ui: &Ui, text: &str, width: f32, tokens: &Tokens) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let cut = |keep: usize| -> String {
        let mut s: String = chars.iter().take(keep).collect();
        s.push('\u{2026}');
        s
    };
    if measure_text(ui, text, tokens.font_size, tokens) <= width {
        return text.to_owned();
    }
    // First guess: the share of the string the share of its width that is left. Then step to the
    // widest cut that fits — two or three measures for a volume name, not one per character.
    let full = measure_text(ui, text, tokens.font_size, tokens).max(1.0);
    let mut keep = ((chars.len() as f32) * (width / full)).floor() as usize;
    while keep > 0 && measure_text(ui, &cut(keep), tokens.font_size, tokens) > width {
        keep -= 1;
    }
    while keep < chars.len() && measure_text(ui, &cut(keep + 1), tokens.font_size, tokens) <= width
    {
        keep += 1;
    }
    cut(keep)
}

fn place_spec(place: &Place) -> RowSpec {
    let mut spec = RowSpec::new(place_icon(place.kind), &place.label);
    spec.note = place_note(place);
    spec.muted = !place.exists;
    spec.hover = Some(place.path.clone());
    spec = spec.for_folder(&place.path);
    spec.activate = SidePanelCommand::navigate(&place.path);
    spec
}

fn favourite_spec(place: &Place) -> RowSpec {
    let mut spec = place_spec(place);
    spec.icon = icons::Glyph::Builtin("star");
    spec.remove = Some(SidePanelCommand::RemoveFavourite(place.path.clone()));
    // A bookmark is addressed by the path the config stores — the same string `remove` carries and
    // the key `Session::reorder_bookmarks` folds on. It is *not* re-normalised here: the row came
    // from the stored list, and a second pass over a path the engine already normalised would be a
    // second answer to a question the engine has answered.
    spec.drag = Some(RowKey::Bookmark(place.path.clone()));
    spec
}

/// One Quick Launch row: the stored entry, addressed by its own `id` — which is why
/// [`quick_spec`] takes no index. The drawer used to hand every command the row's position, and a
/// position is a promise the list cannot keep: a row removed above an open card, or (plan §12)
/// dragged, moved out from under it. The id is the row's, minted at [`ZenConfig::load`] or at
/// [`Session::add_quick_launch`], so the row the command names is the row the click landed on.
///
/// Deliberately *not* built on [`place_spec`]: a Quick Launch row's path is a program, not a
/// directory, so it gets no `folder` (no right-click folder menu — there is no folder to open),
/// and it stays **un-muted with no existence probe**. `place_spec` can afford `muted =
/// !place.exists` because the engine's `Places::build` already statted the directory for the
/// frame's whole list; nothing probes a program, so a row whose target is temporarily absent
/// still draws like every other row and says its path in the hover text — `run_quick_launch`
/// is the place that finds out, and it says so there.
///
/// [`ZenConfig::load`]: zenman_core::store::config::ZenConfig::load
/// [`Session::add_quick_launch`]: zenman_core::session::Session::add_quick_launch
fn quick_spec(entry: &QuickLaunch) -> RowSpec {
    let mut spec = RowSpec::new(crate::icons::glyph_for_quick_launch(entry), &entry.name);
    spec.hover = Some(entry.path.clone());
    spec.activate = Some(SidePanelCommand::RunQuickLaunch(entry.id.clone()));
    spec.edit = Some(SidePanelCommand::EditQuickLaunch {
        id: entry.id.clone(),
        entry: entry.clone(),
    });
    spec.remove = Some(SidePanelCommand::RemoveQuickLaunch(entry.id.clone()));
    // The `×` removes a launcher, not a bookmark — the shared slot's default words would say
    // otherwise (`show_row`'s remove tooltip).
    spec.remove_hint = Some("Remove Quick Launch");
    // The id is the grip's handle too: a row that keeps its id across a reorder can be found again
    // after it, which is the whole reason the row has one (plan §9).
    spec.drag = Some(RowKey::Quick(entry.id.clone()));
    spec
}

fn disk_spec(disk: &Disk) -> RowSpec {
    let mut spec = RowSpec::new(if disk.removable { "eject" } else { "drive" }, &disk.label);
    match &disk.unavailable {
        // D8: the reason is short enough to be the row's own text, and it is the one thing the
        // bar cannot say.
        Some(why) => spec.trailing = Some(why.clone()),
        None => {
            // The numbers go to the tooltip; the bar is what fits Go's single line.
            spec.hover = Some(format!(
                "{} free of {}",
                ByteSize(disk.free).humanize(),
                ByteSize(disk.total).humanize()
            ));
            spec.meter = Some(disk_meter::used_fraction(
                disk.total.saturating_sub(disk.free),
                disk.total,
            ));
        }
    }
    spec.muted = disk.unavailable.is_some();
    // An unreadable volume still answers a right-click: `Copy Path` is the one thing that is useful
    // when the drive cannot be entered, and Go's row carries its path regardless.
    spec = spec.for_folder(&disk.mount_point);
    spec.activate = SidePanelCommand::navigate(&disk.mount_point);
    spec
}

/// The typed state of an unreachable place, in one line (D8). `None` when the place is there.
#[must_use]
pub fn place_note(place: &Place) -> Option<String> {
    place
        .unavailable
        .as_ref()
        .map(|why| format!("unreachable — {why}"))
}

fn place_icon(kind: PlaceKind) -> &'static str {
    match kind {
        PlaceKind::Home => "home",
        PlaceKind::Root => "drive",
        PlaceKind::UserDir => "folder",
        PlaceKind::Favourite => "star",
        PlaceKind::Mount => "drive",
    }
}

impl SidePanelCommand {
    /// The command a row sends: `FsPath` is built once here, and a path the parser refuses simply
    /// does not produce a row command at all.
    #[must_use]
    pub fn navigate(path: &str) -> Option<Self> {
        Self::folder(path).map(Self::Navigate)
    }

    /// A path from a settings file or a mount table, typed or refused (plan §4.2's boundary rule: the
    /// string becomes an `FsPath` here, and a row whose path will not parse simply has no menu).
    fn folder(path: &str) -> Option<FsPath> {
        zenman_core::path::AbsPath::from_path(path)
            .map(FsPath::from_abs)
            .ok()
    }
}

/// The order one row's move means, in the keys of the list it was drawn from.
///
/// `moved` is lifted out and put back at the gap the drop bar pointed at: **before** or **after**
/// the row the pointer was over, or at the end. The neighbour's position is taken from the list
/// *after* the lift, which is what makes the answer agree with what the user saw: dragging `A` onto
/// the lower half of `B` in `[A, B, C]` removes `A` first, finds `B` at index 0, and lands on
/// `[B, A, C]` — not on the index the strip had a frame ago, which is the mistake this whole stage
/// exists to stop making.
///
/// `None` when either key is not in the list. That is not a caller bug: the bar was drawn from the
/// frame's layout and the release is answered a frame later, and a row removed from under a held
/// grip has genuinely left the list. Inventing an order for it would move rows the user is not
/// holding, so the drop is refused and the list keeps what it had.
#[must_use]
fn order_after_move(keys: &[String], moved: &str, slot: &DropSlot) -> Option<Vec<String>> {
    let from = keys.iter().position(|key| key == moved)?;
    let mut out = keys.to_vec();
    let key = out.remove(from);
    let at = match slot {
        DropSlot::End => out.len(),
        // A section is not a gap in the list this function was handed the keys of, and
        // `move_drawer_row` refuses one for the same reason: a conversion is a different command,
        // with different writes. The answer is the same refusal, so a caller that skipped the guard
        // still moves nothing.
        DropSlot::Into(_) => return None,
        // The neighbour still has to be there. `End` is the one slot that cannot name a row that
        // left, so it is also the one that cannot be refused for that reason.
        DropSlot::Before(row) | DropSlot::After(row) => {
            let want = row.address();
            let to = out.iter().position(|key| key == want)?;
            if matches!(slot, DropSlot::Before(_)) {
                to
            } else {
                to + 1
            }
        }
    };
    out.insert(at.min(out.len()), key);
    Some(out)
}

/// The command a right-click on `spec`'s row raises, or `None` for a row that is not a folder.
fn folder_menu(spec: &RowSpec, at: egui::Pos2) -> Option<SidePanelCommand> {
    spec.folder
        .clone()
        .map(|path| SidePanelCommand::FolderContext { path, at })
}

impl ZenApp {
    /// Answer one drawer command. Kept on the shell so the panel stays a view.
    pub fn run_side_panel_command(&mut self, command: SidePanelCommand) {
        match command {
            SidePanelCommand::Navigate(path) => {
                let slot = self.model.active_pane;
                self.run_command(slot, PaneCommand::Navigate(path));
            }
            SidePanelCommand::AddCurrent => {
                let slot = self.model.active_pane;
                self.add_current_to_favourites(slot);
            }
            SidePanelCommand::RemoveFavourite(path) => self.remove_favourite_path(&path),
            SidePanelCommand::FolderContext { path, at } => {
                // Recorded exactly as a breadcrumb chip records it, so one folder menu
                // (`open_requested_menu` → `menus::menu_for`) answers both entries.
                let slot = self.model.active_pane;
                self.context_request = Some(crate::app::MenuRequest {
                    slot,
                    subject: crate::app::MenuSubject::Folder(path),
                    at,
                });
            }
            SidePanelCommand::NewAction => {
                let slot = self.model.active_pane;
                self.open_action_editor(slot, None);
            }
            SidePanelCommand::EditAction(action) => {
                let slot = self.model.active_pane;
                self.open_action_editor(slot, Some(action));
            }
            SidePanelCommand::ToggleSection(at) => self.model.left_sections.toggle(at),
            SidePanelCommand::AddQuickLaunch => {
                // Unfold first, both for the card the `+` opens *now* and for the row the Save
                // will append: saving into a folded section used to report “saved (N total)”
                // while drawing nothing, and the row appeared only when the user thought to
                // unfold. The fold is the shell's view state, so clearing it here rides the
                // existing autosave path exactly like a header click does.
                self.model
                    .left_sections
                    .set_folded(DrawerSection::QuickLaunch, false);
                self.open_quick_launch_editor(None, QuickLaunch::default());
            }
            SidePanelCommand::EditQuickLaunch { id, entry } => {
                // The id is the card's whole address (plan §9): no lookup back into the list, and
                // no row the card could land on by accident. A row that left the list between the
                // frame that drew the `edit` glyph and the click that answered it opens a card that
                // Save refuses by id — the same answer the drawer's own commands get.
                self.open_quick_launch_editor(Some(id), entry);
            }
            SidePanelCommand::RemoveQuickLaunch(id) => self.remove_quick_launch_row(&id),
            SidePanelCommand::RunQuickLaunch(id) => self.run_quick_launch(&id),
            SidePanelCommand::BeginRowDrag(key) => {
                // The grip started the drag; the shell carries the row. The *target* is never
                // stored — `show_drag` recomputes it from the rows' rects every frame, exactly like
                // the tab strip (`panels::tab_bar`).
                self.row_drag = Some(RowDrag { key });
            }
            SidePanelCommand::MoveRow { moved, target } => self.move_drawer_row(moved, target),
            SidePanelCommand::ConvertRow { from, into } => self.convert_drawer_row(from, into),
        }
    }

    /// Put a dragged row in the gap the drop bar pointed at (plan §12).
    ///
    /// The order is read out of the engine, spliced, and written back **whole** — the reorder folds
    /// "the listed keys first, then every key the list forgot", so a list whose folded rows were
    /// never drawn cannot lose one, and a command naming a row that is not there cannot invent one.
    /// Success is silent: a row that jumped to a new place *is* the feedback, and the toast the
    /// favourites and the actions already post for their writes is the engine's voice, not this
    /// gesture's. A refused write is said in that same voice.
    fn move_drawer_row(&mut self, moved: RowKey, target: DropSlot) {
        // The drag is over whichever way this lands — the shell must not carry a row into the next
        // gesture, and a frame that draws a muted row nobody is holding is the bug `end_tab_drag`
        // names for the strip.
        self.row_drag = None;
        // A target in another list is plan §13's conversion, and the frame answers that drop with
        // [`SidePanelCommand::ConvertRow`] rather than with this one: the two gestures write
        // different lists. Asserted because the drawer cannot produce either shape here, and refused
        // rather than guessed at because a hand-built command must not move a row the user never
        // grabbed.
        let in_its_own_list = match target.row() {
            Some(want) => want.same_list(&moved),
            // `End` is a gap in the dragged row's list — the only `End` the hit-test can produce.
            // A section names no list this command can splice into.
            None => !matches!(target, DropSlot::Into(_)),
        };
        debug_assert!(
            in_its_own_list,
            "a drop target must be a gap in the dragged row's own list: {moved:?} → {target:?}"
        );
        if !in_its_own_list {
            return;
        }
        let outcome = match &moved {
            RowKey::Quick(id) => {
                let keys: Vec<String> = self
                    .session
                    .quick_launch()
                    .into_iter()
                    .map(|row| row.id)
                    .collect();
                match order_after_move(&keys, id, &target) {
                    Some(order) if order != keys => {
                        self.session.reorder_quick_launch(&order).map(|_| ())
                    }
                    // Nothing moved — including the drop of a row onto its own gap, which is the
                    // gesture that ends where it started. `reorder_*` writes `config.json` whatever
                    // the fold produced, so a jitter of the pointer is not allowed to cost a write.
                    Some(_) | None => Ok(()),
                }
            }
            RowKey::Bookmark(path) => {
                let keys: Vec<String> = self
                    .session
                    .favourites()
                    .into_iter()
                    .map(|row| row.path)
                    .collect();
                match order_after_move(&keys, path, &target) {
                    Some(order) if order != keys => {
                        self.session.reorder_bookmarks(&order).map(|_| ())
                    }
                    Some(_) | None => Ok(()),
                }
            }
            RowKey::Action(id) => {
                let keys: Vec<String> = self
                    .session
                    .custom_actions()
                    .into_iter()
                    .map(|row| row.id)
                    .collect();
                match order_after_move(&keys, id, &target) {
                    Some(order) if order != keys => self.session.action_reorder(&order).map(|_| ()),
                    Some(_) | None => Ok(()),
                }
            }
        };
        if let Err(e) = outcome {
            self.notices.post(
                toast::Level::Error,
                format!("reorder {}: {}", moved.list_noun(), e.user_message()),
            );
        } else if matches!(moved, RowKey::Quick(_) | RowKey::Bookmark(_)) {
            self.invalidate_filesystem_caches();
        }
    }

    /// Carry a dropped row out of one user list and into the other (plan §13): a bookmark becomes a
    /// Quick Launch row, or a Quick Launch row becomes a bookmark.
    ///
    /// The two directions are not symmetrical, and the asymmetry is the point of writing the
    /// destination **first** and removing the source second: a conversion that fails on the way is
    /// then a row that stayed where it was rather than a row that vanished. The one lossy direction
    /// is Quick Launch → Bookmarks, where a bookmark has no field to hold the launcher's chosen
    /// icon — that one is said out loud, in the toast, because a glyph the user picked is worth a
    /// sentence when it is quietly dropped.
    ///
    /// Unlike a reorder, every outcome here is spoken: the row the user was holding has *changed
    /// what it is*, which is the one thing a moved row cannot say for itself.
    fn convert_drawer_row(&mut self, from: RowKey, into: DrawerSection) {
        // The drag is over whichever way this lands — `move_drawer_row`'s reason, word for word.
        self.row_drag = None;
        // The two shapes that cannot mean anything: a row with no list to join (a custom action,
        // whose right drawer has no section to drop into and whose `command` line no conversion may
        // invent), and a row dropped into the section it is already sitting in — which the frame
        // answers with a gap, and which would otherwise duplicate the row. Asserted the way
        // `move_drawer_row` asserts its own impossible target, and refused rather than guessed at.
        let possible = match &from {
            RowKey::Bookmark(_) => into == DrawerSection::QuickLaunch,
            RowKey::Quick(_) => into == DrawerSection::Bookmarks,
            RowKey::Action(_) => false,
        };
        debug_assert!(
            possible,
            "a conversion carries a bookmark or a Quick Launch row into the other user section: {from:?} → {into}"
        );
        if !possible {
            return;
        }
        match &from {
            RowKey::Bookmark(path) => self.convert_bookmark_to_launch(path),
            RowKey::Quick(id) => self.convert_launch_to_bookmark(id),
            // Unreachable: `possible` is false for an action row, and the guard above has returned.
            RowKey::Action(_) => {}
        }
    }

    /// §13's lossless direction: the same path, a name to draw, and nothing thrown away that the
    /// shell could keep — a folder bookmark becomes a launcher for the folder (the desktop opens it)
    /// and a file bookmark becomes one for the file. Two things it cannot carry are said where they
    /// happen: the bookmark's `added_at` (dead data everywhere in the port, read by nobody) and, in
    /// the one case the engine cannot match a stored row, the bookmark itself.
    fn convert_bookmark_to_launch(&mut self, path: &str) {
        // The row has to still be there, for the same reason `convert_launch_to_bookmark` looks its
        // row up first: the drawer is live under a held grip, and a bookmark removed mid-drag has no
        // name and nothing for the launcher to replace. `remove_favourite` would answer `Ok` for the
        // path it does not hold, so this is the only place the disappearance can be noticed.
        let Some(bookmark) = self
            .session
            .favourites()
            .into_iter()
            .find(|row| row.path == path)
        else {
            self.notices
                .post(toast::Level::Error, format!("bookmarks: no row {path}"));
            return;
        };
        // The name is the bookmark's own label when it has one — the words the row on screen shows,
        // which is `Bookmark::label` or Go's derivation of the path (`sidebar.js:66`), exactly the
        // rule `favourite_places` applies to draw the row in the first place. A stored label of
        // spaces is no label: the drawer would draw an empty row, so it takes the derivation.
        let name = bookmark
            .label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| bookmark_label(path));
        // Destination first. `add_quick_launch` mints the id (plan §9), so the draft carries none.
        if let Err(e) = self.session.add_quick_launch(QuickLaunch {
            id: String::new(),
            name,
            path: path.to_string(),
            icon: String::new(),
        }) {
            self.notices.post(
                toast::Level::Error,
                format!("move to Quick Launch: {}", e.user_message()),
            );
            return;
        }
        self.invalidate_filesystem_caches();
        // The row the user just asked for is a row they want to see — the same auto-unfold the `+`
        // and Save give a new row, for the same reason: a write into a folded section toasts while
        // drawing nothing.
        self.model
            .left_sections
            .set_folded(DrawerSection::QuickLaunch, false);
        // Source second, and a refusal of it is *said*: the row is now in both lists, which the
        // user has to know about to fix. `Ok` is not the fact "the bookmark left", either:
        // `remove_favourite` normalises what it is handed and retains on that key, so a row the Go
        // migration (or a hand-edit) wrote as `/x/` is not the `/x` its removal compares — the write
        // succeeds and the row stays. The length is the fact, exactly as the other direction reads
        // the dedup's length, and the warning is what makes a half-done pair visible.
        let before = self.session.favourites().len();
        let stayed = match self.session.remove_favourite(path) {
            Err(_) => true,
            Ok(list) => list.len() >= before,
        };
        if stayed {
            self.notices.post(
                toast::Level::Warning,
                format!(
                    "moved to Quick Launch — but the bookmark stayed: the config spells that path \
                     another way ({path})"
                ),
            );
        } else {
            self.notices
                .post(toast::Level::Success, "moved to Quick Launch");
        }
    }

    /// §13's lossy direction: the launcher's path becomes a bookmark, and its chosen icon has
    /// nowhere to go. Refused outright when the path is already bookmarked, because the alternative
    /// is to remove the user's launcher row in exchange for nothing.
    fn convert_launch_to_bookmark(&mut self, id: &str) {
        let Some(row) = self.session.quick_launch_by_id(id) else {
            // The row left the list between the frame that drew the grip and the release that
            // answered it — the drawer is live under every gesture, and the `×` answers a click.
            self.notices
                .post(toast::Level::Error, format!("quick launch: no row {id}"));
            return;
        };
        // `add_favourite` dedupes on the normalised path and answers the list either way, so the
        // only way to learn whether it *added* anything is to compare the two lengths. A path the
        // row spells differently from the bookmark (`/x/` against `/x`) dedupes to the same key, and
        // that is exactly the case this check exists for.
        let before = self.session.favourites().len();
        match self.session.add_favourite(&row.path) {
            // A launcher whose path the engine will not accept as a bookmark — a bare `firefox` on
            // `PATH` is the ordinary one — gets the engine's refusal, and keeps its row.
            Err(e) => self.notices.post(
                toast::Level::Error,
                format!("move to Bookmarks: {}", e.user_message()),
            ),
            Ok(list) if list.len() == before => self.notices.post(
                toast::Level::Warning,
                "not moved — that path is already bookmarked",
            ),
            Ok(_) => {
                self.invalidate_filesystem_caches();
                self.model
                    .left_sections
                    .set_folded(DrawerSection::Bookmarks, false);
                match self.session.remove_quick_launch(id) {
                    Ok(_) => {
                        // The icon is the one thing the destination cannot hold: `Bookmark` has no
                        // such field, so the glyph is dropped — and said, when the row had one.
                        let said = if row.icon.trim().is_empty() {
                            "moved to Bookmarks".to_string()
                        } else {
                            "moved to Bookmarks — its icon was left behind".to_string()
                        };
                        self.notices.post(toast::Level::Success, said);
                    }
                    // Both facts, in one sentence: the bookmark exists, and the row did not leave.
                    Err(e) => self.notices.post(
                        toast::Level::Warning,
                        format!(
                            "bookmarked — but the Quick Launch row stayed: {}",
                            e.user_message()
                        ),
                    ),
                }
            }
        }
    }

    /// The `×` on a Quick Launch row, in the words `remove_favourite_path` uses for the bookmark
    /// `×`: the count the list has now, so the toast says what the row's disappearance left.
    fn remove_quick_launch_row(&mut self, id: &str) {
        match self.session.remove_quick_launch(id) {
            Ok(_) => {
                self.invalidate_filesystem_caches();
                // The drawer stays live under an open card (the backdrop takes no clicks), so the
                // row a card is editing can be deleted from underneath it. Addressed by id there is
                // nothing to *re-aim* — no other row is ever reachable from the card — but a card
                // about a row the config no longer has has no subject, so it closes; the user
                // pressed the `×` themselves, so the closing is shown rather than only said.
                self.close_quick_launch_editor_for(id);
                let left = self.session.quick_launch().len();
                self.notices.post(
                    toast::Level::Success,
                    format!("quick launch removed — {left} row(s)"),
                );
            }
            Err(e) => self.notices.post(
                toast::Level::Error,
                format!("quick launch: {}", e.user_message()),
            ),
        }
    }

    /// Close the Quick Launch card if — and only if — it is editing the row with this `id`.
    ///
    /// The words the action editor's `Delete` uses for its silent
    /// [`crate::dialogs::Dialogs::close`], plus a toast: here the disappearance happened *under*
    /// a card the user was still typing in, so it is said rather than only shown. A card about any
    /// other row — including one that used to sit above the removed row — keeps its subject, which
    /// is the whole point of addressing rows by id (plan §9).
    fn close_quick_launch_editor_for(&mut self, id: &str) {
        let orphaned = matches!(
            self.dialogs.active(),
            Some(Dialog::QuickLaunchEditor(card)) if card.id.as_deref() == Some(id)
        );
        if orphaned {
            self.dialogs.close();
            self.notices.post(
                toast::Level::Warning,
                "quick launch: the row being edited was removed",
            );
        }
    }

    /// Go's `addCurrentToBookmarks` (`sidebar.js:135-150`), the target `Command::AddToFavorites`
    /// has been waiting for since step 7.
    pub fn add_current_to_favourites(&mut self, slot: PaneSlot) {
        match self.shown_dir_abs(slot) {
            Some(dir) => {
                let path = dir.to_string();
                self.add_favourite_path(&path);
            }
            None => self.notices.post(
                toast::Level::Warning,
                "this pane has no directory to favourite",
            ),
        }
    }

    /// `POST /api/places` `{"action":"add"}` (`api/places.go:147-166`): deduplicated, persisted.
    pub fn add_favourite_path(&mut self, path: &str) {
        match self.session.add_favourite(path) {
            Ok(list) => {
                self.invalidate_filesystem_caches();
                self.notices.post(
                    toast::Level::Success,
                    format!("favourite added — {} bookmark(s)", list.len()),
                );
            }
            Err(e) => self.notices.post(
                toast::Level::Error,
                format!("favourite: {}", e.user_message()),
            ),
        }
    }

    /// `POST /api/places` `{"action":"remove"}` (`api/places.go:167-186`).
    pub fn remove_favourite_path(&mut self, path: &str) {
        match self.session.remove_favourite(path) {
            Ok(list) => {
                self.invalidate_filesystem_caches();
                self.notices.post(
                    toast::Level::Success,
                    format!("favourite removed — {} bookmark(s)", list.len()),
                );
            }
            Err(e) => self.notices.post(
                toast::Level::Error,
                format!("favourite: {}", e.user_message()),
            ),
        }
    }
}

/// `Places` is named in the module docs as the panel's model; this is the seam that keeps it a
/// type the shell can hand over (plan §5.8's `SidePanelModel`).
#[must_use]
pub fn places_have_disks(places: &Places) -> bool {
    !places.disks.is_empty()
}

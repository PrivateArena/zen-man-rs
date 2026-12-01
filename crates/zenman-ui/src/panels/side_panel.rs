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
use zenman_core::services::places::{Disk, Place, PlaceKind, Places};
use zenman_core::store::config::{CustomAction, PaneSlot, QuickLaunch};

use crate::app::ZenApp;
use crate::dialogs::Dialog;
use crate::icons;
use crate::panels::file_pane::PaneCommand;
use crate::panels::nav_bar;
use crate::sidebars::Sidebar;
use crate::state::{DrawerSection, SectionFold};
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
        /// The row's position in `config.quick_launch`.
        at: usize,
        /// The stored entry, handed over as the card's draft.
        entry: QuickLaunch,
    },
    /// The `×` on a Quick Launch row: drop the row at this index (`docs/quick-launch-plan.md` §3).
    RemoveQuickLaunch(usize),
    /// Click on a Quick Launch row: run the program the entry names
    /// (`docs/quick-launch-plan.md` §4).
    RunQuickLaunch(usize),
}

/// One drawer row's content: Go's `.sidebar-item` — an icon, a label, and a right-hand column.
///
/// The column is either short text (a custom action's role) or a capacity meter (a mounted drive).
/// The meter is what the 250 px panel can actually afford: Go's own row prints only the volume name
/// (`sidebar.js:114-117`), and the port's numbers — `369.8 GiB free of 915.8 GiB` — are twice the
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
    let places = app.session.places();
    // The fold is read once for the frame: a header click reports [`SidePanelCommand::ToggleSection`],
    // the shell flips it, and the *next* frame draws the folded section.
    let fold = app.model.left_sections;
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
                    show_row(ui, &tokens, &place_spec(place), out);
                }
            },
        );
        // The header is drawn whether or not the section has rows: the fold and the `+` live in
        // it, so an empty Quick Launch is still a section the user can reach and fill.
        section(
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
                for (at, entry) in places.quick.iter().enumerate() {
                    show_row(ui, &tokens, &quick_spec(entry, at), out);
                }
            },
        );
        section(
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
                    show_row(ui, &tokens, &favourite_spec(place), out);
                }
            },
        );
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
                    show_row(ui, &tokens, &disk_spec(disk), out);
                }
            },
        );
    }) {
        out.push(command);
    }
    run(app, out);
}

/// Draw the right drawer: Go's Custom Actions manager.
pub fn show_right(app: &mut ZenApp, ui: &mut Ui) {
    let tokens = app.tokens;
    let actions = app.session.config().custom_actions;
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
                show_row(ui, &tokens, &spec, &mut out);
            }
        },
    ) {
        out.push(command);
    }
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
) {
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

/// The row itself: one rect, one click target, and everything else painted inside it.
///
/// Go's `.sidebar-item` is a single flex line — 10/12 px padding, an 18 px icon box with a 10 px
/// margin, the label, then the right-hand column (`sidebar.css:55-77`). That is why this is one
/// allocation plus paint rather than an `egui::Button`: a button *centres* what it is given, and a
/// centred label beside a left-aligned icon is exactly the dead space this row must not have.
fn show_row(ui: &mut Ui, tokens: &Tokens, spec: &RowSpec, out: &mut Vec<SidePanelCommand>) {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), tokens.row_height),
        Sense::click(),
    );
    let hovered = response.hovered();
    let columns = RowColumns::plan(ui, rect, spec, tokens);
    if ui.is_rect_visible(rect) {
        paint_row(ui, &columns, spec, hovered, tokens);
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
    // there, so the row never changes width between frames. The `edit` glyph follows the same rule.
    if spec.remove.is_some() && (hovered || remove_hovered) && ui.is_rect_visible(columns.remove) {
        ui.painter().text(
            columns.remove.center(),
            Align2::CENTER_CENTER,
            "×",
            FontId::proportional(tokens.font_size),
            if spec.muted {
                tokens.disabled_text
            } else {
                tokens.text_main
            },
        );
    }
    if spec.edit.is_some() && (hovered || edit_hovered) && ui.is_rect_visible(columns.edit) {
        icons::paint(
            ui,
            columns.edit,
            "edit",
            tokens.drawer_icon_size,
            if spec.muted {
                tokens.disabled_text
            } else {
                tokens.text_main
            },
        );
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
}

impl RowColumns {
    fn plan(ui: &Ui, rect: Rect, spec: &RowSpec, tokens: &Tokens) -> Self {
        let edge = tokens.drawer_pad_x + tokens.drawer_row_pad_x;
        let content = Rect::from_min_max(
            egui::pos2(rect.min.x + edge, rect.min.y),
            egui::pos2(rect.max.x - edge, rect.max.y),
        );
        let icon = Rect::from_min_size(
            egui::pos2(
                content.min.x,
                rect.center().y - tokens.drawer_icon_box / 2.0,
            ),
            Vec2::splat(tokens.drawer_icon_box),
        );
        let text_x = content.min.x + tokens.drawer_icon_box + tokens.row_icon_gap;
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

/// Draw one row inside its planned columns. Paint-only: [`show_row`] owns the two interaction rects.
fn paint_row(ui: &mut Ui, c: &RowColumns, spec: &RowSpec, hovered: bool, tokens: &Tokens) {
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
        if spec.muted {
            tokens.disabled_text
        } else {
            tokens.text_muted
        },
    );
    // Go's `.sidebar-item:hover` swaps the *text* to `--text-active` too, which is what makes a
    // hovered row read as a target rather than as a highlight behind dead text.
    let colour = if spec.muted {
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
    spec
}

/// One Quick Launch row: the stored entry, drawn at its index in `config.quick_launch` — which
/// **is** the command's `at`, because the drawer and the engine read the same vec in the same
/// order and the writers (`Session::{add,update,remove}_quick_launch`) are the only things that
/// reshuffle it.
///
/// Deliberately *not* built on [`place_spec`]: a Quick Launch row's path is a program, not a
/// directory, so it gets no `folder` (no right-click folder menu — there is no folder to open),
/// and it stays **un-muted with no existence probe**. `place_spec` can afford `muted =
/// !place.exists` because the engine's `Places::build` already statted the directory for the
/// frame's whole list; nothing probes a program, so a row whose target is temporarily absent
/// still draws like every other row and says its path in the hover text — `run_quick_launch`
/// is the place that finds out, and it says so there.
fn quick_spec(entry: &QuickLaunch, at: usize) -> RowSpec {
    let mut spec = RowSpec::new(crate::icons::glyph_for_quick_launch(entry), &entry.name);
    spec.hover = Some(entry.path.clone());
    spec.activate = Some(SidePanelCommand::RunQuickLaunch(at));
    spec.edit = Some(SidePanelCommand::EditQuickLaunch {
        at,
        entry: entry.clone(),
    });
    spec.remove = Some(SidePanelCommand::RemoveQuickLaunch(at));
    // The `×` removes a launcher, not a bookmark — the shared slot's default words would say
    // otherwise (`show_row`'s remove tooltip).
    spec.remove_hint = Some("Remove Quick Launch");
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
            SidePanelCommand::EditQuickLaunch { at, entry } => {
                self.open_quick_launch_editor(Some(at), entry);
            }
            SidePanelCommand::RemoveQuickLaunch(at) => self.remove_quick_launch_row(at),
            SidePanelCommand::RunQuickLaunch(at) => self.run_quick_launch(at),
        }
    }

    /// The `×` on a Quick Launch row, in the words `remove_favourite_path` uses for the bookmark
    /// `×`: the count the list has now, so the toast says what the row's disappearance left.
    fn remove_quick_launch_row(&mut self, at: usize) {
        match self.session.remove_quick_launch(at) {
            Ok(_) => {
                // The list just shifted under anything that addresses rows by position — the
                // open card first among them (the retarget lives here, at the remove, because
                // this is the frame that moves the rows).
                self.retarget_quick_launch_editor(at);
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

    /// Re-aim or close the Quick Launch card after the row at `removed` left the list.
    ///
    /// The card addresses its row by index, and the drawer behind it stays live — the backdrop
    /// allocates no input sense (`dialogs::paint_backdrop`), so the `×` of the very row the card
    /// is editing answers a click from under the open card. Without this, the card would Save
    /// onto whatever row slid into its index: deleting the edited row re-created it on top of
    /// its neighbour, and deleting a row *above* it wrote the draft into the wrong row.
    /// A card aimed at the removed row has no subject left — it closes, in the words the
    /// action editor's `Delete` says with its silent [`crate::dialogs::Dialogs::close`]: a card that stayed
    /// open would be about a row the config no longer has. There the user pressed the delete
    /// themselves; here the disappearance happened *under* the card, so it is said in a toast
    /// rather than only shown. A card aimed past the removed row simply follows the rows down.
    fn retarget_quick_launch_editor(&mut self, removed: usize) {
        let mut orphaned = false;
        if let Some(Dialog::QuickLaunchEditor(card)) = self.dialogs.active_mut() {
            match card.at {
                Some(at) if at == removed => orphaned = true,
                Some(at) if at > removed => card.at = Some(at - 1),
                // The edited row sits below the removed one (its index still names it), or
                // the card has no row yet.
                _ => {}
            }
        }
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
            Ok(list) => self.notices.post(
                toast::Level::Success,
                format!("favourite added — {} bookmark(s)", list.len()),
            ),
            Err(e) => self.notices.post(
                toast::Level::Error,
                format!("favourite: {}", e.user_message()),
            ),
        }
    }

    /// `POST /api/places` `{"action":"remove"}` (`api/places.go:167-186`).
    pub fn remove_favourite_path(&mut self, path: &str) {
        match self.session.remove_favourite(path) {
            Ok(list) => self.notices.post(
                toast::Level::Success,
                format!("favourite removed — {} bookmark(s)", list.len()),
            ),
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

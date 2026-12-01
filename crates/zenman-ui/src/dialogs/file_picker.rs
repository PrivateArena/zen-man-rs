//! The file/folder **picker card**: the frame, the title, the footer, the answer
//! (`.scratch/PLAN_file-picker.md` step 3a).
//!
//! The browsing is [`FileBrowser`]'s — a widget in `widgets/` that does not know this card exists.
//! What lives here is the *modal* half: the [`modal_frame`] chrome, the target's footer, the Save name
//! box, the two pointer doors out, and the shape of the answer ([`Picked`]).
//!
//! # Why this is not a `Dialog`
//!
//! [`Dialogs::open`](super::Dialogs::open) holds exactly one card and refuses a second
//! (`dialogs/mod.rs`, tested by `a_second_dialog_is_refused_while_one_is_open…` in
//! `tests/dialogs.rs`) — and the whole point of this card is that it opens *over* the action editor's
//! Icon popup (step 4) without costing the user the draft they are typing in. So `ZenApp` owns it in a
//! slot of its own, drawn immediately after [`super::Dialogs::show`] on [`egui::Order::Foreground`] —
//! the placement [`ExtractProgress`] uses and for the same reason: in this egui fork the
//! last-allocated overlapping rect owns the pointer (`menus/mod.rs`, [`result_menu`]'s module doc).
//!
//! # The dim is borrowed, not doubled
//!
//! [`Dialogs::show`](super::Dialogs::show) paints the backdrop for the card it owns. When this card is
//! drawn on top of that, a second dim would darken the same frame twice, so the card asks — **every
//! frame, at draw time**: [`FilePicker::set_backdrop`] is off while a dialog is up, on the frame the
//! card underneath is gone. Deciding it once at open would strand a picker that outlived the card
//! under it with no dim at all.
//!
//! # The frame it waits
//!
//! A press that opened the card is still live in the frame the card appears in, so the click-outside
//! test is armed one frame late and reads the *previous* frame's rect — this frame's rect does not
//! exist until it has been painted. Both guards are [`result_menu`]'s, applied the way
//! [`crate::dialogs::quick_find`] applies them.
//!
//! # Escape belongs to whoever is on top
//!
//! [`escape_first`] is the door: it reads <kbd>Escape</kbd> with [`consume_key`], which **deletes** the
//! event (`keymap.rs`), so the first reader answers and every later one sees nothing. The picker must
//! be first, or the card underneath would close on a key meant for the card above it.

use std::sync::Arc;

use egui::{Align2, Area, Key, Order, Rect, TextEdit, Ui, Vec2, vec2};

use zenman_core::path::FsPath;
use zenman_core::services::dirs::DirService;

use crate::dialogs::confirm::modal_frame;
use crate::dialogs::result_menu::dismiss_by_click;
use crate::dialogs::{close_button, paint_backdrop};
use crate::keymap::consume_key;
use crate::theme::Tokens;
use crate::widgets::file_browser::{BrowserCtx, BrowserOutcome, FileBrowser};
// The target the *body* enforces, re-exported so a caller of the card spells it where the plan
// says: `zenman_ui::dialogs::file_picker::PickerTarget`.
pub use crate::widgets::file_browser::PickerTarget;
// The card's title ellipses through the body's one `fit_text` — the brief's rule: no second one.
use crate::widgets::file_browser::fit_text;

// The card's own measurements (geometry guard); `action_editor.rs`'s header is the idiom.

/// The card's width: the sidebar plus a listing that can print a name without ellipsising half the
/// filesystem. Between [`Tokens::dialog_width`] and [`Tokens::dialog_max_width`]. Internal: the
/// tests measure the card through the painted rects, not through this number.
const CARD_W: f32 = 620.0;
/// The gap above the listing band and above the footer.
const BAND_GAP: f32 = 6.0;
/// The gap the footer keeps between its two buttons.
const FOOTER_GAP: f32 = 8.0;
/// The Save name box's width; the label beside it takes the rest of the row.
const NAME_W: f32 = 260.0;
/// The Cancel button's width, and the room a measured button label keeps at each end.
const CANCEL_W: f32 = 76.0;
const BUTTON_PAD_X: f32 = 12.0;
/// The title's font size (the cards' other labels ride `Tokens::font_size`).
const TITLE_SIZE: f32 = 14.0;
/// The room the title keeps at the ✕, and the air its galley may not spend (`fit_text` measures
/// against the rest — the ✕-avoidance the old unmeasured label never had).
const CLOSE_GAP: f32 = 8.0;
const TITLE_PAD_X: f32 = 4.0;
/// The footer's negative answer, in the crate's one spelling of it.
const CANCEL_LABEL: &str = "Cancel";

/// What the picker's answer is.
///
/// [`Self::path`] is always the whole story: the picked file, the picked folder, or the folder plus the
/// typed name for a save. [`Self::name`] is the extra half a `Save` caller wants on its own — the file
/// name with the extension already appended — and `None` for the two pick modes, where there is no name
/// that is not already in the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    /// The answer, resolved: an [`FsPath`], so the caller can hand it straight to the engine.
    pub path: FsPath,
    /// A `Save` answer's file name (`exts[0]` appended when the typed name carried none of them).
    pub name: Option<String>,
}

/// A bookmark the star asked for. The card never writes config: the shell drains these and calls
/// [`ZenApp::add_favourite_path`](crate::app::ZenApp::add_favourite_path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkWrite {
    /// The folder the star stood for.
    pub path: FsPath,
    /// `true` = add it, `false` = remove it.
    pub on: bool,
}

/// What drawing the card produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerExit {
    /// Still open.
    Open,
    /// Dismissed without an answer: <kbd>Escape</kbd>, Cancel, the ✕, or a click outside.
    Cancelled,
    /// Accepted.
    Picked(Picked),
}

/// The card. The shell holds at most one, in `ZenApp::file_picker`.
pub struct FilePicker {
    /// The browsing body: bar, sidebar, list.
    body: FileBrowser,
    /// What the user is picking, and therefore what the footer will accept.
    target: PickerTarget,
    /// The footer's word for "yes" ([`PickerTarget::accept_label`], kept as a `String` so the button
    /// label needs no borrow of `self` while the frame is being laid out).
    accept: String,
    /// The Save name box. Seeded at open from the target, and only then — never under the user's
    /// keys.
    name: String,
    /// The frame the card appeared in: nothing may be dismissed in it (module doc).
    fresh: bool,
    /// `false` while a dialog is already dimming the shell behind this card. The shell re-decides
    /// this **every frame** ([`Self::set_backdrop`], module doc).
    backdrop: bool,
    /// The card's rect **as painted last frame**, which is the rect a click is compared against.
    rect: Option<Rect>,
    /// Bookmarks the star asked for, drained by the shell.
    writes: Vec<BookmarkWrite>,
    /// The overwrite note, cached under `(the dir the bar shows, the resolved name)` — the note
    /// re-probes (one `lstat`) only when that key changes, not every frame (the
    /// `ZenApp::icons_stale`/`refresh_clip` idiom, `app.rs`).
    note: Option<(FsPath, String, Option<String>)>,
}

impl FilePicker {
    /// Open over `initial` (the filesystem root when there is none), aimed at `target`.
    #[must_use]
    pub fn open(target: PickerTarget, initial: Option<FsPath>) -> Self {
        let start = initial.unwrap_or_else(|| FsPath::ROOT.clone());
        let accept = target.accept_label().to_string();
        let name = target.seed_name().unwrap_or_default().to_string();
        Self {
            body: FileBrowser::open(start),
            target,
            accept,
            name,
            fresh: true,
            backdrop: true,
            rect: None,
            writes: Vec::new(),
            note: None,
        }
    }

    /// Say whether this card owns the dim (off while a dialog is up underneath). The shell calls
    /// this on **every** frame it draws the picker — the card underneath can close at any moment,
    /// and a decision made once at open would leave this card undimmed forever after (module doc).
    pub fn set_backdrop(&mut self, on: bool) {
        self.backdrop = on;
    }

    /// The browsing body, read-only (tests, and a card that wants to say what the bar shows).
    #[must_use]
    pub fn body(&self) -> &FileBrowser {
        &self.body
    }

    /// The browsing body, for the shell that pushes a favourites snapshot into it
    /// ([`FileBrowser::set_places`]).
    #[must_use]
    pub fn body_mut(&mut self) -> &mut FileBrowser {
        &mut self.body
    }

    /// The folder the bar shows.
    #[must_use]
    pub fn dir(&self) -> &FsPath {
        self.body.dir()
    }

    /// What the card was aimed at. The shell asks before it records a `Picked` answer into the
    /// recents ring: a `Files`/`Save` answer is a **file**, a `Folder` answer is the folder the
    /// listing already recorded when it landed (step 3b R2 — the ring holds one entry per event,
    /// not one per door).
    #[must_use]
    pub fn target(&self) -> &PickerTarget {
        &self.target
    }

    /// Lift the bookmark writes the star produced (see [`BookmarkWrite`]).
    pub fn take_writes(&mut self) -> Vec<BookmarkWrite> {
        std::mem::take(&mut self.writes)
    }

    /// Draw the card and report what it decided.
    pub fn show(&mut self, ui: &mut Ui, ctx: &BrowserCtx<'_>) -> PickerExit {
        // The tokens are borrowed, not copied: `Tokens` is a big `Copy` struct and a frame has no
        // business memcpy-ing it.
        let tokens = ctx.tokens;
        if self.backdrop {
            // The same dim `Dialogs::show` paints, for the same reason: nothing of the listing should
            // read through the frame.
            paint_backdrop(ui, tokens);
        }
        let fresh = self.fresh;
        let last = self.rect;
        let mut outcome = BrowserOutcome::None;
        let mut closed = false;
        let mut accept = false;
        let area = Area::new(ui.scope_id().with("zenman-file-picker"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(Order::Foreground)
            .constrain(true)
            // The sizing pass measures at this width, so the first frame is the designed card —
            // not egui's stock 600-wide `default_area_size`. The card's width is then held by
            // [`modal_frame`] alone: nothing in either column may stretch it (the title's elision
            // in [`Self::show_title`] is the rule made visible).
            .default_width(CARD_W)
            .show(ui.ctx(), |ui| {
                modal_frame(tokens, ui, CARD_W, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(0.0, tokens.dialog_gap);
                    self.show_title(ui, tokens, &mut closed);
                    ui.add_space(BAND_GAP);
                    outcome = self.body.show(ui, ctx, &self.target);
                    ui.add_space(BAND_GAP);
                    accept = self.show_footer(ui, ctx, &mut closed);
                });
            });
        if let BrowserOutcome::BookmarkToggled { path, on } = &outcome {
            self.writes.push(BookmarkWrite {
                path: path.clone(),
                on: *on,
            });
        }
        self.fresh = false;
        self.rect = Some(area.response.rect);
        // The order is the *user's* order, and it is `quick_find`'s rule: a click of a footer button
        // in the same frame as a key answer is not a second answer — the key already landed.
        let exit = if closed {
            PickerExit::Cancelled
        } else if let BrowserOutcome::Picked(path) = outcome {
            PickerExit::Picked(self.answer_for(path))
        } else if accept {
            self.footer_answer()
                .map_or(PickerExit::Open, PickerExit::Picked)
        } else {
            PickerExit::Open
        };
        // …and the pointer's door: Go's document-level click handler, armed one frame and reading the
        // rect the card had when it was last painted.
        if exit == PickerExit::Open
            && dismiss_by_click(ui, last.unwrap_or(area.response.rect), None, fresh)
        {
            return PickerExit::Cancelled;
        }
        exit
    }

    // ---------------------------------------------------------------------------- the answer

    /// The answer to "`path` was chosen": the path, plus the name a `Save` caller still wants.
    fn answer_for(&self, path: FsPath) -> Picked {
        let name = match &self.target {
            PickerTarget::Save { .. } => path.last_segment().map(str::to_string),
            _ => None,
        };
        Picked { path, name }
    }

    /// The answer the footer would give right now, `None` when there is nothing to answer with.
    fn footer_answer(&self) -> Option<Picked> {
        match &self.target {
            PickerTarget::Files { .. } => {
                let entry = self.body.picked_file(&self.target)?;
                let path = self.body.dir().join(&entry.name).ok()?;
                Some(Picked { path, name: None })
            }
            PickerTarget::Folder => Some(Picked {
                path: self.body.dir().clone(),
                name: None,
            }),
            PickerTarget::Save { .. } => {
                let name = self.resolved_name()?;
                let path = self.body.dir().join(&name).ok()?;
                Some(Picked {
                    path,
                    name: Some(name),
                })
            }
        }
    }

    /// What the name box says, with the extension the target wants already appended. `None` when the
    /// box is empty, which is the `Save` footer's disabled state.
    fn resolved_name(&self) -> Option<String> {
        let name = self.name.trim();
        if name.is_empty() {
            return None;
        }
        let exts = self.target.exts().unwrap_or(&[]);
        let has_ext = name.rsplit_once('.').is_some_and(|(_, ext)| {
            let ext = ext.to_ascii_lowercase();
            exts.iter().any(|want| *want == ext)
        });
        if has_ext || exts.is_empty() {
            return Some(name.to_string());
        }
        // The reference's rule, and every OS save panel's: a bare name becomes `exts[0]`.
        Some(format!("{name}.{}", exts[0]))
    }

    /// Is there an answer right now? `Files` wants a selected file; `Folder` always has the folder the
    /// bar shows; `Save` always wants a name.
    #[must_use]
    fn can_accept(&self) -> bool {
        self.footer_answer().is_some()
    }

    // ---------------------------------------------------------------------------- the pieces

    /// The title row: what the card is for, and the ✕ every card of this crate has.
    ///
    /// The words come from [`PickerTarget::title`] — short, because the chip bar one line below
    /// already prints the full path. The row is **right-to-left**: the ✕ claims its box first and
    /// the title gets what is left, ellipsised through the body's one [`fit_text`] (an unwrapped
    /// label in a horizontal row measures at `TextWrapMode::Extend` in this fork — the old
    /// `"Choose in <path>"` string ran under the ✕ *and* widened the shrink-wrapped card, which is
    /// why the columns looked mis-bandged: the list honestly filled the space the title had stolen).
    fn show_title(&self, ui: &mut Ui, tokens: &Tokens, cancel: &mut bool) {
        // The ✕'s box is measured out of the budget **first** — the trail's trick, and the
        // reason the label can never run under the ✕ again. The row stays a plain
        // left-to-right `horizontal`: a `with_layout(right_to_left)` whose first item is a
        // wrapping label makes the label's box the whole remaining line (this fork's wrap
        // branch), and the one-line title then reflows to the far end of that box — the card
        // grows a `toolbar_height`-tall empty band above the bar. Measuring here keeps the
        // label exactly one line and leaves the ✕ to the `rtl` sub-row, as before.
        let close_w = crate::dialogs::close_button_side(tokens);
        let room = (ui.available_width() - close_w - CLOSE_GAP - TITLE_PAD_X).max(0.0);
        let text = fit_text(ui, self.target.title(), room, tokens);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(text)
                    .color(tokens.text_main)
                    .size(TITLE_SIZE)
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if close_button(ui, tokens) {
                    *cancel = true;
                }
            });
        });
    }

    /// The Save name box (when that is the target) and the Cancel / accept pair. Returns `true` when
    /// the accept button, or <kbd>Enter</kbd> in the box, answered; a Cancel or ✕ sets `closed`.
    fn show_footer(&mut self, ui: &mut Ui, ctx: &BrowserCtx<'_>, closed: &mut bool) -> bool {
        let tokens = ctx.tokens;
        let mut accepted = false;
        if matches!(self.target, PickerTarget::Save { .. }) {
            let note = self.cached_note(ctx.dirs);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Name")
                        .color(tokens.text_muted)
                        .size(tokens.font_size),
                );
                let response = ui.add(
                    TextEdit::singleline(&mut self.name)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(NAME_W),
                );
                let response = response.on_hover_text("The file lands in the folder above");
                response.widget_info(|| {
                    let mut info = egui::WidgetInfo::new(egui::Role::TextInput);
                    info.label = Some("File name".to_string());
                    info
                });
                // <kbd>Enter</kbd> in the box is the answer, exactly as the address field takes it: a
                // single-line `TextEdit` gives up its focus on the key, and the key is still in the
                // input this frame — the body's own <kbd>Enter</kbd> read is gated on
                // `text_edit_focused`, so it never ate it.
                if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    accepted = true;
                }
            });
            if let Some(note) = note {
                ui.label(
                    egui::RichText::new(note)
                        .color(tokens.text_muted)
                        .size(tokens.font_size - 1.0),
                );
            }
        }
        ui.add_space(BAND_GAP);
        let enabled = self.can_accept();
        let accept_w = self.accept_width(ui, tokens);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let response = ui
                .add_enabled_ui(enabled, |ui| {
                    ui.add_sized(
                        vec2(accept_w, tokens.menu_item_height),
                        egui::Button::new(
                            egui::RichText::new(self.accept.as_str())
                                .color(if enabled {
                                    tokens.text_main
                                } else {
                                    tokens.text_muted
                                })
                                .size(tokens.font_size),
                        ),
                    )
                })
                .inner;
            if response.clicked() {
                accepted = true;
            }
            ui.add_space(FOOTER_GAP);
            if ui
                .add_sized(
                    vec2(CANCEL_W, tokens.menu_item_height),
                    egui::Button::new(
                        egui::RichText::new(CANCEL_LABEL)
                            .color(tokens.text_muted)
                            .size(tokens.font_size),
                    ),
                )
                .clicked()
            {
                *closed = true;
            }
        });
        accepted
    }

    /// The accept button's width: its own label, measured (a galley, never an estimate — the rule the
    /// crumb trail measures by), plus the button's padding.
    fn accept_width(&self, ui: &Ui, tokens: &Tokens) -> f32 {
        let job = egui::text::LayoutJob::simple(
            self.accept.clone(),
            tokens.font(),
            tokens.text_main,
            f32::INFINITY,
        );
        ui.painter().layout_job(job).size().x + BUTTON_PAD_X * 2.0
    }

    /// "This name is already there", when the engine can say so — **cached**.
    ///
    /// The note is keyed on `(the dir the bar shows, the resolved name)` and the `lstat` runs only
    /// when that key changes — the `ZenApp::icons_stale`/`refresh_clip` idiom (`app.rs`). The
    /// per-frame version was one `stat` plus two `String` allocations and a path join on **every
    /// frame of a static card**, which is not "cheap" the way an occasional probe is.
    fn cached_note(&mut self, dirs: &Arc<DirService>) -> Option<String> {
        let name = self.resolved_name()?;
        let dir = self.body.dir().clone();
        if let Some((cached_dir, cached_name, note)) = &self.note
            && *cached_dir == dir
            && *cached_name == name
        {
            return note.clone();
        }
        let note = probe_overwrite(&dir, &name, dirs);
        self.note = Some((dir, name.clone(), note.clone()));
        note
    }
}

/// The `lstat` behind [`FilePicker::cached_note`]: one `stat` through
/// [`DirService::source`]'s handle — the crate still opens no file of its own (io guard). A
/// refusal (a folder that cannot be read) is answered "no note", which is the honest default:
/// the panel does not claim a collision it cannot see.
#[must_use]
fn probe_overwrite(dir: &FsPath, name: &str, dirs: &Arc<DirService>) -> Option<String> {
    let path = dir.join(name).ok()?;
    let abs = path.host_abs()?;
    // `FsSource::lstat` takes a bare `&Path` (it is the trait's `entry.Info()` shape), which is
    // why the path is converted rather than handed over.
    dirs.source()
        .lstat(abs.as_path())
        .ok()
        .map(|_| format!("{name} already exists — saving replaces it"))
}

/// The picker's <kbd>Escape</kbd> door.
///
/// <kbd>Escape</kbd> is read with [`consume_key`], which **deletes** the event (`keymap.rs`), so the
/// first reader answers and every later one sees nothing. The picker is the topmost card, so it must be
/// the first reader — otherwise the card underneath would close on a key meant for the one above it.
/// The same first-refusal recipe [`super::quick_find`] uses for its row menu.
///
/// While the address field is open the key is still the picker's to take — and it must be *taken*:
/// a card underneath (`action_editor`'s unconditional `consume_key(Escape)`) would otherwise eat
/// the still-live event and cost the user the draft under a half-typed path. The picker answers it
/// itself, with [`FileBrowser::cancel_address`] — the field's own cancel, the same close path
/// [`crate::panels::breadcrumb`] takes.
///
/// Returns `true` when the picker was up *and* took the key; the caller then drops its own
/// <kbd>Escape</kbd> branch. **The SHELL calls this once, before [`Dialogs::show`](super::Dialogs::show)
/// (`ZenApp::ui`); do not call it from a card** — a second reader would see the event gone, and if a
/// card called it before reading the key for itself, the key would be consumed twice over and the
/// card would close in the very frame the picker dismissed.
pub fn escape_first(picker: &mut Option<FilePicker>, ui: &mut Ui) -> bool {
    let Some(open) = picker.as_mut() else {
        return false;
    };
    if !consume_key(ui, Key::Escape) {
        return false;
    }
    if open.body().editing_address() {
        // The field's cancel, taken *here* (see the doc): forget the buffer, back to chips, the
        // card stays up.
        open.body_mut().cancel_address();
        return true;
    }
    *picker = None;
    true
}

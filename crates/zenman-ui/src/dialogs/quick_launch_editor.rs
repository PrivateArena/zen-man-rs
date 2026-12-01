//! The Quick Launch editor card (`docs/quick-launch-plan.md` §5).
//!
//! # What the card is for
//!
//! A Quick Launch row answers three questions: *what is it called*, *what runs*, and — optionally —
//! *what does it look like in the drawer*. The card asks each with one text box, and the two boxes
//! that name a file on disk offer the shell's own picker (`Browse…`) so nobody has to type a path
//! they can point at. Everything else about it is the action editor's idiom, shrunk: the same
//! [`modal_frame`], the same recessed [`QuickLaunchEditor::validate`]-gated Save, the same
//! [`crate::dialogs::close_button`], and the same rule that **a card which saves does not close on
//! Save** — Save is a [`QuickLaunchRequest`] answered by [`drain`], and the only doors out are
//! <kbd>Escape</kbd>, Cancel and the ✕.
//!
//! # What the card is *not*
//!
//! Not the drawer, and not the engine. It draws no row and runs no program: it writes a
//! [`QuickLaunch`] draft, hands it to [`drain`], and the shell does the
//! [`Session::add_quick_launch`](zenman_core::session::Session::add_quick_launch) /
//! [`Session::update_quick_launch`](zenman_core::session::Session::update_quick_launch) after the
//! draw. That is the crate's one rule for dialogs (plan §4.1), and it is what lets the row index the
//! card edits — [`QuickLaunchEditor::at`] — be the shell's answer rather than a guess: the engine
//! mints the index on the first Save and the card adopts it, so a second Save updates the row it
//! just created instead of appending a copy of it.
//!
//! # Validation
//!
//! [`QuickLaunchEditor::validate`] refuses a blank name or path *after trimming*, and
//! [`ZenApp::save_quick_launch`](crate::app::ZenApp::save_quick_launch) trims before handing the
//! draft to the engine — [`ZenConfig::validate`](zenman_core::store::config::ZenConfig::validate)
//! refuses a *blank* one too, so even a hand-edited `config.json` cannot seed the drawer with a
//! row that has no visible text. A refusal the card can see is shown inline and disables Save;
//! one it cannot (a row the engine still would not keep) comes back as a toast and the card
//! stays open with its draft.

use egui::{
    Align, Align2, Area, CornerRadius, Frame, Id, Key, Layout, Margin, Order, Response, RichText,
    Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2, vec2,
};

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{PaneSlot, QuickLaunch};

use crate::app::ZenApp;
use crate::dialogs::confirm::modal_frame;
use crate::dialogs::{Answer, Choice, Dialog, DialogKind};
use crate::icons;
use crate::keymap::consume_key;
use crate::theme::Tokens;
use crate::widgets::file_browser::PickerTarget;

// The card's own measurements. `Tokens` owns what more than one widget shares (row height, gaps,
// radii); these are the widths that exist only because of this card's layout, so they are named
// here — the geometry guard (`xtask ci`) refuses an unnamed point value anywhere in the shell.

/// The horizontal gap between a field and the `Browse…` button beside it (`Tokens::form_gap` is the
/// vertical one).
const ROW_GAP: f32 = 6.0;
/// A text box's inner padding.
const FIELD_PAD_X: i8 = 10;
const FIELD_PAD_Y: i8 = 6;
/// The width a `Browse…` button is given, so the field beside it can be measured against what is
/// left of the card.
const BROWSE_W: f32 = 78.0;
/// The box the live glyph preview is drawn in, and the inset of the glyph inside it. The glyph is
/// the drawer's own size (`Tokens::drawer_icon_size`), because the preview promises *that* picture.
const PREVIEW_W: f32 = 34.0;
const PREVIEW_INSET: f32 = 8.0;

/// The field identities. Explicit, because the a11y id is the thing a test (or a screen reader)
/// calls the box by, and `Id::unique` in this fork hashes its source with fixed seeds — so the same
/// string is the same id in every frame.
const NAME_ID: &str = "zenman-quick-launch-name";
const PATH_ID: &str = "zenman-quick-launch-path";
const ICON_ID: &str = "zenman-quick-launch-icon";

/// What the card asked the shell to do, answered by [`drain`] after the draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickLaunchRequest {
    /// [`Session::add_quick_launch`](zenman_core::session::Session::add_quick_launch) when the card
    /// has no row yet, [`Session::update_quick_launch`](zenman_core::session::Session::update_quick_launch)
    /// when it has one — which is [`QuickLaunchEditor::at`]'s only job.
    Save(QuickLaunch),
    /// The Path `Browse…`: open the shell's picker over **any** file, because any file is a
    /// legitimate program (plan §6). The answer does not come back through this request — the pick
    /// is opened for [`PickOwner::QuickLaunchPath`](crate::app::PickOwner) and the shell writes the
    /// picked path into the open draft itself ([`crate::app::ZenApp::deliver_picks`]).
    BrowsePath,
    /// The Icon `Browse…`: open the shell's picker over an SVG/PNG ([`icons::ICON_EXTS`]). Like the
    /// path pick, and like the action editor's: the answer is the engine's stored icon name, and it
    /// arrives on a later frame than the click.
    BrowseIcon,
}

/// The frame-to-frame answers of the widgets. Its own type so a section can be handed two disjoint
/// fields of the card instead of the whole of it.
#[derive(Clone, Copy, Debug, Default)]
struct Focus {
    /// Until the first frame, the name field holds the keyboard — the one case where the caret
    /// belongs in a box before the user asks for it.
    fresh: bool,
    /// `true` while the shell's file picker is drawn over this card, which makes <kbd>Enter</kbd>
    /// the *picker*'s key ([`QuickLaunchEditor::set_keys_muted`]).
    muted: bool,
}

/// What the widgets decided that the shell must act on.
#[derive(Clone, Debug, Default)]
struct Out {
    closed: bool,
    requests: Vec<QuickLaunchRequest>,
}

/// The editor's state.
#[derive(Clone, Debug)]
pub struct QuickLaunchEditor {
    /// The pane the card was opened from, and the subject of its [`Answer`] (plan §4.1: the subject
    /// travels with the dialog, never with whatever pane is focused when a button is clicked).
    pub slot: PaneSlot,
    /// The stored row this card writes, or `None` while it is still a new one. [`drain`] fills it in
    /// from the index the engine assigned on the first Save.
    pub at: Option<usize>,
    /// The draft being written.
    pub draft: QuickLaunch,
    /// The stored copy this draft came from, for [`Self::dirty`].
    pub origin: QuickLaunch,
    /// The draft is in the stored list — the difference between *New quick launch* and *Edit quick
    /// launch*, and the gate on the state word in the title.
    pub saved: bool,
    /// Which box has the keyboard, and whose the decisive keys are this frame.
    focus: Focus,
    /// What the card has asked for and [`drain`] has not answered yet.
    requests: Vec<QuickLaunchRequest>,
}

impl QuickLaunchEditor {
    /// Edit the stored row at `at`, or draft a new one when `at` is `None`. The index is the
    /// shell's to give and the engine's to mint on the first Save — which is what makes Save-then-
    /// Save update one row instead of appending a second copy of it.
    #[must_use]
    pub fn new(slot: PaneSlot, at: Option<usize>, draft: QuickLaunch) -> Self {
        let saved = at.is_some();
        let origin = if saved {
            draft.clone()
        } else {
            QuickLaunch::default()
        };
        let focus = Focus {
            fresh: draft.name.trim().is_empty(),
            ..Default::default()
        };
        Self {
            slot,
            at,
            draft,
            origin,
            saved,
            focus,
            requests: Vec::new(),
        }
    }

    /// The draft's own words, read the way the drawer will read them: a row needs a name to draw
    /// and a path to run, and a field of spaces has neither. The blank test is the one
    /// [`Self::stored_form`] makes, so the card cannot say a draft is good and the engine refuse it.
    #[must_use]
    pub fn validate(&self) -> Vec<&'static str> {
        let stored = self.stored_form();
        let mut out = Vec::new();
        if stored.name.is_empty() {
            out.push("a name is required");
        }
        if stored.path.is_empty() {
            out.push("the program to run is required");
        }
        out
    }

    /// `true` when a Save would write something the store does not already hold.
    ///
    /// The comparison is against the draft *as the shell would store it* (trimmed, because
    /// [`ZenApp::save_quick_launch`](crate::app::ZenApp::save_quick_launch) trims on the way in), so
    /// a box padded with the spaces the user typed does not keep a saved row reading as unsaved work.
    #[must_use]
    pub fn dirty(&self) -> bool {
        let stored = self.stored_form();
        if self.saved {
            stored != self.origin
        } else {
            stored != QuickLaunch::default()
        }
    }

    /// The draft as a successful Save would leave it in the config: the two fields the engine
    /// refuses to keep blank, trimmed of the padding nobody meant to store.
    #[must_use]
    pub fn stored_form(&self) -> QuickLaunch {
        QuickLaunch {
            name: self.draft.name.trim().to_string(),
            path: self.draft.path.trim().to_string(),
            icon: self.draft.icon.clone(),
        }
    }

    /// Stand down from <kbd>Enter</kbd> while the shell's file picker is up over the card.
    ///
    /// The picker is drawn *after* the dialog and owns the pointer and the keys while it is up
    /// (`escape_first` is <kbd>Escape</kbd>'s half of the same rule). Without this the card's
    /// unconditional <kbd>Enter</kbd> read would eat the keystroke meant for the picker's address
    /// bar — and <kbd>Enter</kbd> *saves*, so typing a path would quietly write a Quick Launch row
    /// underneath. <kbd>Escape</kbd> needs no muting: `consume_key` already deleted the event before
    /// this card could read it.
    pub(crate) fn set_keys_muted(&mut self, muted: bool) {
        self.focus.muted = muted;
    }

    /// Draw it.
    pub fn show(&mut self, ui: &mut Ui, tokens: &Tokens) -> Option<Answer> {
        let errors = self.validate();
        // Both decisive keys are read *before* any box is allocated: a focused `TextEdit` swallows
        // them in this fork, and the card is the only thing that may answer them — unless the
        // picker is up over it, in which case <kbd>Enter</kbd> is that card's to take.
        let escape = consume_key(ui, Key::Escape);
        let enter = !self.focus.muted && consume_key(ui, Key::Enter);
        let width = tokens.dialog_width;
        let mut out = Out {
            requests: std::mem::take(&mut self.requests),
            ..Default::default()
        };
        Area::new(Id::unique("zenman-quick-launch-editor"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(Order::Foreground)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                modal_frame(tokens, ui, width, |ui| {
                    // Every label wants the boxes under it, but each still needs a gap beside it.
                    ui.spacing_mut().item_spacing = vec2(ROW_GAP, tokens.form_gap);
                    title(ui, tokens, self, &mut out);
                    fields(ui, tokens, self, width, &mut out);
                    footer(ui, tokens, self, &errors, &mut out);
                });
            });
        self.requests = out.requests;
        if enter && errors.is_empty() {
            self.requests
                .push(QuickLaunchRequest::Save(self.draft.clone()));
        }
        if escape || out.closed {
            // Dismissal is the only answer the card gives: a row, a pick and a save are all
            // requests the shell answers without closing anything (module docs).
            return Some(Answer::Button {
                kind: DialogKind::QuickLaunch { slot: self.slot },
                choice: Choice::Cancel,
            });
        }
        None
    }
}

// ----------------------------------------------------------------------- the sections

/// One small uppercase line naming the box under it.
fn heading(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .color(tokens.text_muted)
            .size(tokens.font_size - 1.0)
            .strong(),
    );
}

/// What the card is, and whether it still holds work — the question a card that refuses to close on
/// Save has to keep answering, which is why the state word is on screen always and not only after
/// a click.
fn title(ui: &mut Ui, tokens: &Tokens, card: &QuickLaunchEditor, out: &mut Out) {
    let (said, colour) = if !card.saved {
        ("not saved yet", tokens.warning)
    } else if card.dirty() {
        ("unsaved changes", tokens.warning)
    } else {
        ("saved", tokens.success)
    };
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(if card.saved {
                "Edit quick launch"
            } else {
                "New quick launch"
            })
            .color(tokens.text_main)
            .strong(),
        );
        ui.label(
            RichText::new(said)
                .color(colour)
                .size(tokens.font_size - 1.0),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if crate::dialogs::close_button(ui, tokens) {
                out.closed = true;
            }
        });
    });
    ui.label(
        RichText::new("A program the left drawer runs with one click.")
            .color(tokens.text_muted)
            .size(tokens.font_size - 1.0),
    );
}

/// The three boxes, each with the button the plan gives it.
fn fields(ui: &mut Ui, tokens: &Tokens, card: &mut QuickLaunchEditor, width: f32, out: &mut Out) {
    let mut browse_path = false;
    let mut browse_icon = false;
    heading(ui, tokens, "Name");
    let name = text_box(
        ui,
        tokens,
        NAME_ID,
        &mut card.draft.name,
        "Terminal",
        vec2(width, tokens.menu_item_height),
    );
    if std::mem::take(&mut card.focus.fresh) {
        name.request_focus();
    }
    name.on_hover_text("What the drawer's row says, and what this card is about.");
    heading(ui, tokens, "Path");
    ui.horizontal(|ui| {
        let box_w = ui.available_width() - BROWSE_W - tokens.dialog_gap;
        let path = text_box(
            ui,
            tokens,
            PATH_ID,
            &mut card.draft.path,
            "/usr/bin/xterm",
            vec2(box_w, tokens.menu_item_height),
        );
        path.on_hover_text(
            "The program to run, by absolute path. A `.desktop` file works too: the shell falls \
             back to the desktop opener for anything it cannot exec itself.",
        );
        if browse_button(ui, tokens, "Pick the program off the disk.").clicked() {
            browse_path = true;
        }
    });
    heading(ui, tokens, "Icon");
    ui.horizontal(|ui| {
        let box_w = ui.available_width() - BROWSE_W - PREVIEW_W - tokens.dialog_gap * 2.0;
        let icon = text_box(
            ui,
            tokens,
            ICON_ID,
            &mut card.draft.icon,
            "optional — a stored icon",
            vec2(box_w, tokens.menu_item_height),
        );
        icon.on_hover_text(
            "The name of an icon of yours, copied into the app's own icons folder when you pick \
             it. Empty draws the drawer's default glyph.",
        );
        if browse_button(ui, tokens, "Pick an SVG or PNG of your own.").clicked() {
            browse_icon = true;
        }
        glyph_preview(ui, tokens, &card.draft);
    });
    if browse_path {
        // Collected, not acted on: there is nothing to write until the shell has answered, the
        // picker is a card of the shell's own that has to be drawn *after* this one (a dialog may
        // not touch the engine, and `Dialogs` holds exactly one card — plan §4.1 and
        // `dialogs::file_picker`'s module doc). [`drain`] opens it once this draw is over.
        out.requests.push(QuickLaunchRequest::BrowsePath);
    }
    if browse_icon {
        // The same reason, and the same card: the stored name does not exist until the engine has
        // copied the file and named the copy.
        out.requests.push(QuickLaunchRequest::BrowseIcon);
    }
}

/// A recessed text box: the field fill, a hairline, an accent edge while it has the keyboard — the
/// action editor's, for the same reason (`TextEdit`'s own frame is the framework default).
fn text_box(
    ui: &mut Ui,
    tokens: &Tokens,
    key: &str,
    text: &mut String,
    hint: &str,
    size: Vec2,
) -> Response {
    let id = Id::unique(key);
    let focused = ui.memory(|mem| mem.has_focus(id));
    let out = TextEdit::singleline(text)
        .id(id)
        .hint_text(hint)
        .font(tokens.font())
        .desired_width(size.x)
        .min_size(size)
        .frame(
            Frame::new()
                .fill(if focused {
                    tokens.bg_main
                } else {
                    tokens.bg_sidebar
                })
                .stroke(if focused {
                    Stroke::new(1.0, tokens.accent)
                } else {
                    tokens.hairline()
                })
                .corner_radius(CornerRadius::same(tokens.menu_corner_radius))
                .inner_margin(Margin::symmetric(FIELD_PAD_X, FIELD_PAD_Y)),
        )
        .show(ui);
    (*out.response).clone()
}

/// The `Browse…` beside a field. Both of them answer with the same label on purpose — the plan
/// names them alike — and the field they belong to is the one they sit next to.
fn browse_button(ui: &mut Ui, tokens: &Tokens, tip: &str) -> Response {
    ui.add_sized(
        vec2(BROWSE_W, tokens.menu_item_height),
        egui::Button::new(
            RichText::new("Browse…")
                .color(tokens.text_main)
                .size(tokens.font_size),
        ),
    )
    .on_hover_text(tip)
}

/// The glyph the drawer will paint for this entry, drawn here as it will be drawn there: the same
/// [`icons::glyph_for_quick_launch`], the same [`icons::paint_glyph`], the same
/// [`Tokens::drawer_icon_size`]. A preview that guessed would be worse than none.
fn glyph_preview(ui: &mut Ui, tokens: &Tokens, draft: &QuickLaunch) {
    let shown = icons::glyph_for_quick_launch(draft);
    let side = tokens.drawer_icon_size;
    let (rect, response) =
        ui.allocate_exact_size(vec2(PREVIEW_W, tokens.menu_item_height), Sense::hover());
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(tokens.menu_corner_radius);
        ui.painter().rect_filled(rect, radius, tokens.bg_sidebar);
        ui.painter()
            .rect_stroke(rect, radius, tokens.hairline(), StrokeKind::Inside);
        icons::paint_glyph(
            ui,
            egui::Rect::from_center_size(
                egui::pos2(rect.min.x + PREVIEW_INSET + side / 2.0, rect.center().y),
                Vec2::splat(side),
            ),
            &shown,
            side,
            tokens.text_main,
        );
    }
    response
        .clone()
        .on_hover_text(format!(
            "How the drawer will draw this row: {}",
            shown.label()
        ))
        .widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::Role::Image);
            info.label = Some(shown.label().to_string());
            info
        });
}

/// The errors and the two verbs.
fn footer(
    ui: &mut Ui,
    tokens: &Tokens,
    card: &QuickLaunchEditor,
    errors: &[&'static str],
    out: &mut Out,
) {
    for error in errors {
        let line = (*error).to_string();
        ui.label(
            RichText::new(line)
                .color(tokens.danger)
                .size(tokens.font_size - 1.0),
        );
    }
    ui.horizontal(|ui| {
        let save = ui.add_enabled(errors.is_empty(), egui::Button::new(RichText::new("Save")));
        if save.clicked() {
            out.requests
                .push(QuickLaunchRequest::Save(card.draft.clone()));
        }
        if !errors.is_empty() {
            save.on_hover_text("fix what is written above first");
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .button(RichText::new("Cancel"))
                .on_hover_text("close without saving")
                .clicked()
            {
                // The card's own closing: the shell only ever sees the resulting [`Answer`].
                out.closed = true;
            }
            ui.label(
                RichText::new("Enter saves · Esc closes")
                    .color(tokens.text_muted)
                    .size(tokens.font_size - 2.0),
            );
        });
    });
}

/// Answer the card's non-closing requests, and keep it pointed at the row it just created. The same
/// shape as [`super::action_editor::drain`]: a card that saves must not close on Save, so it *asks*
/// instead of answering, and the shell acts after the draw — a dialog never touches the engine
/// itself.
pub fn drain(app: &mut ZenApp, ctx: &egui::Context) {
    let Some(mut dialog) = app.dialogs.take() else {
        return;
    };
    let (mut at, path, origin, requests) = match &mut dialog {
        Dialog::QuickLaunchEditor(card) => (
            card.at,
            card.draft.path.clone(),
            card.origin.clone(),
            std::mem::take(&mut card.requests),
        ),
        _ => {
            app.dialogs.put(dialog);
            return;
        }
    };
    app.dialogs.put(dialog);
    let mut acted = false;
    for request in requests {
        match request {
            QuickLaunchRequest::Save(draft) => {
                // `origin` is the row the card was opened with, as it was last stored: the shell
                // refuses the write when the row at `at` is no longer that one, because the
                // drawer answers clicks under this card and its `×` can move the rows out from
                // under the card's index (`ZenApp::save_quick_launch`'s doc names the defect).
                if let Some((written, stored)) = app.save_quick_launch(at, draft, &origin) {
                    // The engine answered with the index it wrote — the row it appended for a
                    // create, the card's own for an update. Re-deriving it from the list's length
                    // would be a guess about a writer that has not happened yet; adopting the
                    // answer means the next Save updates this row instead of appending a copy.
                    at = Some(written);
                    if let Some(Dialog::QuickLaunchEditor(card)) = app.dialogs.active_mut() {
                        card.at = at;
                        card.origin = stored;
                        card.saved = true;
                    }
                    acted = true;
                }
            }
            QuickLaunchRequest::BrowsePath => {
                // Any file is a legitimate program, so the pick carries no extension filter
                // (plan §6); it opens beside the path already in the box when there is one to read.
                let initial = AbsPath::from_path(&path)
                    .ok()
                    .and_then(|p| p.parent())
                    .map(FsPath::from_abs);
                app.open_file_picker(
                    Some(crate::app::PickOwner::QuickLaunchPath),
                    PickerTarget::Files { exts: &[] },
                    initial,
                );
                acted = true;
            }
            QuickLaunchRequest::BrowseIcon => {
                // The same card, aimed at the two formats the icon store sniffs, and no initial
                // directory: the picker opens over the pane behind the card, where a user's own
                // images most likely are (the action editor's rule, by the same argument).
                app.open_file_picker(
                    Some(crate::app::PickOwner::QuickLaunchIcon),
                    PickerTarget::Files {
                        exts: icons::ICON_EXTS,
                    },
                    None,
                );
                acted = true;
            }
        }
    }
    if acted {
        ctx.request_repaint();
    }
}

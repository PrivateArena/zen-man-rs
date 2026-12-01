//! The custom-action editor (plan §5.8 `dialogs/action_editor.rs`, §7 row 14).
//!
//! # What the card is for
//!
//! A custom action answers three questions, and the first port of this dialog made the user answer
//! all three *in the storage format*: `role: files|dirs` and `patterns: *.jpg,*.png` are what Go kept
//! in `config.json`, not what anybody should have to type. The card asks each question with the
//! control that fits it, and shows the answer the way the menu will see it:
//!
//! * **what is it called** — a name box, and an icon: one of the shell's own glyphs from the popup's
//!   grid, or a picture of the user's own off the disk (`Browse…`, which copies it into the engine's
//!   icon store and keeps the stored name). The pick draws the real glyph and
//!   [`crate::menus::custom_specs`] paints that same glyph in the context menu, so the picker is its
//!   own preview;
//! * **where does it appear** — one toggle per context a pane has (a file, a folder, the empty area),
//!   written back into Go's `role` string by [`role_string`], and a wildcard box for the names whose
//!   **From selection** button fills in the extensions the user is looking at;
//! * **what does it run** — a command line and seven token chips. One click inserts the token at the
//!   caret; one hover says what it means *and* what it expands to for the rows selected right now
//!   ([`token_expansion`] is the expander's own answer, already quoted, so a tooltip cannot drift
//!   from the preview under it).
//!
//! Under the form, two live panels: the substituted command line, and one verdict per selected row —
//! shows here, or why not ("not a picked context", "name does not match"). Both run through
//! [`for_context`] / [`matches`], the context menu's own predicates, so the card cannot promise an
//! item the menu will not draw.
//!
//! # The card survives a save
//!
//! Go's editor was two modals — a list, then a form — and the split existed because closing the form
//! was the only way to run what it had just saved. This is one card that stays open: Save, Test run,
//! Move and Delete are [`ActionRequest`]s answered by [`drain`] — the Search Manager's idiom for the
//! same problem — and the only thing that closes it is Cancel or <kbd>Escape</kbd>. Since the backdrop
//! takes no clicks the pane behind the card is still a live listing, so [`drain`] re-reads the
//! selection every frame: click another file and the preview and the verdicts follow.
//!
//! # Test run, and why it is gated
//!
//! A test run goes through `Session::exec_action`, i.e. it **spawns**. Three gates, in this order:
//!
//! 1. the action must already be **saved** — `exec_action` looks the id up in the persisted config,
//!    so a draft cannot be run at all (and an unsaved draft has no id to answer for);
//! 2. the target must be **inside the pane's own directory** — the check is on the resolved paths,
//!    not on the template, because the template's substitutions are exactly what can escape;
//! 3. the output goes to a toast, capped by core (`limits.exec_output_cap`).
//!
//! The integration test for this dialog runs against a **recorder `Env`** that implements
//! `platform::Env` by delegating to `platform::stub::Unsupported` and *recording* the
//! `ExecRequest`: nothing is spawned, and the assertion is on the argv (14a's proof, reused).
//!
//! # Validation
//!
//! Go validated nothing until the request reached the server. Here Save is blocked by
//! [`ActionEditor::validate`]: an empty name or command, a `role` with no known word in it — which is
//! what the toggles write when the user switches all three contexts off (see
//! [`zenman_core::services::actions::ROLE_NONE`]) — and an empty or whitespace-bearing glob entry in
//! `patterns` (Go split on `,` and compiled each piece, so `"a,,b"` produced an empty pattern that
//! matched nothing and taught the user nothing).

use egui::{
    Align, Align2, Area, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Order, Rect,
    Response, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2, pos2,
    text::{CCursor, CCursorRange},
    vec2,
    widgets::text_edit::TextEditState,
};

use zenman_core::path::AbsPath;
use zenman_core::services::actions::{
    ActionContext, Role, describe_roles, for_context, matches, role_matches, role_string, roles,
    substitute, suggest_patterns, token_docs, token_expansion,
};
use zenman_core::session::{ActionExec, Receipt};
use zenman_core::store::config::{CustomAction, PaneSlot};

use crate::app::ZenApp;
use crate::dialogs::confirm::modal_frame;
use crate::dialogs::{Answer, Dialog, DialogKind};
use crate::icons;
use crate::keymap::consume_key;
use crate::theme::Tokens;
use crate::widgets::toast;

// The card's own measurements. `Tokens` owns what more than one widget shares (row height, gaps,
// radii); these are the widths and heights that exist only because of this card's layout, so they
// are named here — the geometry guard (`xtask ci`) refuses an unnamed point value anywhere in the
// shell, and a magic number in a row of them is how a layout stops being reviewable.

/// The horizontal gap between the labels of one row (`Tokens::form_gap` is the vertical one).
const ROW_GAP: f32 = 6.0;
/// A text box's inner padding, and the height of the toggle and chip rows above a field's own.
const FIELD_PAD_X: i8 = 10;
const FIELD_PAD_Y: i8 = 6;
const TOGGLE_RAISE: f32 = 4.0;
const CHIP_SINK: f32 = 4.0;
/// The icon column beside the name field (a share of the card, so a narrow card cannot be all
/// chrome), and the inset of the glyph inside it.
const ICON_COL: f32 = 200.0;
const ICON_SHARE: f32 = 0.34;
const ICON_INSET: f32 = 10.0;
/// The picker's popup width and the side of one glyph's cell inside it.
const PICKER_W: f32 = 310.0;
const PICKER_CELL: f32 = 28.0;
/// The image files the Icon popup's `Browse…` will take — the formats
/// [`zenman_core::services::icons::install`] sniffs, spelled once because the target `drain` opens
/// the picker with and the snapshot scene that draws that card both name them.
pub const ICON_EXTS: &[&str] = &["svg", "png"];
/// A context toggle's width, and the room the two pattern buttons keep at the field's right.
const TOGGLE_W: f32 = 116.0;
const PATTERN_BUTTONS: f32 = 190.0;
/// The live panels' reserved band, and the height of the small caps line above each box.
const PROOF_BAND: f32 = 112.0;
const PROOF_HEAD: f32 = 18.0;
/// A live panel's inner padding, and the room its scroll bar takes from the content.
const PANEL_PAD: i8 = 8;
const SCROLL_ALLOW: f32 = 16.0;

/// The one answer the card gives on its own: its dismissal. Everything else is an
/// [`ActionRequest`], which [`drain`] runs without closing the card (module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionOutcome {
    /// <kbd>Escape</kbd> or Cancel.
    Closed,
}

/// What the card asked the shell to do, answered by [`drain`] after the draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionRequest {
    /// `action_create` / `action_update` with this draft.
    Save(CustomAction),
    /// Run the **stored** action on the live context.
    TestRun(CustomAction),
    /// One step through the stored order, which is the menu's order.
    Move {
        /// The stored id.
        id: String,
        /// `true` = earlier in the menu.
        up: bool,
    },
    /// Remove it. The card closes afterwards: there is nothing left to edit.
    Delete(String),
    /// The Icon popup's `Browse…`: ask the shell to open the file picker over an SVG/PNG
    /// ([`ICON_EXTS`]). The answer does **not** come back through this request — the pick is opened
    /// for [`PickOwner::ActionIcon`](crate::app::PickOwner), and the shell copies the file into the
    /// engine's icon store and writes the stored name into the open draft itself
    /// (`ZenApp::deliver_picks`). Asking for the pick is the only thing this does: the draft is
    /// untouched, and the card stays up.
    BrowseIcon,
}

/// One selected row, with the one fact a path does not carry. [`ActionContext`] keeps a single
/// file/folder bit for the whole selection — Go's, and right for the *menu*, whose filter reads the
/// clicked row alone. Per-row verdicts need the per-row bit, which only the listing has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowProbe {
    /// The row's path.
    pub path: AbsPath,
    /// What the listing says it is.
    pub is_dir: bool,
}

/// Why a row does or does not get the menu item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The action appears on this row.
    Shows,
    /// The row's kind is not one of the contexts the action is for.
    WrongKind,
    /// The kind is right; the name is not.
    WrongName,
}

impl Verdict {
    /// The reason, for the verdict column.
    #[must_use]
    pub const fn why(self) -> &'static str {
        match self {
            Self::Shows => "shows here",
            Self::WrongKind => "not a picked context",
            Self::WrongName => "name does not match",
        }
    }
}

/// The frame-to-frame answers of the widgets. Its own type so a section can be handed two disjoint
/// fields of the editor instead of the whole of it.
#[derive(Clone, Debug, Default)]
struct Focus {
    /// Until the first frame, the name field holds the keyboard.
    fresh: bool,
    /// The command field's caret range, in characters, as of the frame it was last drawn.
    caret: Option<(usize, usize)>,
    /// A caret position to install in the command field, next frame (after a chip insert).
    restore: Option<usize>,
    /// The token the pointer is on, for the sentence under the chips.
    hover: Option<&'static str>,
}

/// What the sections decided that the shell must act on.
#[derive(Clone, Debug, Default)]
struct Out {
    closed: bool,
    requests: Vec<ActionRequest>,
}

/// The field identities. Explicit, because the token chips have to know the command field's caret,
/// and a caret can only be read from — or written back to — a widget whose id is not the layout's.
const NAME_ID: &str = "zenman-action-name";
const PATTERNS_ID: &str = "zenman-action-patterns";
const COMMAND_ID: &str = "zenman-action-command";

/// The editor's state.
#[derive(Clone, Debug)]
pub struct ActionEditor {
    /// The draft being written. Its `id` is always set — [`ZenApp::open_action_editor`] gives a new
    /// action one up front, which is what makes Save-then-Save update the same row instead of
    /// appending a second one.
    pub draft: CustomAction,
    /// The context the preview and the verdicts run against. Live: [`drain`] re-reads it.
    pub context: ActionContext,
    /// The slot the dialog belongs to (the context's home, and where a test run is aimed).
    pub slot: PaneSlot,
    /// Validation failures, recomputed every frame (they are cheap, and stale errors are worse).
    pub errors: Vec<String>,
    /// The rows of the selection, each with what it is. Empty when the caller had only paths.
    pub rows: Vec<RowProbe>,
    /// The stored ids, in menu order: where this action sits, and whether it can move.
    pub order: Vec<String>,
    /// The stored copy this draft came from, for [`Self::dirty`].
    pub origin: CustomAction,
    /// The draft is in the stored list — the gate on Test run, Delete and Move.
    pub saved: bool,
    /// Which box has the keyboard, and where its caret is.
    focus: Focus,
    /// Delete's second click. Any other verb clears it.
    armed: bool,
    /// `true` while the shell's file picker is drawn over this card, which makes <kbd>Enter</kbd>
    /// the card on top's key ([`ActionEditor::set_keys_muted`]).
    keys_muted: bool,
    /// What the card has asked for and [`drain`] has not answered yet.
    requests: Vec<ActionRequest>,
}

impl ActionEditor {
    /// Edit an existing action, or draft a new one aimed at `slot`'s selection. A draft that carries
    /// an id is read as a stored one, which is why a *new* draft reaches here without one: the id is
    /// the engine's to mint ([`zenman_core::services::actions::insert`], Go's way).
    #[must_use]
    pub fn new(slot: PaneSlot, draft: CustomAction, context: ActionContext) -> Self {
        let saved = !draft.id.is_empty();
        let origin = if saved {
            draft.clone()
        } else {
            CustomAction::default()
        };
        let focus = Focus {
            // A blank name is the one case where the keyboard belongs in a box before the user asks
            // for it. On an edit they came to change one thing, and a selected name is in the way.
            fresh: draft.name.trim().is_empty(),
            ..Default::default()
        };
        Self {
            draft,
            context,
            slot,
            errors: Vec::new(),
            rows: Vec::new(),
            order: Vec::new(),
            origin,
            saved,
            focus,
            armed: false,
            keys_muted: false,
            requests: Vec::new(),
        }
    }

    /// Add the per-row facts the pane's listing has (see [`RowProbe`]).
    #[must_use]
    pub fn with_rows(mut self, rows: Vec<RowProbe>) -> Self {
        self.rows = rows;
        self
    }

    /// The draft's own words, with Go's rules: name, command, role, and every pattern non-empty.
    pub fn validate(&mut self) {
        self.errors.clear();
        if self.draft.name.trim().is_empty() {
            self.errors.push("a menu name is required".to_string());
        }
        if self.draft.command.trim().is_empty() {
            self.errors.push("a command line is required".to_string());
        }
        if roles(&self.draft).is_empty() {
            self.errors
                .push("pick at least one of files / folders / background".to_string());
        }
        if self.draft.patterns.contains(",,")
            || self
                .draft
                .patterns
                .split(',')
                .any(|p| !p.trim().is_empty() && p.trim() != p)
        {
            self.errors
                .push("each pattern must be a non-empty glob without spaces".to_string());
        }
    }

    /// Which of the current selection the draft matches (the plan's "applicability preview").
    #[must_use]
    pub fn matched(&self) -> usize {
        for_context(std::slice::from_ref(&self.draft), &self.context).len()
    }

    /// Per-row applicability: Go tests the *whole* context at once, so a selection of one directory
    /// and one file with `role: files` still shows the action; the count of matching *rows* is the
    /// port's own, and it is what the dialog prints.
    #[must_use]
    pub fn matching_rows(&self) -> usize {
        self.verdicts()
            .iter()
            .filter(|(_, verdict)| *verdict == Verdict::Shows)
            .count()
    }

    /// One answer per selected row — or, with no listing to ask, one per path the context carries,
    /// judged with the context's single file/folder bit.
    #[must_use]
    pub fn verdicts(&self) -> Vec<(String, Verdict)> {
        self.probed()
            .iter()
            .map(|row| {
                let one = ActionContext::rows(
                    self.context.dir.clone(),
                    vec![row.path.clone()],
                    row.is_dir,
                );
                (self.name_of(row), verdict(&self.draft, &one))
            })
            .collect()
    }

    /// The rows to judge: the listing's when the caller supplied them, the context's paths otherwise.
    fn probed(&self) -> Vec<RowProbe> {
        if !self.rows.is_empty() {
            return self.rows.clone();
        }
        self.context
            .files()
            .iter()
            .filter_map(|p| AbsPath::from_path(p).ok())
            .map(|path| RowProbe {
                path,
                is_dir: self.context.target_is_dir,
            })
            .collect()
    }

    /// A row's display name: the file name, or the whole path when there is none (a root).
    fn name_of(&self, row: &RowProbe) -> String {
        row.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| row.path.to_string_lossy())
    }

    /// `true` when the toggles include `role`.
    #[must_use]
    pub fn role_on(&self, role: Role) -> bool {
        roles(&self.draft).contains(&role)
    }

    /// Switch one context and rewrite `role` to match the three toggles.
    pub fn set_role(&mut self, role: Role, on: bool) {
        let mut bits = roles(&self.draft);
        if on {
            if !bits.contains(&role) {
                bits.push(role);
            }
        } else {
            bits.retain(|have| *have != role);
        }
        self.draft.role = role_string(&bits);
    }

    /// Add one glob to `patterns`, leaving the list legal (no empty entry, no double comma).
    pub fn add_pattern(&mut self, glob: &str) {
        let glob = glob.trim();
        if glob.is_empty()
            || self
                .draft
                .patterns
                .split(',')
                .any(|have| have.trim() == glob)
        {
            return;
        }
        let head = self.draft.patterns.trim().trim_end_matches(',').trim_end();
        // No space after the comma: [`ActionEditor::validate`] refuses a padded entry, because Go's
        // `split(',')` kept the space in the compiled pattern.
        self.draft.patterns = if head.is_empty() {
            glob.to_string()
        } else {
            format!("{head},{glob}")
        };
    }

    /// Add `*.jpg`, `*.md`, … for the given names to what is already listed — the click that replaces
    /// typing a glob. It *appends*, so selecting another file and clicking again widens the filter
    /// instead of starting over ([`Self::add_pattern`] is the step, and it is what keeps the list
    /// deduplicated); nothing is added when the names say nothing.
    pub fn patterns_from(&mut self, names: &[String]) {
        for glob in suggest_patterns(names) {
            self.add_pattern(&glob);
        }
    }

    /// Where this action sits in the menu, once the stored order is known.
    #[must_use]
    pub fn position(&self) -> Option<usize> {
        self.order.iter().position(|id| *id == self.draft.id)
    }

    /// `true` when the draft differs from what is stored (or, for a new one, from nothing).
    #[must_use]
    pub fn dirty(&self) -> bool {
        if self.saved {
            self.origin != self.draft
        } else {
            self.draft != CustomAction::default()
        }
    }

    /// Stand down from <kbd>Enter</kbd> while another surface is up over the card.
    ///
    /// The shell's file picker is drawn *after* the dialog and owns the pointer and the keys while
    /// it is up (`escape_first` is <kbd>Escape</kbd>'s half of the same rule). Without this the
    /// card's unconditional <kbd>Enter</kbd> read would eat the keystroke meant for the picker's
    /// address bar — and <kbd>Enter</kbd> *saves*, so typing a path would quietly write the action
    /// underneath. <kbd>Escape</kbd> needs no muting: `consume_key` already deleted the event before
    /// this card could read it.
    pub(crate) fn set_keys_muted(&mut self, muted: bool) {
        self.keys_muted = muted;
    }

    /// The names of the rows in view, for [`Self::patterns_from`].
    #[must_use]
    pub fn selected_names(&self) -> Vec<String> {
        self.probed().iter().map(|row| self.name_of(row)).collect()
    }

    /// Where the next [`Self::insert_token`] lands, in characters. The field decides this for real;
    /// the setter exists for the caller that has the position from somewhere else (and for the test
    /// that cannot click inside a box).
    pub fn set_command_caret(&mut self, from: usize, to: usize) {
        self.focus.caret = Some((from, to));
    }

    /// Insert a token at the command caret — or at the end of the line, when nothing has put a caret
    /// there — replacing whatever is selected there.
    pub fn insert_token(&mut self, token: &str) {
        let len = self.draft.command.chars().count();
        let (a, b) = self.focus.caret.unwrap_or((len, len));
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        let (from, to) = (from.min(len), to.min(len));
        let at = from + token.chars().count();
        let range = char_range(&self.draft.command, from, to);
        self.draft.command.replace_range(range, token);
        self.focus.caret = Some((at, at));
        // The field's own state still points into the old text; the caret is installed next frame,
        // once the widget has laid out the new one.
        self.focus.restore = Some(at);
    }

    /// Draw it.
    pub fn show(&mut self, ui: &mut Ui, tokens: &Tokens) -> Option<Answer> {
        self.validate();
        // Both decisive keys are read *before* any box is allocated: a focused `TextEdit` swallows
        // them in this fork, and the card is the only thing that may answer them — unless a surface
        // of the shell is up over it, in which case <kbd>Enter</kbd> is that surface's to take
        // ([`ActionEditor::set_keys_muted`], and the short-circuit is the point: not read, not
        // deleted).
        let escape = consume_key(ui, Key::Escape);
        let enter = !self.keys_muted && consume_key(ui, Key::Enter);
        let width = tokens.dialog_width * 2.0;
        let preview = substitute(&self.draft.command, &self.context);
        let verdicts = self.verdicts();
        let names = self.selected_names();
        let mut out = Out {
            requests: std::mem::take(&mut self.requests),
            ..Default::default()
        };
        Area::new(Id::unique("zenman-action-editor"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(Order::Foreground)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                modal_frame(tokens, ui, width, |ui| {
                    // A horizontal row with zero spacing is how the headline ended up reading
                    // "New actionOpen a terminal here": the boxes want to hug each other vertically,
                    // but every label still needs a gap beside it.
                    ui.spacing_mut().item_spacing = vec2(ROW_GAP, tokens.form_gap);
                    title(ui, tokens, self, &mut out);
                    name_and_icon(
                        ui,
                        tokens,
                        &mut self.draft,
                        &mut self.focus,
                        width,
                        &mut out,
                    );
                    contexts(ui, tokens, &mut self.draft);
                    patterns(ui, tokens, &mut self.draft, &names);
                    command(ui, tokens, self, width);
                    proof(ui, tokens, &preview, &verdicts, width);
                    footer(ui, tokens, self, &mut out);
                });
            });
        self.requests = out.requests;
        if enter && self.errors.is_empty() && self.dirty() {
            self.requests.push(ActionRequest::Save(self.draft.clone()));
        }
        if out.closed || escape {
            return Some(Answer::Action {
                kind: DialogKind::ActionEditor { slot: self.slot },
                outcome: ActionOutcome::Closed,
            });
        }
        None
    }
}

/// The character range `[from,to)` as the byte range it covers.
fn char_range(text: &str, from: usize, to: usize) -> std::ops::Range<usize> {
    let byte = |at: usize| {
        text.char_indices()
            .nth(at)
            .map_or(text.len(), |(byte, _)| byte)
    };
    byte(from)..byte(to)
}

/// The one answer about one row: the contexts first, because a row whose kind is wrong never gets
/// as far as its name.
fn verdict(action: &CustomAction, one: &ActionContext) -> Verdict {
    if !role_matches(action, one) {
        Verdict::WrongKind
    } else if matches(action, one) {
        Verdict::Shows
    } else {
        Verdict::WrongName
    }
}

// ----------------------------------------------------------------------- the sections

/// One small uppercase line naming the box, or the group of boxes, under it.
fn heading(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .color(tokens.text_muted)
            .size(tokens.font_size - 1.0)
            .strong(),
    );
}

/// What the card is, and whether it still holds work — the question a card that refuses to close has
/// to keep answering, which is why the state word is on screen always and not only after a click.
fn title(ui: &mut Ui, tokens: &Tokens, editor: &ActionEditor, out: &mut Out) {
    let name = editor.draft.name.trim();
    let (said, colour) = if !editor.saved {
        ("not saved yet", tokens.warning)
    } else if editor.dirty() {
        ("unsaved changes", tokens.warning)
    } else {
        ("saved", tokens.success)
    };
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(if editor.saved {
                "Edit action"
            } else {
                "New action"
            })
            .color(tokens.text_main)
            .strong(),
        );
        if !name.is_empty() {
            let mut shown: String = name.chars().take(28).collect();
            if shown.chars().count() < name.chars().count() {
                shown.push('…');
            }
            ui.label(RichText::new(shown).color(tokens.text_main));
        }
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
        RichText::new(
            "A command the right-click menu offers. It runs on the selection, from the pane's folder.",
        )
        .color(tokens.text_muted)
        .size(tokens.font_size - 1.0),
    );
}

/// A recessed text box: the field fill, a hairline, an accent edge while it has the keyboard.
/// `TextEdit`'s own frame is the framework default, which is what made these read as unstyled.
fn text_box(
    ui: &mut Ui,
    tokens: &Tokens,
    key: &str,
    text: &mut String,
    hint: &str,
    size: Vec2,
) -> (Response, Option<(usize, usize)>) {
    let id = Id::unique(key);
    let focused = ui.memory(|mem| mem.has_focus(id));
    let out = TextEdit::singleline(text)
        .id(id)
        .hint_text(hint)
        .font(tokens.font())
        .desired_width(size.x)
        .min_size(vec2(size.x, size.y))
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
    let caret = out
        .cursor_range
        .map(|range| (range.primary.index.0, range.secondary.index.0));
    let response = (*out.response).clone();
    (response, caret)
}

fn name_and_icon(
    ui: &mut Ui,
    tokens: &Tokens,
    draft: &mut CustomAction,
    focus: &mut Focus,
    width: f32,
    out: &mut Out,
) {
    let icon_w = ICON_COL.min(width * ICON_SHARE);
    let gap = tokens.dialog_gap * 2.0;
    let name_w = width - icon_w - gap;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            heading(ui, tokens, "Name");
            let (response, _) = text_box(
                ui,
                tokens,
                NAME_ID,
                &mut draft.name,
                "Open in VS Code",
                vec2(name_w, tokens.menu_item_height),
            );
            if std::mem::take(&mut focus.fresh) {
                response.request_focus();
            }
            response.on_hover_text(
                "What the context menu says. Custom actions sit in their own group, above the \
                 shell's own rows.",
            );
        });
        ui.add_space(gap);
        ui.vertical(|ui| {
            heading(ui, tokens, "Icon");
            icon_picker(ui, tokens, draft, icon_w, out);
        });
    });
}

/// The icon box and its picker: the shell's own glyphs, a stored user icon (which is what the
/// preview paints when the draft names one — `.scratch/PLAN_file-picker.md` step 2), and the
/// `Browse…` row that asks the shell for a new one (step 4).
fn icon_picker(ui: &mut Ui, tokens: &Tokens, draft: &mut CustomAction, width: f32, out: &mut Out) {
    let shown = icons::glyph_for_action(draft);
    let named = draft.icon.trim().to_string();
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, tokens.menu_item_height), Sense::click());
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(tokens.menu_corner_radius);
        ui.painter().rect_filled(
            rect,
            radius,
            if response.hovered() {
                tokens.bg_hover
            } else {
                tokens.bg_sidebar
            },
        );
        ui.painter().rect_stroke(
            rect,
            radius,
            if response.hovered() {
                Stroke::new(1.0, tokens.accent)
            } else {
                tokens.hairline()
            },
            StrokeKind::Inside,
        );
        let side = tokens.row_icon_size;
        icons::paint_glyph(
            ui,
            Rect::from_center_size(
                pos2(rect.min.x + ICON_INSET + side / 2.0, rect.center().y),
                Vec2::splat(side),
            ),
            &shown,
            side,
            tokens.text_main,
        );
        ui.painter().text(
            pos2(rect.max.x - ICON_INSET, rect.center().y),
            Align2::RIGHT_CENTER,
            if named.is_empty() {
                "by type"
            } else {
                named.as_str()
            },
            FontId::proportional(tokens.font_size - 1.0),
            tokens.text_muted,
        );
    }
    // Both of these take the response, and the popup still needs it: the tip and the a11y node ride
    // on a clone, which is all they ever read.
    response
        .clone()
        .on_hover_text("The glyph the context menu draws beside this action's name.")
        .widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::Role::Button);
            info.label = Some(shown.label().to_string());
            info
        });
    let mut chosen: Option<Option<String>> = None;
    let mut browse = false;
    egui::Popup::menu(&response).width(PICKER_W).show(|ui| {
        ui.horizontal_wrapped(|ui| {
            for name in icons::ACTION_ICONS {
                let (spot, hit) = ui.allocate_exact_size(Vec2::splat(PICKER_CELL), Sense::click());
                let over = hit.hovered();
                // A user glyph's label carries its extension and is never an `ACTION_ICONS` entry,
                // so a stored pick lights up no cell — the grid offers registry names only.
                let on = shown.label() == *name;
                if ui.is_rect_visible(spot) {
                    let radius = CornerRadius::same(tokens.crumb_corner_radius);
                    if on {
                        ui.painter()
                            .rect_filled(spot, radius, tokens.selected_row_bg);
                    } else if over {
                        ui.painter().rect_filled(spot, radius, tokens.bg_hover);
                    }
                    icons::paint(
                        ui,
                        Rect::from_center_size(spot.center(), Vec2::splat(tokens.row_icon_size)),
                        name,
                        tokens.row_icon_size,
                        if over || on {
                            tokens.text_active
                        } else {
                            tokens.text_muted
                        },
                    );
                }
                hit.widget_info(|| {
                    let mut info = egui::WidgetInfo::new(egui::Role::Button);
                    info.label = Some((*name).to_string());
                    info
                });
                if hit.clicked() {
                    chosen = Some(Some((*name).to_string()));
                }
            }
        });
        ui.separator();
        if ui
            .button(
                RichText::new("Browse…")
                    .color(tokens.text_muted)
                    .size(tokens.font_size - 1.0),
            )
            .on_hover_text(
                "Pick an SVG or PNG of your own: the file is copied into the app's own icons \
                 folder, so the action keeps its glyph even when the picked file is gone. Nothing \
                 is saved until you press Save.",
            )
            .clicked()
        {
            // Collected, not acted on: the row must not write the draft (there is nothing to write
            // until the engine has copied the file and named the copy), and the popup has to close
            // before a card can be drawn over it.
            browse = true;
        }
        if ui
            .button(
                RichText::new("none — follow the context")
                    .color(tokens.text_muted)
                    .size(tokens.font_size - 1.0),
            )
            .on_hover_text(
                "No pick: a files action draws the file glyph, a folders one the folder, a \
                     background one the terminal.",
            )
            .clicked()
        {
            chosen = Some(None);
        }
    });
    if let Some(picked) = chosen {
        draft.icon = picked.unwrap_or_default();
    }
    if browse {
        // Asked for after the popup is closed and by the shell, never written into the draft here:
        // the name is the engine's answer, and it arrives on a later frame than this one.
        out.requests.push(ActionRequest::BrowseIcon);
    }
}

/// The three contexts a pane has, as three buttons. This is the whole of `role`.
fn contexts(ui: &mut Ui, tokens: &Tokens, draft: &mut CustomAction) {
    heading(ui, tokens, "Appears when I right-click");
    let mut flipped: Option<(Role, bool)> = None;
    ui.horizontal(|ui| {
        for (role, label, tip) in [
            (Role::Files, "a File", "On a row that is not a folder."),
            (
                Role::Dirs,
                "a Folder",
                "On a row that is a folder — the folder itself, not what is inside it.",
            ),
            (
                Role::Background,
                "the Empty area",
                "On the empty space of the listing, with nothing selected.",
            ),
        ] {
            let on = roles(draft).contains(&role);
            let response = ui.add_sized(
                vec2(TOGGLE_W, tokens.menu_item_height + TOGGLE_RAISE),
                // `frame(true)`, not `Button::selectable`: the framework hides the frame of an
                // unselected selectable, and a context that is switched off still has to look
                // switchable.
                egui::Button::new(RichText::new(label).color(if on {
                    tokens.text_active
                } else {
                    tokens.text_muted
                }))
                .selected(on)
                .frame(true),
            );
            if response.on_hover_text(tip).clicked() {
                flipped = Some((role, !on));
            }
        }
        let bits = roles(draft);
        ui.label(
            RichText::new(describe_roles(&bits))
                .color(if bits.is_empty() {
                    tokens.danger
                } else {
                    tokens.text_muted
                })
                .size(tokens.font_size - 1.0),
        );
    });
    if let Some((role, on)) = flipped {
        // Collected and applied after the row: `roles` is the parser, so re-reading it per click
        // would let the second toggle answer to the first.
        let mut bits = roles(draft);
        if on {
            bits.push(role);
        } else {
            bits.retain(|have| *have != role);
        }
        draft.role = role_string(&bits);
    }
}

/// The name filter, and the two clicks that replace typing one.
fn patterns(ui: &mut Ui, tokens: &Tokens, draft: &mut CustomAction, names: &[String]) {
    heading(ui, tokens, "Only for these names");
    let mut from = false;
    let mut clear = false;
    let box_w = ui.available_width() - PATTERN_BUTTONS;
    ui.horizontal(|ui| {
        let (response, _) = text_box(
            ui,
            tokens,
            PATTERNS_ID,
            &mut draft.patterns,
            "blank = every name",
            vec2(box_w, tokens.menu_item_height),
        );
        response.on_hover_text(
            "Comma-separated wildcards, matched case-insensitively against the row's own name.\n\
             `*.jpg` is every jpg · `photo.png` is that one file · `report*` is anything starting \
             with “report”.\nOnly `*` is a wildcard: `?` and `[a-z]` are literal characters here, \
             as they were in Go.",
        );
        ui.add_space(tokens.dialog_gap);
        let pick = ui
            .add_enabled(
                !names.is_empty(),
                egui::Button::new(RichText::new("From selection")),
            )
            .on_hover_text(if names.is_empty() {
                "select some rows in the pane first — this writes their own extensions"
            } else {
                "Add the selected rows' extensions to the list — *.txt, *.md, …\nA folder, or a \
                 name with no extension, is listed by name. Clicking again adds nothing twice."
            });
        if pick.clicked() {
            from = true;
        }
        if ui
            .button(RichText::new("Clear").color(tokens.text_muted))
            .on_hover_text("Every name again.")
            .clicked()
        {
            clear = true;
        }
    });
    let globs: Vec<&str> = draft
        .patterns
        .split(',')
        .map(str::trim)
        .filter(|glob| !glob.is_empty())
        .collect();
    let said = if globs.is_empty() {
        "Shows on every name in the contexts above.".to_string()
    } else if globs.len() == 1 {
        format!("Shows on a name matching “{}”.", globs[0])
    } else {
        format!("Shows on a name matching any of: {}", globs.join("   "))
    };
    ui.label(
        RichText::new(said)
            .color(if globs.is_empty() {
                tokens.text_muted
            } else {
                tokens.accent
            })
            .size(tokens.font_size - 1.0),
    );
    if from {
        let globs = suggest_patterns(names);
        if !globs.is_empty() {
            // The click the whole feature is about: no glob typed, no extension remembered.
            draft.patterns = globs.join(",");
        }
    }
    if clear {
        draft.patterns = String::new();
    }
}

/// The command line, and the seven chips that write it.
fn command(ui: &mut Ui, tokens: &Tokens, editor: &mut ActionEditor, width: f32) {
    heading(ui, tokens, "Command");
    if let Some(at) = editor.focus.restore.take() {
        // A chip rewrote the buffer last frame. The caret goes in *before* the box paints, or it
        // sits where the old text ended and the next keystroke lands after `{files}`.
        set_caret(ui.ctx(), COMMAND_ID, at);
    }
    let (response, caret) = text_box(
        ui,
        tokens,
        COMMAND_ID,
        &mut editor.draft.command,
        "xterm -e vim {file}",
        vec2(width, tokens.menu_item_height),
    );
    // Only a *focused* field's caret is worth remembering. With none, a chip appends — which is what
    // "click a token to add it" means before the user has touched the line at all.
    editor.focus.caret = if response.has_focus() { caret } else { None };
    response.on_hover_text(
        "The line `sh -c` runs, from the pane's folder. Every token is quoted before it is \
         substituted, so a file called `a; rm -rf /.txt` is one argument and not two commands.",
    );
    let mut inserted: Option<&'static str> = None;
    let mut hover: Option<&'static str> = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new("click to insert:")
                .color(tokens.text_muted)
                .size(tokens.font_size - 1.0),
        );
        for doc in token_docs() {
            let on = editor.focus.hover == Some(doc.token);
            let response = ui.add_sized(
                vec2(0.0, tokens.menu_item_height - CHIP_SINK),
                // Framed, so a token reads as something to press and not as part of the sentence
                // above it; `.selected` only while the pointer is on it, which is the hover answer.
                egui::Button::new(
                    RichText::new(doc.token)
                        .monospace()
                        .size(tokens.font_size - 1.0)
                        .color(if on {
                            tokens.text_active
                        } else {
                            tokens.text_main
                        }),
                )
                .selected(on)
                .frame(true),
            );
            let tip = match token_expansion(doc.token, &editor.context) {
                Some(value) => format!("{}\n{}\nNow: {value}", doc.token, doc.help),
                None => format!(
                    "{}\n{}\nNothing selected — this expands to nothing right now.",
                    doc.token, doc.help
                ),
            };
            // `on_hover_text` takes the response, so the hover answer is read before it goes.
            let over = response.hovered();
            if response.on_hover_text(tip).clicked() {
                inserted = Some(doc.token);
            }
            if over {
                hover = Some(doc.token);
            }
        }
    });
    editor.focus.hover = hover;
    if let Some(token) = inserted {
        // After the box has been drawn, so the caret it reported *this* frame is the one the click
        // replaces: an insert lands where the user was typing, not at the end of the line.
        editor.insert_token(token);
    }
    let help = match token_docs().iter().find(|doc| Some(doc.token) == hover) {
        Some(doc) => {
            let value = token_expansion(doc.token, &editor.context)
                .unwrap_or_else(|| "(nothing right now)".to_string());
            format!("{} — {}   →   {}", doc.token, doc.help, value)
        }
        None => "Click a token to put it at the caret · hover one to see what it becomes here"
            .to_string(),
    };
    ui.label(
        RichText::new(help)
            .color(if hover.is_some() {
                tokens.text_main
            } else {
                tokens.text_muted
            })
            .size(tokens.font_size - 1.0),
    );
}

/// The two live panels: what runs, and where the item appears. Placed as two reserved cells, because a
/// `ScrollArea` loose in an `Area` has nothing to measure against (15c D6), and a box that grows past
/// its cell sits on top of the button row — which is what the first frame of this card did.
fn proof(ui: &mut Ui, tokens: &Tokens, preview: &str, verdicts: &[(String, Verdict)], width: f32) {
    let gap = tokens.dialog_gap * 2.0;
    let left_w = (width * 0.55).floor();
    let top = ui.cursor().min;
    let band = PROOF_BAND;
    let head_h = PROOF_HEAD;
    let box_h = band - head_h;
    let line = preview.to_string();
    let rows = verdicts.to_vec();
    crate::widgets::in_rect(
        ui,
        Rect::from_min_size(top, vec2(left_w, band)),
        Layout::top_down(Align::LEFT),
        |ui| runs_as(ui, tokens, &line, box_h),
    );
    crate::widgets::in_rect(
        ui,
        Rect::from_min_size(
            pos2(top.x + left_w + gap, top.y),
            vec2(width - left_w - gap, band),
        ),
        Layout::top_down(Align::LEFT),
        |ui| appears_on(ui, tokens, &rows, box_h),
    );
    ui.advance_cursor_after_rect(Rect::from_min_size(top, vec2(width, band)));
}

/// The command line as one shell would run it, for the rows selected now.
fn runs_as(ui: &mut Ui, tokens: &Tokens, line: &str, height: f32) {
    sub_heading(ui, tokens, "Runs as", tokens.text_muted);
    let empty = line.trim().is_empty();
    panel(ui, tokens, "runs-as", height, |ui| {
        ui.label(
            RichText::new(if empty { "nothing yet" } else { line })
                .monospace()
                .size(tokens.font_size - 1.0)
                .color(if empty {
                    tokens.disabled_text
                } else {
                    tokens.text_main
                }),
        );
    });
}

/// One verdict per selected row: the answer to "what do Roles and Patterns even do", in the rows the
/// user actually has selected.
fn appears_on(ui: &mut Ui, tokens: &Tokens, rows: &[(String, Verdict)], height: f32) {
    let shown = rows
        .iter()
        .filter(|(_, verdict)| *verdict == Verdict::Shows)
        .count();
    let head = if rows.is_empty() {
        "Nothing is selected".to_string()
    } else {
        format!("Shows on {shown} of {} selected rows", rows.len())
    };
    sub_heading(
        ui,
        tokens,
        &head,
        if shown > 0 {
            tokens.success
        } else {
            tokens.text_muted
        },
    );
    panel(ui, tokens, "shows-on", height, |ui| {
        if rows.is_empty() {
            ui.label(
                RichText::new(
                    "This is the empty-area context, so the action appears only when the Empty-area \
                     context is switched on.",
                )
                .color(tokens.text_muted)
                .size(tokens.font_size - 1.0),
            );
        }
        for (name, verdict) in rows {
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).size(tokens.font_size - 1.0).color(
                    if *verdict == Verdict::Shows {
                        tokens.text_main
                    } else {
                        tokens.disabled_text
                    },
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(verdict.why())
                            .size(tokens.font_size - 2.0)
                            .color(if *verdict == Verdict::Shows {
                                tokens.success
                            } else {
                                tokens.warning
                            }),
                    );
                });
            });
        }
    });
}

/// The small caps line above one of the two live panels.
fn sub_heading(ui: &mut Ui, tokens: &Tokens, text: &str, colour: egui::Color32) {
    ui.label(
        RichText::new(text.to_uppercase())
            .color(colour)
            .size(tokens.font_size - 2.0)
            .strong(),
    );
}

/// A framed panel of exactly `height`, scrolling whatever does not fit.
///
/// It allocates its own rectangle rather than letting a `Frame` size itself, because a frame in a
/// top-down ui grows to its content: the first version of this box let three quoted paths push it
/// past the reserved cell and paint the button row underneath it. `key` is why the two panels of
/// [`proof`] can sit side by side at all — the `ScrollArea` keeps an id for the frame, and egui
/// reports one id at two rects as a clash, whose 🔥 warning this fork's font stack cannot draw.
fn panel(ui: &mut Ui, tokens: &Tokens, key: &str, height: f32, body: impl FnOnce(&mut Ui)) {
    let rect = Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), height));
    crate::widgets::in_rect(ui, rect, Layout::top_down(Align::LEFT), |ui| {
        Frame::new()
            .fill(tokens.bg_sidebar)
            .stroke(tokens.hairline())
            .corner_radius(CornerRadius::same(tokens.menu_corner_radius))
            .inner_margin(Margin::same(PANEL_PAD))
            .show(ui, |ui| {
                ui.push_id(key, |ui| {
                    ScrollArea::vertical()
                        .max_height(height - SCROLL_ALLOW)
                        .auto_shrink([false, false])
                        .show(ui, |ui| body(ui));
                });
            });
    });
    ui.advance_cursor_after_rect(rect);
}

/// The errors, the one checkbox, and the verbs.
fn footer(ui: &mut Ui, tokens: &Tokens, editor: &mut ActionEditor, out: &mut Out) {
    for error in &editor.errors {
        let line = error.clone();
        ui.label(
            RichText::new(line)
                .color(tokens.danger)
                .size(tokens.font_size - 1.0),
        );
    }
    let mut touched = false;
    let errors = !editor.errors.is_empty();
    let saved = editor.saved;
    let pos = editor.position();
    let last = editor.order.len().saturating_sub(1);
    let id = editor.draft.id.clone();
    ui.horizontal(|ui| {
        if ui
            .checkbox(
                &mut editor.draft.show_output,
                RichText::new("show the output").color(tokens.text_main),
            )
            .on_hover_text(
                "Off runs the command loose, like Go's `cmd.Start()`. On waits for it and puts the \
                 answer in a notice — a command that never exits (a server, a `tail -f`) will look \
                 stuck.",
            )
            .changed()
        {
            touched = true;
        }
        let save = ui.add_enabled(!errors, egui::Button::new(RichText::new("Save")));
        if save.clicked() {
            out.requests.push(ActionRequest::Save(editor.draft.clone()));
            touched = true;
        }
        if errors {
            save.on_hover_text("fix what is written above first");
        }
        let run = ui.add_enabled(saved, egui::Button::new(RichText::new("Test run")));
        if run.clicked() {
            out.requests
                .push(ActionRequest::TestRun(editor.draft.clone()));
            touched = true;
        }
        run.on_hover_text(if !saved {
            "a test run spawns: save the action first, and it runs on this selection only when \
             every target is inside the pane's own directory"
        } else if editor.dirty() {
            "runs the SAVED command, not this draft — Save first to test what is typed"
        } else {
            "runs the saved action on what is selected now"
        });
        for up in [true, false] {
            let movable = saved && pos.is_some_and(|at| if up { at > 0 } else { at < last });
            let button = ui.add_enabled(
                movable,
                egui::Button::new(RichText::new(if up { "Up" } else { "Down" })),
            );
            if button.clicked() {
                out.requests
                    .push(ActionRequest::Move { id: id.clone(), up });
                touched = true;
            }
            button.on_hover_text(if saved && pos == Some(if up { 0 } else { last }) {
                if up {
                    "already first in the menu"
                } else {
                    "already last in the menu"
                }
            } else {
                "menu order — where this row sits in the right-click menu"
            });
        }
        if saved {
            // Two clicks, and nothing else on the row may be between them: `armed` survives the frame
            // and every other verb clears it at the end of this one. A confirm *card* is not available
            // here — the stack holds one modal, and this one is it.
            let again = editor.armed;
            let label = if again { "Really delete?" } else { "Delete" };
            let colour = if again {
                tokens.danger
            } else {
                tokens.text_muted
            };
            if ui
                .button(RichText::new(label).color(colour))
                .on_hover_text(if again {
                    "click Delete once more — there is no undo"
                } else {
                    "remove this action from the config"
                })
                .clicked()
            {
                if again {
                    out.requests.push(ActionRequest::Delete(id.clone()));
                } else {
                    editor.armed = true;
                }
            }
            if let Some(at) = pos {
                ui.label(
                    RichText::new(format!("menu row {}", at + 1))
                        .color(tokens.text_muted)
                        .size(tokens.font_size - 1.0),
                );
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .button(RichText::new(if editor.dirty() {
                    "Discard"
                } else {
                    "Cancel"
                }))
                .on_hover_text(if editor.dirty() {
                    "close without saving"
                } else {
                    "close"
                })
                .clicked()
            {
                out.closed = true;
            }
            ui.label(
                RichText::new("Enter saves · Esc closes")
                    .color(tokens.text_muted)
                    .size(tokens.font_size - 2.0),
            );
        });
        // Any other verb this frame means the pointer moved on, and an armed Delete is about the click
        // the user did not finish.
        if touched {
            editor.armed = false;
        }
    });
}

/// Install a caret position in a field that is about to be drawn (the same trick `prompt` uses to
/// pre-select a name: the state exists only once the widget has been shown).
fn set_caret(ctx: &egui::Context, key: &str, at: usize) {
    let id = Id::unique(key);
    if let Some(mut state) = TextEditState::load(ctx, id) {
        state
            .cursor
            .set_char_range(Some(CCursorRange::one(CCursor::new(at))));
        state.store(ctx, id);
    }
}

// ------------------------------------------------------------------ the shell's answers

impl ZenApp {
    /// The action context a pane's selection means (also what the *menu* filters with, so the two
    /// surfaces cannot disagree about which actions apply).
    #[must_use]
    pub fn action_context(&self, slot: PaneSlot) -> ActionContext {
        let dir = self.shown_dir_abs(slot);
        let Some(tab) = self.model.panes.get(&slot).and_then(|p| p.active_tab()) else {
            return ActionContext::background(dir);
        };
        let mut targets = Vec::new();
        let mut all_dirs = true;
        let mut any = false;
        for entry in &tab.entries.entries {
            if tab.sel.contains(crate::state::Tab::row_key(entry)) {
                any = true;
                all_dirs &= entry.is_dir;
                if let Some(path) = tab.row_abs(entry) {
                    targets.push(path);
                }
            }
        }
        if !any {
            ActionContext::background(dir)
        } else {
            ActionContext::rows(dir, targets, all_dirs)
        }
    }

    /// The same walk as [`Self::action_context`], keeping the per-row answer the aggregate bit throws
    /// away — which is what lets the card say *why* one row of a mixed selection gets no item.
    #[must_use]
    pub fn action_rows(&self, slot: PaneSlot) -> Vec<RowProbe> {
        let Some(tab) = self.model.panes.get(&slot).and_then(|p| p.active_tab()) else {
            return Vec::new();
        };
        let mut out: Vec<RowProbe> = Vec::new();
        for entry in &tab.entries.entries {
            if !tab.sel.contains(crate::state::Tab::row_key(entry)) {
                continue;
            }
            let Some(path) = tab.row_abs(entry) else {
                continue;
            };
            // Every member of one archive answers with the container's path, and the verdict column
            // would otherwise print that name once per member.
            if !out.iter().any(|have| have.path == path) {
                out.push(RowProbe {
                    path,
                    is_dir: entry.is_dir,
                });
            }
        }
        out
    }

    /// Open the editor for a new action, or for `action`.
    pub fn open_action_editor(&mut self, slot: PaneSlot, action: Option<CustomAction>) {
        let context = self.action_context(slot);
        let rows = self.action_rows(slot);
        // A new action arrives **without** an id: `actions::insert` mints one, Go's way (a posted
        // id is not trusted), and [`ZenApp::save_action`] hands it back so the card can adopt it.
        let mut editor =
            ActionEditor::new(slot, action.unwrap_or_default(), context).with_rows(rows);
        editor.order = self
            .session
            .custom_actions()
            .iter()
            .map(|action| action.id.clone())
            .collect();
        if !self.open_dialog(Dialog::ActionEditor(Box::new(editor))) {
            self.notices.post(
                toast::Level::Warning,
                "action editor: a dialog is already open",
            );
        }
    }

    /// `Session::action_create` / `action_update`, chosen by whether the id is already stored, and
    /// back with the **stored row** — which is the draft plus the id `insert` minted for a create.
    /// `None` when the config write refused.
    pub fn save_action(&mut self, draft: CustomAction) -> Option<CustomAction> {
        let known = self
            .session
            .custom_actions()
            .iter()
            .any(|a| a.id == draft.id && !draft.id.is_empty());
        let result = if known {
            self.session.action_update(&draft)
        } else {
            let mut fresh = draft.clone();
            if fresh.id.is_empty() {
                fresh.id = zenman_core::services::actions::generate_id();
            }
            self.session.action_create(fresh)
        };
        match result {
            Ok(list) => {
                // A saved draft may carry a stored icon name that has never been read (a rename of a
                // picked icon's file, a config edited elsewhere), so the prime pass runs again.
                self.mark_icons_stale();
                self.notices.post(
                    toast::Level::Success,
                    format!("action saved ({} total)", list.len()),
                );
                // `insert` appends and `update` replaces in place, so a create's row is the last one
                // and an update's is the draft itself.
                if known {
                    Some(draft)
                } else {
                    list.into_iter().last()
                }
            }
            Err(e) => {
                self.notices
                    .post(toast::Level::Error, format!("action: {}", e.user_message()));
                None
            }
        }
    }

    /// `Session::action_delete`, and how many are left. `true` when the row is gone.
    pub fn delete_action(&mut self, id: &str) -> bool {
        match self.session.action_remove(id) {
            Ok(list) => {
                self.mark_icons_stale();
                self.notices.post(
                    toast::Level::Success,
                    format!("action deleted ({} total)", list.len()),
                );
                true
            }
            Err(e) => {
                self.notices
                    .post(toast::Level::Error, format!("action: {}", e.user_message()));
                false
            }
        }
    }

    /// One step through the stored order — which is the menu's order — through
    /// `Session::action_reorder`. `None` when the row is already first or last, or the write failed.
    pub fn move_action(&mut self, id: &str, up: bool) -> Option<Vec<String>> {
        let mut ids: Vec<String> = self
            .session
            .custom_actions()
            .iter()
            .map(|action| action.id.clone())
            .collect();
        let at = ids.iter().position(|have| have == id)?;
        let to = if up {
            at.checked_sub(1)?
        } else {
            if at + 1 >= ids.len() {
                return None;
            }
            at + 1
        };
        ids.swap(at, to);
        match self.session.action_reorder(&ids) {
            Ok(list) => Some(list.iter().map(|action| action.id.clone()).collect()),
            Err(e) => {
                self.notices
                    .post(toast::Level::Error, format!("action: {}", e.user_message()));
                None
            }
        }
    }

    /// Run a *saved* action on `slot`'s selection, with the two safety gates (module docs).
    pub fn run_action(&mut self, slot: PaneSlot, draft: &CustomAction) {
        let context = self.action_context(slot);
        self.run_action_in(slot, draft, context);
    }

    /// …on a caller-supplied context, which is what lets the **folder** menu run an action against the
    /// path it was opened over — Go's `custom-action-for-path` (`context-menu.js:710-716`) — under the
    /// same two gates.
    pub fn run_action_in(&mut self, slot: PaneSlot, draft: &CustomAction, context: ActionContext) {
        let Some(dir) = context
            .target_dir()
            .and_then(|d| AbsPath::from_path(&d).ok())
        else {
            self.notices
                .post(toast::Level::Warning, "action: no directory to run in");
            return;
        };
        let escaped = context.files().iter().any(|path| {
            AbsPath::from_path(path).is_ok_and(|p| !p.as_path().starts_with(dir.as_path()))
        });
        if escaped {
            self.notices.post(
                toast::Level::Warning,
                "action refused: a target is outside the pane's directory",
            );
            return;
        }
        self.exec_action(slot, &draft.id, context);
    }

    /// `Session::exec_action` and its two receipts (detached/done vs a watching job).
    pub fn exec_action(&mut self, slot: PaneSlot, id: &str, context: ActionContext) {
        let origin = self.session.next_origin();
        let req = ActionExec {
            id: id.to_string(),
            ctx: context,
        };
        match self.session.exec_action(&req, origin) {
            Ok(Receipt::Done(outcome)) => {
                let text = if outcome.output.trim().is_empty() {
                    "done".to_string()
                } else {
                    outcome.trimmed().to_string()
                };
                self.notices.post(
                    if outcome.ok() {
                        toast::Level::Success
                    } else {
                        toast::Level::Error
                    },
                    format!("action: {text}"),
                );
            }
            Ok(Receipt::Running { .. }) => {
                let _ = slot;
                self.notices.post(
                    toast::Level::Info,
                    "action started: the job panel has the output",
                );
            }
            Err(e) => self
                .notices
                .post(toast::Level::Error, format!("action: {}", e.user_message())),
        }
    }
}

/// Answer the card's non-closing requests, and keep it pointed at the live selection. The same shape
/// as [`super::search_manager::drain`]: a card that saves must not close on Save, so it *asks* instead
/// of answering, and the shell acts after the draw — a dialog never touches the engine itself.
pub fn drain(app: &mut ZenApp, ctx: &egui::Context) {
    let Some(mut dialog) = app.dialogs.take() else {
        return;
    };
    let (slot, requests) = match &mut dialog {
        Dialog::ActionEditor(editor) => {
            let slot = editor.slot;
            // The backdrop takes no clicks, so the pane behind the card is still a live listing: the
            // preview and the verdicts answer about whatever is selected *now*.
            editor.context = app.action_context(editor.slot);
            editor.rows = app.action_rows(editor.slot);
            editor.order = app
                .session
                .custom_actions()
                .iter()
                .map(|action| action.id.clone())
                .collect();
            (slot, std::mem::take(&mut editor.requests))
        }
        _ => {
            app.dialogs.put(dialog);
            return;
        }
    };
    app.dialogs.put(dialog);
    let mut acted = false;
    for request in requests {
        match request {
            ActionRequest::Save(draft) => {
                if let Some(stored) = app.save_action(draft) {
                    if let Some(Dialog::ActionEditor(editor)) = app.dialogs.active_mut() {
                        // The card adopts what the engine decided, so the next Save is an update of
                        // this row and not a second copy of it.
                        editor.draft.id.clone_from(&stored.id);
                        editor.origin = stored;
                        editor.saved = true;
                    }
                    acted = true;
                }
            }
            ActionRequest::TestRun(draft) => {
                app.run_action(slot, &draft);
                acted = true;
            }
            ActionRequest::Move { id, up } => {
                if let Some(order) = app.move_action(&id, up) {
                    if let Some(Dialog::ActionEditor(editor)) = app.dialogs.active_mut() {
                        editor.order = order;
                    }
                    acted = true;
                }
            }
            ActionRequest::Delete(id) => {
                if app.delete_action(&id) {
                    // Nothing left to edit, and a card that stayed open would be about a row the
                    // config no longer has.
                    app.dialogs.close();
                    acted = true;
                }
            }
            ActionRequest::BrowseIcon => {
                // The card the user is typing in stays exactly where it is — the picker is the
                // shell's own card (`file_picker`'s module doc), and the answer is addressed back
                // here (`ZenApp::deliver_picks`). No initial directory: the picker opens over the
                // pane behind the card, which is where a user's own images most likely are.
                app.open_file_picker(
                    Some(crate::app::PickOwner::ActionIcon),
                    crate::widgets::file_browser::PickerTarget::Files { exts: ICON_EXTS },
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

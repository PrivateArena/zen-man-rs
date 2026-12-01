//! Step 14b: the custom-action editor (plan §5.8 `dialogs/action_editor.rs`, §7 row 14).
//!
//! Three things are proven here and nowhere else in the UI suite:
//!
//! * the editor's Save really persists through `Session::{action_create, action_update}` — i.e. into
//!   the settings *file*, read back by a second reader, not just into the in-memory config;
//! * the applicability preview is `services::actions`' own predicate, so the dialog cannot claim a
//!   row the context menu will not show;
//! * **a test run spawns nothing**: the session's `Env` is 14a's recorder (every `ExecRequest` is
//!   captured, `platform::stub` refuses the rest), so the assertion is on the argv and the proof that
//!   no process started is that the recorder is the only thing that ever saw the request.
//!
//! The gates on a test run (see `dialogs/action_editor.rs`'s module doc) are: the action must be
//! *saved* (an id that exists in the config), and the target must be inside the pane's directory.
//! The first is asserted both ways below; the second is a code-level precondition of `run_action`
//! and is exercised only in its affirmative form here — its refusal branch is reachable only from a
//! context the pane itself would not build, which is the point of computing it in one place.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zenman_core::error::CoreError;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::platform::{
    CopyItem, CopyReport, DiskSpace, Env, ExecOutput, ExecRequest, LinkItem, MountTable, Os,
    PlatformCaps, PlatformFuture, Shortcut, ready,
};
use zenman_core::services::actions::ActionContext;
use zenman_core::session::{Session, SessionPaths};
use zenman_core::store::config::{CustomAction, LayoutMode, PaneSlot, ZenConfig};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::action_editor::ActionEditor;
use zenman_ui::state::panes_for;

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

fn clean(tag: &str) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    std::fs::create_dir_all(&root).expect("fixture directory");
    root
}

/// A session whose platform records instead of spawning (14a's harness, same shape).
fn recorder_session(tag: &str) -> (Session, Arc<Recorder>) {
    let dir = scratch(tag);
    std::fs::create_dir_all(dir.join("data")).expect("fixture directory");
    let env = Arc::new(Recorder::default());
    let paths = SessionPaths::new(
        dir.join("data/config.json"),
        dir.join("data/action.log"),
        None,
        dir.join("data/probe"),
    )
    .with_db_open(1, Duration::from_millis(1));
    let (session, _notes) = Session::open(
        paths,
        ZenConfig::default(),
        env.clone(),
        ZenConfig::default().limits(),
    )
    .expect("a session opens over a fresh directory");
    (session, env)
}

fn app_over(dir: &Path, session: Session) -> ZenApp {
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(
        PaneSlot::Left,
        FsPath::from_abs(AbsPath::from_path(dir).expect("an absolute fixture path")),
    );
    app
}

fn draft(id: &str, name: &str, role: &str, patterns: &str) -> CustomAction {
    CustomAction {
        id: id.to_string(),
        name: name.to_string(),
        icon: String::new(),
        command: "echo {name}".to_string(),
        role: role.to_string(),
        patterns: patterns.to_string(),
        show_output: false,
    }
}

#[test]
fn the_editor_saves_and_updates_through_the_settings_file() {
    let dir = clean("ae-save");
    let (session, _env) = recorder_session("ae-save");
    let mut app = app_over(&dir, session);
    // A brand-new draft has no id, and `save_action` gives it one (Go's `generate_id`).
    app.save_action(draft("", "Word it", "files", "*.txt"));
    let saved = app.session.custom_actions();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0].name, "Word it");
    assert!(!saved[0].id.is_empty(), "the new action kept the empty id");
    // It reached the *file*: `WorkspaceService::reload` is a second, independent reader.
    let reloaded = app.session.workspace_service().reload().expect("re-read");
    assert_eq!(
        reloaded.custom_actions, saved,
        "the editor's save was in memory only"
    );

    // Same id, new name: the update arm, not a second row.
    let mut edited = saved[0].clone();
    edited.name = "Rename it".to_string();
    app.save_action(edited);
    let after = app.session.custom_actions();
    assert_eq!(after.len(), 1, "the update created a duplicate: {after:?}");
    assert_eq!(after[0].name, "Rename it");
    assert!(
        app.notices
            .queued()
            .iter()
            .any(|n| n.text.contains("action saved")),
        "the save was silent"
    );
}

#[test]
fn the_applicability_preview_is_the_menus_own_predicate() {
    let file = AbsPath::from_path("/tree/a.txt").expect("a constant path");
    let ctx = ActionContext::rows(None, vec![file.clone()], false);
    let mut editor = ActionEditor::new(
        PaneSlot::Left,
        draft("x", "Txt", "files", "*.txt"),
        ctx.clone(),
    );
    assert_eq!(
        editor.matched(),
        1,
        "the menu would show it and the editor says no"
    );
    assert_eq!(editor.matching_rows(), 1);
    editor.draft = draft("x", "Dirs", "dirs", "");
    assert_eq!(editor.matched(), 0, "a dirs action matched a file row");
    editor.draft = draft("x", "Png", "files", "*.png");
    assert_eq!(
        editor.matched(),
        0,
        "the glob half is not being applied to the preview"
    );
    // Validation: Save is blocked by the words Go would have sent to the server anyway.
    editor.draft = draft("x", "  ", "files", "");
    editor.validate();
    assert!(!editor.errors.is_empty(), "an empty name passed validation");
    editor.draft = draft("x", "Ok", "nonsense", "a,,b");
    editor.validate();
    assert!(
        editor.errors.iter().any(|e| e.contains("pattern")),
        "{:?}",
        editor.errors
    );
    editor.draft = draft("x", "Ok", "files", "*.txt");
    editor.validate();
    assert!(editor.errors.is_empty(), "{:?}", editor.errors);
}

#[test]
fn a_saved_action_test_runs_through_the_recorder_and_spawns_nothing() {
    let dir = clean("ae-run");
    let file = dir.join("normal.txt");
    std::fs::write(&file, "x\n").expect("fixture file");
    let (session, env) = recorder_session("ae-run");
    let mut app = app_over(&dir, session);
    app.save_action(draft("", "Echo", "files", ""));
    let saved = app.session.custom_actions()[0].clone();
    // The same engine seam `run_action` uses, with the context the pane would have built (the
    // listing is not loaded in a harness-free test, so the selection is spelled here).
    let abs = AbsPath::from_path(&file).expect("an absolute fixture path");
    let ctx = ActionContext::rows(
        Some(AbsPath::from_path(&dir).expect("an absolute fixture path")),
        vec![abs.clone()],
        false,
    );
    app.exec_action(PaneSlot::Left, &saved.id, ctx);
    let seen = env.requests();
    assert_eq!(
        seen.len(),
        1,
        "the test run reached something else: {seen:?}"
    );
    let _ = &file;
    let req = &seen[0];
    assert!(
        req.shell,
        "the action went out as an argv vector, not `sh -c`"
    );
    assert_eq!(
        req.program,
        format!(
            "echo '{}'",
            file.file_name().unwrap_or_default().to_string_lossy()
        ),
        "the substituted line is not the quoted one"
    );
    assert!(
        req.args.is_empty() && req.detached,
        "Go's `show_output: false` is `cmd.Start()`"
    );
    // The name is there exactly once, inside single quotes — the shape 14a's injection tests pin.
    assert_eq!(
        req.program.matches("normal.txt").count(),
        1,
        "the name is not the single-quoted substitution: {:?}",
        req.program
    );
    assert_eq!(
        req.cwd.as_ref().map(|p| p.to_string_lossy()),
        Some(dir.to_string_lossy().into_owned()),
        "the action ran somewhere other than the pane's directory"
    );
    assert!(
        app.notices
            .queued()
            .iter()
            .any(|n| n.text.contains("normal.txt")),
        "the recorded output never reached the user: {:?}",
        app.notices
            .queued()
            .iter()
            .map(|n| n.text.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn an_unsaved_draft_never_reaches_the_executor() {
    let dir = clean("ae-unsaved");
    let (session, env) = recorder_session("ae-unsaved");
    let mut app = app_over(&dir, session);
    // The dialog gates this (`Test run` is disabled without a stored id), and the engine gates it
    // again: an id that is not in the config is a typed `NotFound` before anything spawns.
    app.run_action(PaneSlot::Left, &draft("no-such-id", "Ghost", "files", ""));
    assert!(
        env.requests().is_empty(),
        "an unknown action spawned: {:?}",
        env.requests()
    );
    assert!(
        app.notices
            .queued()
            .iter()
            .any(|n| n.text.contains("no-such-id") || n.text.contains("ot found")),
        "the refusal was silent"
    );
}

// --------------------------------------------------------------------- the recorder

/// An [`Env`] that records every [`ExecRequest`] and never starts a process (14a's harness: the
/// executor's single spawn site is the thing under test, so the recorder is the only honest one).
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<ExecRequest>>,
}

impl Recorder {
    fn requests(&self) -> Vec<ExecRequest> {
        self.seen.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Env for Recorder {
    fn os(&self) -> Os {
        Os::current()
    }

    fn caps(&self) -> PlatformCaps {
        PlatformCaps::empty()
    }

    fn open_with(&self, _path: &AbsPath) -> PlatformFuture<'_, Result<(), CoreError>> {
        ready(Ok(()))
    }

    fn copy_paths(&self, _items: &[CopyItem]) -> PlatformFuture<'_, Result<CopyReport, CoreError>> {
        ready(Err(CoreError::Unsupported {
            what: "the recorder does not copy",
        }))
    }

    fn paste_link(&self, _items: &[LinkItem]) -> PlatformFuture<'_, Result<(), CoreError>> {
        ready(Err(CoreError::Unsupported {
            what: "the recorder does not link",
        }))
    }

    fn supports_symlink(&self) -> Result<bool, CoreError> {
        Ok(true)
    }

    fn chmod(
        &self,
        _t: &[AbsPath],
        _m: zenman_core::mode::ModeBits,
    ) -> PlatformFuture<'_, Result<(), CoreError>> {
        ready(Err(CoreError::Unsupported {
            what: "the recorder does not chmod",
        }))
    }

    fn can_trash(&self, _path: &AbsPath) -> bool {
        false
    }

    fn trash(&self, _path: &AbsPath) -> Result<bool, CoreError> {
        Ok(false)
    }

    fn create_shortcut(&self, _shortcut: &Shortcut) -> Result<(), CoreError> {
        Err(CoreError::Unsupported {
            what: "the recorder makes no shortcuts",
        })
    }

    fn disk_space(&self, _path: &AbsPath) -> Result<DiskSpace, CoreError> {
        Ok(DiskSpace::default())
    }

    fn mount_entries(&self) -> Result<MountTable, CoreError> {
        Err(CoreError::Unsupported {
            what: "the recorder has no mounts",
        })
    }

    fn exec_program(&self, req: ExecRequest) -> PlatformFuture<'_, Result<ExecOutput, CoreError>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(req.clone());
        }
        ready(Ok(ExecOutput {
            code: Some(0),
            stdout: "normal.txt".to_string(),
            stderr: String::new(),
            truncated: false,
        }))
    }
}

// ============================================================ the editor's own decisions
//
// The card's whole argument is that the user never types `files|dirs` or `{target_dir}`. Everything
// below is the code behind that claim, and the first five tests need no window at all: the toggles
// that write `role`, the chips that write the command, the per-row verdicts that explain the menu, and
// the two clicks that fill the name filter. The last two are the drawing: kittest opens the real card
// over a real pane, clicks a toggle, a chip and Save, and asserts what a click must not do — close the
// card the user is still typing in.

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::services::actions::Role;
use zenman_ui::dialogs::Dialog;
use zenman_ui::dialogs::action_editor::{RowProbe, Verdict};

fn path(text: &str) -> AbsPath {
    AbsPath::from_path(text).expect("a constant path")
}

fn rows(dir: &str, entries: &[(&str, bool)]) -> (ActionContext, Vec<RowProbe>) {
    let mut probe = Vec::new();
    for (name, is_dir) in entries {
        probe.push(RowProbe {
            path: path(&format!("{dir}/{name}")),
            is_dir: *is_dir,
        });
    }
    let targets: Vec<AbsPath> = probe.iter().map(|row| row.path.clone()).collect();
    let all_dirs = !targets.is_empty() && probe.iter().all(|row| row.is_dir);
    (
        ActionContext::rows(Some(path(dir)), targets, all_dirs),
        probe,
    )
}

#[test]
fn the_three_toggles_are_the_whole_of_the_role_field() {
    let (ctx, _) = rows("/tree", &[("a.txt", false)]);
    let mut editor = ActionEditor::new(PaneSlot::Left, draft("", "Txt", "", ""), ctx);
    // Go's empty role means files+folders, and that is what the card shows on the first frame.
    assert!(editor.role_on(Role::Files) && editor.role_on(Role::Dirs));
    assert!(!editor.role_on(Role::Background));
    editor.set_role(Role::Dirs, false);
    assert_eq!(editor.draft.role, "files");
    editor.set_role(Role::Background, true);
    assert_eq!(
        editor.draft.role, "files|background",
        "the stored order is fixed"
    );
    editor.set_role(Role::Files, false);
    assert_eq!(editor.draft.role, "background");
    // Every context off is a real state the card must be able to say: the empty string is not it,
    // because Go reads the empty string as `files|dirs`.
    editor.set_role(Role::Background, false);
    assert_eq!(editor.draft.role, "none");
    assert!(!editor.role_on(Role::Files));
    editor.validate();
    assert!(
        editor
            .errors
            .iter()
            .any(|e| e.contains("pick at least one")),
        "{:?}",
        editor.errors
    );
    // …and one click puts it back.
    editor.set_role(Role::Files, true);
    editor.validate();
    assert!(editor.errors.is_empty(), "{:?}", editor.errors);
}

#[test]
fn a_token_lands_where_the_caret_is_and_a_selection_where_the_selection_was() {
    let (ctx, _) = rows("/tree", &[("a.txt", false)]);
    let mut editor = ActionEditor::new(PaneSlot::Left, draft("", "Echo", "files", ""), ctx);
    // Nothing has touched the box, so a chip appends — Go's behaviour, and the only sane default.
    editor.draft.command = "xdg-open ".to_string();
    editor.insert_token("{file}");
    assert_eq!(editor.draft.command, "xdg-open {file}");
    editor.draft.command = "open --".to_string();
    editor.set_command_caret(5, 5);
    editor.insert_token("{name}");
    assert_eq!(editor.draft.command, "open {name}--");
    editor.set_command_caret(5, 11);
    editor.insert_token("{file}");
    assert_eq!(
        editor.draft.command, "open {file}--",
        "a selected token is replaced, not wrapped"
    );
    // The caret is a *character* index and the string is UTF-8: an off-by-`n` byte splice would
    // panic here or split the `é`.
    editor.draft.command = "echo café".to_string();
    editor.set_command_caret(5, 5);
    editor.insert_token("{name}");
    assert_eq!(editor.draft.command, "echo {name}café");
}

#[test]
fn the_verdict_column_knows_which_rows_are_which() {
    let (ctx, probe) = rows("/tree", &[("a.txt", false), ("photos", true)]);
    let seen: Vec<(String, Verdict)> = ActionEditor::new(
        PaneSlot::Left,
        draft("x", "Txt", "files", "*.txt"),
        ctx.clone(),
    )
    .with_rows(probe.clone())
    .verdicts();
    assert_eq!(
        seen,
        vec![
            ("a.txt".to_string(), Verdict::Shows),
            ("photos".to_string(), Verdict::WrongKind),
        ],
        "a folder in a files-only action is refused for its kind"
    );
    // Without the listing's answer the card has only Go's aggregate bit, so the folder is blamed for
    // its *name* — the difference is what the row is there to say.
    let blind = ActionEditor::new(PaneSlot::Left, draft("x", "Txt", "files", "*.txt"), ctx);
    assert_eq!(blind.verdicts()[1].1, Verdict::WrongName);
    assert_eq!(blind.matching_rows(), 1);
}

#[test]
fn a_pattern_is_two_clicks_and_never_a_typing_test() {
    let (ctx, probe) = rows(
        "/tree",
        &[("Photo.JPG", false), ("notes.md", false), ("raws", true)],
    );
    let mut editor =
        ActionEditor::new(PaneSlot::Left, draft("", "X", "files", ""), ctx).with_rows(probe);
    let names = editor.selected_names();
    assert_eq!(names, vec!["Photo.JPG", "notes.md", "raws"]);
    editor.patterns_from(&names);
    assert_eq!(editor.draft.patterns, "*.jpg,*.md,raws");
    editor.patterns_from(&names);
    assert_eq!(
        editor.draft.patterns, "*.jpg,*.md,raws",
        "a second click widens the filter; it never starts it over, and never lists a glob twice"
    );
    editor.add_pattern("*.jpg");
    assert_eq!(
        editor.draft.patterns, "*.jpg,*.md,raws",
        "a glob already listed is not listed twice"
    );
    editor.add_pattern("  ");
    editor.add_pattern("*.png");
    assert_eq!(editor.draft.patterns, "*.jpg,*.md,raws,*.png");
    editor.validate();
    assert!(editor.errors.is_empty(), "{:?}", editor.errors);
}

#[test]
fn the_card_knows_a_saved_row_from_a_draft() {
    let (ctx, _) = rows("/tree", &[("a.txt", false)]);
    let stored = draft("id-1", "Echo", "files", "");
    let mut editor = ActionEditor::new(PaneSlot::Left, stored.clone(), ctx);
    editor.order = vec!["other".to_string(), "id-1".to_string()];
    assert!(
        editor.saved,
        "a draft that came from the store is the store's"
    );
    assert!(!editor.dirty());
    editor.draft.name = "Echo 2".to_string();
    assert!(editor.dirty());
    editor.draft.name.clone_from(&stored.name);
    assert!(!editor.dirty(), "back to the stored words is not a change");
    assert_eq!(editor.position(), Some(1));
}

// ---------------------------------------------------------------------------- the drawing

/// 12c's harness shape: the real frame loop, so the card is drawn by the same code the shell runs.
fn card_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        // A token chip's tooltip and the field hints are text, and the fork's `TextEdit` never
        // surfaces an accessible name (see `tests/dialogs.rs`).
        .with_accessibility_check(false)
        .with_context_setup(|ctx| {
            egui_extras::install_image_loaders(ctx);
            zenman_ui::theme::fonts::install(ctx);
            zenman_ui::theme::apply(ctx, zenman_core::store::config::ThemeMode::Dark);
        })
        .build_ui_state(
            |ui, app| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
    settle(&mut harness);
    harness
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..6 {
        harness.run();
    }
}

fn click(harness: &mut Harness<'static, ZenApp>, label: &str) {
    harness.get_by_label(label).click();
    settle(harness);
}

/// The open card, mutably — the test's stand-in for the user's keystrokes.
fn edit_card(harness: &mut Harness<'static, ZenApp>, name: &str, command: &str) {
    match harness.state_mut().dialogs.active_mut() {
        Some(Dialog::ActionEditor(card)) => {
            card.draft.name = name.to_string();
            card.draft.command = command.to_string();
        }
        other => panic!("no card is open, only {other:?}"),
    }
    harness.run();
}

fn card_draft(harness: &Harness<'static, ZenApp>) -> CustomAction {
    match harness.state().dialogs.active() {
        Some(Dialog::ActionEditor(card)) => card.draft.clone(),
        other => panic!("no card is open, only {other:?}"),
    }
}

#[test]
fn the_context_toggles_answer_a_click_and_not_a_keystroke() {
    let dir = clean("ae-card-toggles");
    let (session, _env) = recorder_session("ae-card-toggles");
    let mut app = app_over(&dir, session);
    app.open_action_editor(PaneSlot::Left, None);
    let mut harness = card_harness(app);
    assert!(harness.state().dialogs.is_open());
    // Both are on (Go's default), so the first click switches one off.
    click(&mut harness, "a Folder");
    assert_eq!(card_draft(&harness).role, "files");
    click(&mut harness, "the Empty area");
    assert_eq!(card_draft(&harness).role, "files|background");
    click(&mut harness, "a File");
    assert_eq!(card_draft(&harness).role, "background");
    // What the card prints beside the toggles is the *word* — `role` itself is never shown, and
    // never typed.
    // What the card prints beside the toggles is the *word*: `role` itself is never shown, and never
    // typed. A missing word here is a panic inside `get_by_label`.
    let _ = harness.get_by_label("background");
}

#[test]
fn the_card_survives_its_own_save() {
    let dir = clean("ae-card-save");
    let (session, _env) = recorder_session("ae-card-save");
    let mut app = app_over(&dir, session);
    app.open_action_editor(PaneSlot::Left, None);
    let mut harness = card_harness(app);
    // An empty draft cannot be saved: the button is there, and does nothing.
    click(&mut harness, "Save");
    assert!(harness.state().dialogs.is_open());
    assert!(
        harness.state().session.custom_actions().is_empty(),
        "an empty draft was written to the config"
    );
    edit_card(&mut harness, "Echo", "xdg-open ");
    click(&mut harness, "Save");
    let saved = harness.state().session.custom_actions();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0].name, "Echo");
    assert!(
        harness.state().dialogs.is_open(),
        "the card closed on its own save, taking the draft with it"
    );
    assert_eq!(
        card_draft(&harness).id,
        saved[0].id,
        "the card lost the id its save created"
    );
    // A chip writes the command, and the card now says it holds work the config does not.
    click(&mut harness, "{file}");
    assert_eq!(card_draft(&harness).command, "xdg-open {file}");
    let dirty = match harness.state().dialogs.active() {
        Some(Dialog::ActionEditor(card)) => card.dirty(),
        other => panic!("no card is open, only {other:?}"),
    };
    assert!(dirty, "an unsaved edit read as saved");
    // The label changed to the honest one, and it really does discard: the config keeps the old line.
    click(&mut harness, "Discard");
    assert!(
        !harness.state().dialogs.is_open(),
        "Discard left the card up"
    );
    assert_eq!(
        harness.state().session.custom_actions()[0].command,
        "xdg-open ",
        "Discard wrote the draft anyway"
    );
}

// ============================================================ the Icon popup's `Browse…` (step 4)
//
// The row that asks for a picture of the user's own. Everything the round trip has to prove is
// *routing*: the row must not write the draft (the name is the engine's answer, and it does not
// exist yet), the card must survive the picker that opens over it, the answer must be addressed to
// this card and no other (`PickOwner::ActionIcon`), what lands in the draft is the **stored
// basename** and not the picked path, and none of it is a save.
//
// These tests ride the accessibility check **on**, like the picker's suite: the `Browse…` row, the
// grid cells and the picker's rows are labelled by hand, so every settled frame here is also the
// label proof. (`card_harness` above turns the check off for the reason told in its own comment;
// nothing below depends on that either way.)

use zenman_ui::icons::Glyph;

/// Padding that puts `big.svg` over
/// [`ICON_MAX_BYTES`](zenman_core::services::icons::ICON_MAX_BYTES) — one byte past the cap would
/// do, and a whole page of them keeps the test honest if the cap ever moves.
const OVER_CAP: usize = 256 * 1024;

/// The step-4 harness: the real frame loop, a11y check on (module comment).
fn browse_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .with_accessibility_check(true)
        .with_context_setup(|ctx| {
            egui_extras::install_image_loaders(ctx);
            zenman_ui::theme::fonts::install(ctx);
            zenman_ui::theme::apply(ctx, zenman_core::store::config::ThemeMode::Dark);
        })
        .build_ui_state(
            |ui, app| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
    settle(&mut harness);
    harness
}

/// The folder the `Browse…` tests pick from: the **pane's own** folder, because that is where the
/// row opens the picker (`initial: None` — the shell's default, the folder behind the card).
///
/// The two `.svg`s are the two halves of the answer: `logo.svg` is the smallest honest SVG, and
/// `bad.svg` is the file whose extension is a lie, which the store refuses from the bytes (the
/// target cannot mute a row whose extension *is* an icon's, so the refusal has to come from the
/// engine). `notes.txt` is the row the target mutes. The over-cap case is `zenman-core`'s own test
/// (`tests/icons_store.rs`): a 300 KiB write here would only slow the suite down for a branch the
/// engine already proves.
fn icon_fixture(tag: &str) -> PathBuf {
    let dir = clean(tag);
    std::fs::write(
        dir.join("logo.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    )
    .expect("fixture icon");
    std::fs::write(dir.join("bad.svg"), "a text file wearing an icon's name\n")
        .expect("fixture lie");
    // Honest bytes, wrong size: the size pre-check is the other refusal the row can earn.
    let mut big = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
    big.push_str(&" ".repeat(OVER_CAP));
    big.push_str("</svg>");
    std::fs::write(dir.join("big.svg"), big).expect("fixture oversized icon");
    // Not an icon at all: the target mutes it, so its row cannot answer.
    std::fs::write(dir.join("notes.txt"), "text\n").expect("fixture text");
    // A folder to walk to, for the test that commits the picker's address bar.
    std::fs::create_dir_all(dir.join("sub")).expect("fixture folder");
    dir
}

/// An editor open on a **stored** action whose glyph is `document` — so the round trip can tell
/// the draft from the store, and a pick from a save.
fn editor_over(tag: &str) -> (PathBuf, Harness<'static, ZenApp>) {
    let dir = icon_fixture(tag);
    let (session, _env) = recorder_session(tag);
    let mut app = app_over(&dir, session);
    let mut seed = draft("", "Echo", "files", "*.txt");
    seed.icon = "document".to_string();
    // The id is the engine's to mint, so the card is opened on the row the store gave back.
    app.save_action(seed);
    let stored = app.session.custom_actions()[0].clone();
    app.open_action_editor(PaneSlot::Left, Some(stored));
    let harness = browse_harness(app);
    assert!(
        harness.state().dialogs.is_open(),
        "the editor did not open over the pane"
    );
    (dir, harness)
}

/// The point to click for one of the picker's rows. The pane behind the card lists the very folder
/// `Browse…` opens on, so the name is painted twice and `get_by_label` would be a coin flip: the
/// card's row is the one that starts further right (the pane's starts at the dock's left edge, the
/// card's list starts after its sidebar).
fn picker_row_point(harness: &Harness<'static, ZenApp>, label: &str) -> egui::Pos2 {
    let rects: Vec<egui::Rect> = harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .collect();
    assert!(!rects.is_empty(), "{label} is painted nowhere");
    let rect = *rects
        .iter()
        .max_by(|a, b| a.min.x.total_cmp(&b.min.x))
        .expect("at least one rect");
    rect.center()
}

/// One real click (press frame, release frame) at a point, then the settle frames.
fn click_at(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    for pressed in [true, false] {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(at));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        });
        harness.step();
    }
    settle(harness);
}

fn press_key(harness: &mut Harness<'static, ZenApp>, key: egui::Key) {
    harness.input_mut().events.push(egui::Event::Key {
        modifiers: Default::default(),
        physical_key: None,
        key,
        pressed: true,
        repeat: false,
    });
    harness.run();
    settle(harness);
}

/// Open the Icon popup: one click on the box that previews the draft's glyph, whose a11y name is
/// that glyph's label.
fn open_icon_popup(harness: &mut Harness<'static, ZenApp>, glyph: &str) {
    assert_eq!(
        harness.query_all_by_label(glyph).count(),
        1,
        "the preview box is not the only node named {glyph} before the popup opens"
    );
    click(harness, glyph);
}

/// An [`FsPath`] for a fixture path, the way the picker's suite spells it.
fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

#[test]
fn browse_is_offered_above_none_and_asks_without_touching_the_draft() {
    let (dir, mut harness) = editor_over("ae-browse-row");
    open_icon_popup(&mut harness, "document");

    // The order the user asked for: the grid, then `Browse…`, then the row that clears the pick.
    // A label click would land on either row wherever they are painted, so this is rects.
    let browse = harness.get_by_label("Browse…").rect();
    let none = harness.get_by_label("none — follow the context").rect();
    assert!(
        browse.max.y <= none.min.y,
        "`Browse…` is not above the clear row: browse {browse:?}, none {none:?}"
    );

    click(&mut harness, "Browse…");
    // The card survives, untouched, with the shell's own card over it.
    let draft = card_draft(&harness);
    assert_eq!(draft.name, "Echo", "the request cost the draft its name");
    assert_eq!(draft.command, "echo {name}", "the request cost the command");
    assert_eq!(
        draft.icon, "document",
        "the row wrote the draft, which has no name to write yet"
    );
    assert!(
        harness.state().file_picker.is_some(),
        "the request did not open the picker"
    );
    let shown = harness
        .state()
        .file_picker
        .as_ref()
        .expect("open")
        .dir()
        .clone();
    assert_eq!(
        shown,
        fs_path(&dir),
        "the picker opened somewhere other than the folder behind the card"
    );
    // …and aimed at an icon: a row the target will not take is muted, so clicking it answers
    // nothing (the picker suite owns the muting proof; this one is that *this* pick asked for it).
    let at = picker_row_point(&harness, "notes.txt");
    click_at(&mut harness, at);
    assert_eq!(
        harness
            .state()
            .file_picker
            .as_ref()
            .expect("open")
            .body()
            .cursor(),
        None,
        "the target is not Files{{svg,png}}"
    );
}

#[test]
fn a_browse_pick_lands_in_the_draft_as_the_stored_name_and_is_not_a_save() {
    let (_dir, mut harness) = editor_over("ae-browse-round");
    open_icon_popup(&mut harness, "document");
    click(&mut harness, "Browse…");

    let at = picker_row_point(&harness, "logo.svg");
    click_at(&mut harness, at);
    click(&mut harness, "Select File");

    // The answer was addressed: the shell ran the verb on the frame the card answered, so there is
    // nothing left in the mailbox for a caller of `take_pending_pick`.
    assert!(
        harness.state_mut().take_pending_pick().is_none(),
        "the pick was still waiting for somebody else to come and take it"
    );
    assert!(harness.state().file_picker.is_none(), "the card closed");
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::ActionEditor(_))
        ),
        "the pick cost the user the card they were editing"
    );

    // The draft carries the **stored basename**, which is what `install_icon` returned — not the
    // picked path, and not the picked name (the copy is the engine's to name).
    let draft = card_draft(&harness);
    assert_eq!(
        draft.icon, "logo.svg",
        "the draft did not get the stored name"
    );
    // The preview can paint it: the bytes went to the cache with the name, which is the one thing
    // `prime` will not do for a name it has already seen as a miss.
    assert_eq!(
        Glyph::User("logo.svg".to_string()),
        zenman_ui::icons::glyph_for_action(&draft),
        "the preview would still paint the fallback"
    );
    // …and the card says so out loud: the preview box's a11y name is the glyph's label, so the
    // stored name is in the tree twice — the box, and the pane's row behind the closed card.
    assert_eq!(
        harness.query_all_by_label("logo.svg").count(),
        2,
        "the preview box does not carry the stored name"
    );
    // The copy is in the engine's store, beside `config.json`.
    let stored = harness.state().session.paths().icons_dir().join("logo.svg");
    assert!(stored.is_file(), "no copy at {}", stored.display());
    // …and the row in the config still has the old glyph: a pick is a preview.
    assert_eq!(
        harness.state().session.custom_actions()[0].icon,
        "document",
        "the pick saved the action"
    );
    // Save is the user's, and it writes the name the engine minted.
    click(&mut harness, "Save");
    assert_eq!(
        harness.state().session.custom_actions()[0].icon,
        "logo.svg",
        "Save did not persist the picked icon"
    );
}

#[test]
fn a_refused_icon_toasts_and_leaves_the_draft_exactly_as_it_was() {
    // Two refusals, both the *engine's*: the target cannot mute a row whose extension is an
    // icon's, so a lying file and an over-cap one reach `install_icon` and come back as toasts in
    // the action editor's own words — and the draft keeps the glyph it had.
    let (_dir, mut harness) = editor_over("ae-browse-bad");
    for (row, why) in [("bad.svg", "icon format"), ("big.svg", "icon bytes")] {
        open_icon_popup(&mut harness, "document");
        click(&mut harness, "Browse…");
        let at = picker_row_point(&harness, row);
        click_at(&mut harness, at);
        click(&mut harness, "Select File");
        let toasts: Vec<String> = harness
            .state()
            .notices
            .queued()
            .iter()
            .map(|n| n.text.clone())
            .collect();
        assert!(
            toasts
                .iter()
                .any(|t| t.starts_with("action: ") && t.contains(why)),
            "{row} was refused without a toast in the editor's words: {toasts:?}"
        );
        assert_eq!(
            card_draft(&harness).icon,
            "document",
            "the refusal of {row} moved the draft"
        );
        assert!(
            harness.state().file_picker.is_none(),
            "the refusal left the card up"
        );
    }
    assert!(
        !harness.state().session.paths().icons_dir().exists(),
        "a refused pick still copied the file into the store"
    );
}

#[test]
fn cancelling_the_picker_leaves_the_draft_alone_and_owes_no_answer() {
    let (_dir, mut harness) = editor_over("ae-browse-cancel");
    open_icon_popup(&mut harness, "document");
    click(&mut harness, "Browse…");
    assert!(harness.state().file_picker.is_some());

    press_key(&mut harness, egui::Key::Escape);
    // <kbd>Escape</kbd> belongs to the topmost card (`escape_first`), so the editor is still up —
    // and it is up with the draft it had, because a cancelled pick is not an answer.
    assert!(
        harness.state().file_picker.is_none(),
        "Escape did not close the picker"
    );
    assert_eq!(card_draft(&harness).icon, "document");
    assert!(
        harness.state().pending_pick.is_none(),
        "a cancelled pick left an answer behind"
    );
    // And nothing was copied: a cancelled pick is not an answer, and the owner goes with the card
    // (`deliver_picks` clears it once there is neither a picker nor a pending answer), so the next
    // `Browse…` — for this card or any other — starts from nothing.
    assert!(
        !harness.state().session.paths().icons_dir().exists(),
        "a cancelled pick copied a file"
    );
}

#[test]
fn enter_over_the_picker_walks_its_bar_and_saves_nothing() {
    // The keystroke belongs to the card on top. Before the mute, the editor's unconditional
    // <kbd>Enter</kbd> read ate the commit meant for the picker's address bar — and
    // <kbd>Enter</kbd> *saves*, so typing a path quietly wrote the action underneath.
    let (dir, mut harness) = editor_over("ae-enter-muted");
    if let Some(Dialog::ActionEditor(card)) = harness.state_mut().dialogs.active_mut() {
        // Dirty on purpose: this is the state in which a stolen <kbd>Enter</kbd> would write.
        card.draft.name = "Renamed".to_string();
    }
    harness.run();
    open_icon_popup(&mut harness, "document");
    click(&mut harness, "Browse…");
    harness
        .state_mut()
        .file_picker
        .as_mut()
        .expect("the picker is open")
        .body_mut()
        .open_address();
    harness.step();
    harness.step();
    for c in dir.join("sub").display().to_string().chars() {
        harness
            .input_mut()
            .events
            .push(egui::Event::Text(c.to_string()));
        harness.run();
    }
    press_key(&mut harness, egui::Key::Enter);

    let shown = harness
        .state()
        .file_picker
        .as_ref()
        .expect("the picker is still open")
        .dir()
        .clone();
    assert_eq!(
        shown,
        fs_path(&dir.join("sub")),
        "<kbd>Enter</kbd> did not reach the picker's bar"
    );
    assert_eq!(
        harness.state().session.custom_actions()[0].name,
        "Echo",
        "the card under the picker saved itself"
    );
}

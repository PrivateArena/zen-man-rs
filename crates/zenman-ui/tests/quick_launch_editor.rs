//! The Quick Launch editor card (`docs/quick-launch-plan.md` §5) and the picker it reuses (§6).
//!
//! What this file owns, and nothing else does:
//!
//! * **the write is the engine's**: Save goes through `Session::{add,update}_quick_launch`, so the
//!   assertion is on `Session::quick_launch()` — the config the drawer will read — and never on a
//!   painted row (the drawer itself is a later stage);
//! * **the row index is the shell's**: a card opened on a *new* row adopts the index its first Save
//!   created, so its second Save updates that row instead of appending a copy of it;
//! * **the card survives its own Save** — the action editor's rule — and the only thing that closes
//!   it is <kbd>Escape</kbd>/Cancel/✕, whose answer is the plain `Choice::Cancel` dismissal;
//! * **both `Browse…` buttons are routing**: each opens the shell's own picker over its own target
//!   (`Files{[]}` for the path, `Files{svg,png}` for the icon), the answer is addressed to this card
//!   and no other, a path pick lands as a *string* in `draft.path`, and an icon pick lands as the
//!   **stored name** the engine minted — neither is a save.
//!
//! The keystrokes are real where a click can carry them (`tests/action_editor.rs`'s shape); the text
//! boxes are filled through the open card's draft, because this fork's `TextEdit` surfaces no
//! accessible name once it holds text, so no label can put a caret in one.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use egui::{Key, Pos2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::session::{Session, SessionPaths};
use zenman_core::store::config::{LayoutMode, PaneSlot, QuickLaunch, ZenConfig};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::file_picker::PickerTarget;
use zenman_ui::dialogs::{Answer, Dialog, QuickLaunchEditor};
use zenman_ui::state::panes_for;

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// A fixture folder the picker can be aimed at, and the pane can list:
///
/// ```text
/// <dir>/       logo.svg  notes.txt  bin/xterm
/// ```
///
/// `logo.svg` is the smallest honest SVG — the engine sniffs the bytes, so a file that only *looks*
/// like an icon would be refused and prove nothing. `bin/` is the folder a path pick opens on:
/// deliberately **not** the pane's own folder, so a test can tell `initial = parent(draft.path)`
/// from the shell's default. `xterm` has no extension at all, which is the case `Files{exts: &[]}`
/// exists for — a program is not required to be named like one.
fn tree(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    common::remove_tree(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("fixture directory");
    std::fs::write(
        dir.join("logo.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    )
    .expect("fixture icon");
    std::fs::write(dir.join("notes.txt"), "text\n").expect("fixture text");
    std::fs::write(dir.join("bin/xterm"), "#!/bin/sh\necho xterm\n").expect("fixture program");
    dir
}

/// A session whose data directory sits **inside** the fixture tree, so [`tree`]'s delete takes the
/// icon store with it. [`common::session`] keeps its data directory beside the tree, not under it,
/// and a stored icon name that survives a run makes the next one answer `logo-2.svg` — a name the
/// assertion cannot spell. Everything else is the shared fixture's `Env` and the same bounded
/// database retry.
fn session(tag: &str) -> Session {
    let dir = scratch(tag).join("data");
    std::fs::create_dir_all(&dir).expect("fixture directory");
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
        std::sync::Arc::new(common::NoDesktopEnv::new()),
        ZenConfig::default().limits(),
    )
    .expect("a session opens over a fresh directory");
    session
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

/// A shell with one pane on the fixture folder and the card already open on `id` (plan §9: the
/// row's address, which is why a test can hand the card a row without a session behind it).
fn card_over(tag: &str, id: Option<String>, entry: QuickLaunch) -> (PathBuf, ZenApp) {
    let dir = tree(tag);
    let mut app = app_over(&dir, session(tag));
    app.open_quick_launch_editor(id, entry);
    (dir, app)
}

/// The id the tests hand a card opened on a stored row, when no engine has minted one — the card
/// addresses whatever row this names, and these tests never need the row to exist.
fn row_id(which: &str) -> Option<String> {
    Some(which.to_string())
}

/// A stored row / draft with **no id**: `Session::add_quick_launch` mints one, so what the card
/// is handed and what the config ends up with differ only in a number no assertion here may
/// depend on. Compare through [`without_ids`].
fn entry(name: &str, path: &str) -> QuickLaunch {
    QuickLaunch {
        id: String::new(),
        name: name.to_string(),
        path: path.to_string(),
        icon: String::new(),
    }
}

/// The stored rows with their minted ids blanked, for the assertions about *content*.
fn without_ids(rows: &[QuickLaunch]) -> Vec<QuickLaunch> {
    rows.iter()
        .map(|row| QuickLaunch {
            id: String::new(),
            ..row.clone()
        })
        .collect()
}

/// The real frame loop (`logic` then `ui`, as `apps/zenman` does), with the accessibility check on:
/// the two `Browse…` buttons, the glyph preview and the dismissal rows all carry their own names.
fn card_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .with_max_steps(64)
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

/// The frame loop with the card as its *only* surface, and a mailbox for the answers it produces.
///
/// `ZenApp::ui` shows the card and routes its answer in one breath, so a test that wants to see the
/// [`Answer`] — and the dismissal is the card's only one — has to draw the card itself. This is the
/// same `Dialogs::show` + `ZenApp::answer` pair the frame runs, with the answer copied out on its
/// way through; the picker tests cannot use it (the picker is drawn by `ZenApp::ui` alone).
fn answer_harness(app: ZenApp, sink: Arc<Mutex<Vec<Answer>>>) -> Harness<'static, ZenApp> {
    Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .with_max_steps(64)
        .with_accessibility_check(false)
        .with_context_setup(|ctx| {
            egui_extras::install_image_loaders(ctx);
            zenman_ui::theme::fonts::install(ctx);
            zenman_ui::theme::apply(ctx, zenman_core::store::config::ThemeMode::Dark);
        })
        .build_ui_state(
            move |ui, app| {
                app.logic(ui.ctx());
                let tokens = app.tokens;
                for answer in app.dialogs.show(ui, &tokens) {
                    sink.lock().expect("not poisoned").push(answer.clone());
                    app.answer(answer);
                }
            },
            app,
        )
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..4 {
        harness.run();
    }
}

fn click_label(harness: &mut Harness<'static, ZenApp>, label: &str) {
    harness.get_by_label(label).click();
    settle(harness);
}

/// One real click (press frame, release frame) at a point — for the two `Browse…` buttons, which
/// share one accessible name by design, and for the picker's rows, which the pane behind the card
/// paints too.
fn click_at(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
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

fn press_key(harness: &mut Harness<'static, ZenApp>, key: Key) {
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

/// The open card.
fn card<'h>(harness: &'h Harness<'static, ZenApp>) -> &'h QuickLaunchEditor {
    match harness.state().dialogs.active() {
        Some(Dialog::QuickLaunchEditor(card)) => card,
        other => panic!("no Quick Launch card is open, only {other:?}"),
    }
}

/// The open card's draft, filled the way the action editor's suite fills its own: the test's
/// stand-in for a user's keystrokes in the box.
fn edit_card(harness: &mut Harness<'static, ZenApp>, name: &str, path: &str) {
    match harness.state_mut().dialogs.active_mut() {
        Some(Dialog::QuickLaunchEditor(card)) => {
            card.draft.name = name.to_string();
            card.draft.path = path.to_string();
        }
        other => panic!("no Quick Launch card is open, only {other:?}"),
    }
    harness.run();
}

/// The rows the engine holds — the only assertion that says anything about a save.
fn stored(harness: &Harness<'static, ZenApp>) -> Vec<QuickLaunch> {
    harness.state().session.quick_launch()
}

fn toasts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|n| n.text.clone())
        .collect()
}

/// The two `Browse…` buttons, top first — which is their order in the card, since `Path` is the row
/// above `Icon`.
fn browse_points(harness: &Harness<'static, ZenApp>) -> Vec<Pos2> {
    let mut spots: Vec<(f32, Pos2)> = harness
        .query_all_by_label("Browse…")
        .map(|node| {
            let rect = node.rect();
            (rect.min.y, rect.center())
        })
        .collect();
    spots.sort_by(|a, b| a.0.total_cmp(&b.0));
    spots.into_iter().map(|(_, at)| at).collect()
}

/// The point of one of the picker's rows. The pane behind the card lists the same folder the icon
/// pick opens on, so a basename is painted twice and the label is a coin flip: the card's row is
/// the one that starts further right, past the picker's own sidebar.
fn picker_row_point(harness: &Harness<'static, ZenApp>, label: &str) -> Pos2 {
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

fn shown_dir(harness: &Harness<'static, ZenApp>) -> FsPath {
    harness
        .state()
        .file_picker
        .as_ref()
        .expect("the picker is open")
        .dir()
        .clone()
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

// ------------------------------------------------------------------------------- opening and saving

#[test]
fn the_card_opens_on_a_new_row_and_says_so() {
    let (_dir, app) = card_over("ql-open", None, QuickLaunch::default());
    assert!(
        app.dialogs.is_open(),
        "open_quick_launch_editor opened nothing"
    );
    let harness = card_harness(app);
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::QuickLaunchEditor(_))
        ),
        "the card is not the dialog that is open"
    );
    assert_eq!(card(&harness).id, None, "a new row has no id yet");
    assert!(!card(&harness).saved);
    // The title says which of the two cards this is, and the ✕ is the shell's own.
    let _ = harness.get_by_label("New quick launch");
    let _ = harness.get_by_label("Close (Escape)");
    // The three fields the plan names, each with its `Browse…` where it needs one.
    let _ = harness.get_by_label("NAME");
    let _ = harness.get_by_label("PATH");
    let _ = harness.get_by_label("ICON");
    assert_eq!(
        browse_points(&harness).len(),
        2,
        "the card does not offer exactly the two picks"
    );
}

#[test]
fn a_second_card_is_refused_the_way_the_action_editor_refuses_one() {
    let (_dir, mut app) = card_over("ql-busy", None, QuickLaunch::default());
    app.open_quick_launch_editor(row_id("second-row"), entry("Second", "/bin/false"));
    let texts: Vec<String> = app
        .notices
        .queued()
        .iter()
        .map(|n| n.text.clone())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t == "quick launch editor: a dialog is already open"),
        "the refusal was silent or in the wrong words: {texts:?}"
    );
    // …and the card that was already up is the one that stayed: nothing was replaced.
    let Some(Dialog::QuickLaunchEditor(open)) = app.dialogs.active() else {
        panic!("the refusal left some other dialog in the stack")
    };
    assert_eq!(
        open.id, None,
        "the second card replaced the first one's draft and address"
    );
}

#[test]
fn save_appends_a_row_the_drawer_will_read_and_trims_the_draft() {
    let (_dir, app) = card_over("ql-save", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    edit_card(&mut harness, "  Terminal  ", "  /usr/bin/xterm  ");
    click_label(&mut harness, "Save");
    let rows = stored(&harness);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        without_ids(&rows),
        vec![entry("Terminal", "/usr/bin/xterm")],
        "the engine kept the untrimmed field, or lost a field altogether"
    );
    // It reached the *file*, not just the in-memory config (`save_action` proves the same way).
    let reloaded = harness
        .state()
        .session
        .workspace_service()
        .reload()
        .expect("re-read");
    assert_eq!(reloaded.quick_launch, rows, "the save was in memory only");
    assert!(
        toasts(&harness)
            .iter()
            .any(|t| t.contains("quick launch saved")),
        "the save was silent: {:?}",
        toasts(&harness)
    );
    // The card stays open over its own save, and now writes the row the engine created.
    assert!(
        harness.state().dialogs.is_open(),
        "the card closed on its own save, taking the draft with it"
    );
    assert_eq!(
        card(&harness).id,
        Some(stored(&harness)[0].id.clone()),
        "the card lost the row it just created"
    );
    assert!(card(&harness).saved);
    assert!(!card(&harness).dirty(), "a fresh save is not unsaved work");
}

#[test]
fn a_whitespace_name_is_refused_and_grows_nothing() {
    let (_dir, app) = card_over("ql-blank", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    edit_card(&mut harness, "   ", "/usr/bin/true");
    // The card can see the refusal coming and says so where the action editor says it: a line
    // under the fields, and a Save that does not answer.
    let _ = harness.get_by_label("a name is required");
    click_label(&mut harness, "Save");
    assert!(
        stored(&harness).is_empty(),
        "a row with no name was written: {:?}",
        stored(&harness)
    );
    assert!(
        harness.state().dialogs.is_open(),
        "a refused save cost the user the draft"
    );
    // …and the half the card cannot see: the same draft handed to the shell's seam, which trims it
    // down to what `ZenConfig::validate` refuses. The engine is the authority, not the widget.
    let saved = harness
        .state_mut()
        .save_quick_launch(None, entry("   ", "/usr/bin/true"));
    assert!(saved.is_none(), "the engine accepted a row called nothing");
    assert!(
        stored(&harness).is_empty(),
        "the refusal still appended a row"
    );
    assert!(
        toasts(&harness)
            .iter()
            .any(|t| t.starts_with("quick launch: ")),
        "the refusal was silent or in another feature's words: {:?}",
        toasts(&harness)
    );
}

/// Plan §11's card-side half of the program rule, which is the whole reason the rule is in two
/// places: `bin/x` is a shape the engine refuses on the *click*, and a card that lets it save makes
/// the user discover that later. The refusal is therefore inline (the same line-and-disabled-Save
/// idiom as the blank fields) and nothing is written.
#[test]
fn a_relative_program_is_refused_inline_and_saves_nothing() {
    let (_dir, app) = card_over("ql-shape-relative", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    edit_card(&mut harness, "Terminal", "bin/x");
    // The line names the rule rather than the rejection, because the box already says no.
    let _ = harness.get_by_label("the program is an absolute path, a ~ path, or a name on PATH");
    assert!(
        !card(&harness).validate().is_empty(),
        "a card that can see the mistake still calls the draft good"
    );
    click_label(&mut harness, "Save");
    assert!(
        stored(&harness).is_empty(),
        "a program the engine will refuse was written: {:?}",
        stored(&harness)
    );
    assert!(
        harness.state().dialogs.is_open(),
        "the inline refusal closed the card on the user's draft"
    );
    let said = toasts(&harness);
    assert!(
        !said.iter().any(|t| t.contains("saved")),
        "a write that did not happen was announced anyway: {said:?}"
    );
}

/// …and the three shapes `Session::resolve_program` does answer for are all accepted here, without
/// the card asking the filesystem about any of them: `~/bin/tool` is a legal row on a machine that
/// has not got the file yet, and `firefox` is a legal row wherever `PATH` says so.
#[test]
fn the_three_shapes_of_a_program_the_engine_answers_for_are_saved() {
    for (tag, path) in [
        ("ql-shape-abs", "/usr/bin/x"),
        ("ql-shape-home-t", "~/bin/tool"),
        ("ql-shape-name", "firefox"),
    ] {
        let (_dir, app) = card_over(tag, None, QuickLaunch::default());
        let mut harness = card_harness(app);
        edit_card(&mut harness, "Terminal", path);
        assert!(
            card(&harness).validate().is_empty(),
            "{path} is a shape the engine takes, and the card says otherwise: {:?}",
            card(&harness).validate()
        );
        click_label(&mut harness, "Save");
        assert_eq!(
            without_ids(&stored(&harness)),
            vec![entry("Terminal", path)],
            "{path} did not reach the config"
        );
    }
}

#[test]
fn enter_saves() {
    let (_dir, app) = card_over("ql-enter", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    edit_card(&mut harness, "Terminal", "/usr/bin/xterm");
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        without_ids(&stored(&harness)),
        vec![entry("Terminal", "/usr/bin/xterm")],
        "<kbd>Enter</kbd> did not save"
    );
    assert!(harness.state().dialogs.is_open());
    assert_eq!(
        card(&harness).id,
        Some(stored(&harness)[0].id.clone()),
        "<kbd>Enter</kbd> saved and the card lost its row"
    );
}

#[test]
fn a_second_save_updates_the_row_and_a_reopened_card_writes_the_same_one() {
    let (_dir, app) = card_over("ql-twice", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    edit_card(&mut harness, "Terminal", "/usr/bin/xterm");
    click_label(&mut harness, "Save");
    assert_eq!(stored(&harness).len(), 1);
    // Same card, changed draft, Save again: the id it adopted is what makes this an update.
    edit_card(&mut harness, "Xterm", "/usr/bin/xterm");
    click_label(&mut harness, "Save");
    let rows = stored(&harness);
    assert_eq!(rows.len(), 1, "the second Save appended: {rows:?}");
    assert_eq!(rows[0].name, "Xterm");

    // Cancel closes the card and writes nothing: the row keeps the name the last Save gave it.
    click_label(&mut harness, "Cancel");
    assert!(
        !harness.state().dialogs.is_open(),
        "Cancel left the card up"
    );
    assert_eq!(stored(&harness).len(), 1);

    // Re-opened *on the row*, the card starts saved and the first Save replaces it. Same session,
    // because the row the drawer will click belongs to it: a fresh `Session` starts from the config
    // its caller hands `Session::open`, not from the file on disk.
    let stored_row = harness.state().session.quick_launch()[0].clone();
    let reopened = stored_row.id.clone();
    harness
        .state_mut()
        .open_quick_launch_editor(Some(reopened.clone()), stored_row);
    settle(&mut harness);
    assert_eq!(card(&harness).id, Some(reopened));
    assert!(card(&harness).saved, "a reopened card read as a new row");
    let _ = harness.get_by_label("Edit quick launch");
    edit_card(&mut harness, "Xterm 2", "/usr/bin/xterm");
    click_label(&mut harness, "Save");
    let rows = stored(&harness);
    assert_eq!(rows.len(), 1, "the reopened card appended: {rows:?}");
    assert_eq!(rows[0].name, "Xterm 2");
}

#[test]
fn escape_is_the_only_key_that_closes_and_its_answer_is_a_plain_cancel() {
    let (_dir, app) = card_over("ql-escape", None, QuickLaunch::default());
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut harness = answer_harness(app, sink.clone());
    assert!(harness.state().dialogs.is_open());
    press_key(&mut harness, Key::Escape);
    assert!(
        !harness.state().dialogs.is_open(),
        "<kbd>Escape</kbd> did not close the card"
    );
    let answers = sink.lock().expect("not poisoned").clone();
    assert_eq!(
        answers,
        vec![Answer::Button {
            kind: zenman_ui::dialogs::DialogKind::QuickLaunch {
                slot: PaneSlot::Left
            },
            choice: zenman_ui::dialogs::Choice::Cancel,
        }],
        "the card's dismissal is not the answer the plan names"
    );
    assert!(stored(&harness).is_empty(), "closing wrote a row");
}

#[test]
fn the_close_button_is_escape_by_another_name() {
    let (_dir, app) = card_over("ql-close", None, QuickLaunch::default());
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut harness = answer_harness(app, sink.clone());
    harness.get_by_label("Close (Escape)").click();
    settle(&mut harness);
    assert!(!harness.state().dialogs.is_open());
    assert_eq!(
        sink.lock().expect("not poisoned").len(),
        1,
        "the ✕ answered twice, or not at all"
    );
}

// ---------------------------------------------------------------------------- the two `Browse…`

#[test]
fn each_browse_button_opens_the_picker_over_its_own_target() {
    let program = scratch("ql-browse-target").join("bin/xterm");
    let (dir, app) = card_over(
        "ql-browse-target",
        None,
        entry("Terminal", &program.display().to_string()),
    );
    let mut harness = card_harness(app);
    let spots = browse_points(&harness);
    assert_eq!(spots.len(), 2, "the card does not offer two picks");

    // The Path row's button, the upper one: no filter, and the folder the draft names.
    click_at(&mut harness, spots[0]);
    assert!(
        harness.state().file_picker.is_some(),
        "the Path `Browse…` opened no picker"
    );
    assert!(
        matches!(
            harness
                .state()
                .file_picker
                .as_ref()
                .expect("open")
                .target(),
            PickerTarget::Files { exts } if exts.is_empty()
        ),
        "the path pick is not aimed at any file"
    );
    assert_eq!(
        shown_dir(&harness),
        fs_path(&dir.join("bin")),
        "the path pick did not open beside the draft's path"
    );
    // The card it opened over is untouched: asking for a pick is not an answer.
    assert_eq!(card(&harness).draft.name, "Terminal");
    assert!(
        stored(&harness).is_empty(),
        "asking for a pick saved the row"
    );

    // <kbd>Escape</kbd> belongs to the picker (`escape_first`), and the card survives it.
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().file_picker.is_none(),
        "<kbd>Escape</kbd> did not close the picker"
    );
    assert!(
        harness.state().dialogs.is_open(),
        "the picker's <kbd>Escape</kbd> cost the user the card"
    );

    // The Icon row's button, the lower one: the two formats the store sniffs, over the pane.
    click_at(&mut harness, spots[1]);
    let exts: Vec<&str> = harness
        .state()
        .file_picker
        .as_ref()
        .expect("the icon pick opened")
        .target()
        .exts()
        .expect("a Files target")
        .to_vec();
    assert_eq!(exts, vec!["svg", "png"], "the icon pick is unfiltered");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&dir),
        "the icon pick did not open over the pane behind the card"
    );
}

#[test]
fn a_path_pick_lands_in_the_draft_as_the_string_the_config_keeps() {
    let (dir, app) = card_over("ql-pick-path", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    let pick = browse_points(&harness)[0];
    click_at(&mut harness, pick);
    // The picker opened over the pane's folder: the draft had no path to be beside.
    assert_eq!(shown_dir(&harness), fs_path(&dir));
    // Walk into `bin` — one click, the picker's own rule — and answer with the program inside.
    let bin = picker_row_point(&harness, "bin");
    click_at(&mut harness, bin);
    assert_eq!(shown_dir(&harness), fs_path(&dir.join("bin")));
    let at = picker_row_point(&harness, "xterm");
    click_at(&mut harness, at);
    click_label(&mut harness, "Select File");

    let program = dir.join("bin").join("xterm");
    assert_eq!(
        card(&harness).draft.path,
        program.display().to_string(),
        "the pick did not land in the draft"
    );
    assert!(
        harness.state().file_picker.is_none(),
        "the answered picker stayed up"
    );
    assert!(
        harness.state_mut().take_pending_pick().is_none(),
        "the pick was still waiting for somebody else to come and take it"
    );
    assert!(
        stored(&harness).is_empty(),
        "a pick is not a save: {:?}",
        stored(&harness)
    );
    // …and Save now writes the path the picker chose, trimmed and all.
    let picked = card(&harness).draft.path.clone();
    edit_card(&mut harness, "Terminal", &picked);
    click_label(&mut harness, "Save");
    assert_eq!(
        without_ids(&stored(&harness)),
        vec![entry("Terminal", &program.display().to_string())]
    );
}

#[test]
fn an_icon_pick_lands_in_the_draft_as_the_stored_name_and_is_not_a_save() {
    let (dir, app) = card_over("ql-pick-icon", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    let pick = browse_points(&harness)[1];
    click_at(&mut harness, pick);
    assert_eq!(shown_dir(&harness), fs_path(&dir));
    let at = picker_row_point(&harness, "logo.svg");
    click_at(&mut harness, at);
    click_label(&mut harness, "Select File");

    let name = card(&harness).draft.icon.clone();
    assert!(
        name.ends_with(".svg") || name.ends_with(".png"),
        "the draft got {name:?}, which is not a stored icon name"
    );
    assert_eq!(
        name, "logo.svg",
        "the draft got the picked path, not the stored name"
    );
    assert!(
        !name.contains('/') || name == dir.join("logo.svg").display().to_string(),
        "the draft got a path: {name}"
    );
    // The copy is in the engine's store, beside `config.json`, and it is the file the preview paints.
    let copy = harness.state().session.paths().icons_dir().join(&name);
    assert!(copy.is_file(), "no copy at {}", copy.display());
    assert_eq!(
        zenman_ui::icons::glyph_for_quick_launch(&card(&harness).draft),
        zenman_ui::icons::Glyph::User(name.clone()),
        "the preview would still paint the drawer's default glyph"
    );
    assert!(
        stored(&harness).is_empty(),
        "the pick saved the row: {:?}",
        stored(&harness)
    );
    // Save is the user's, and it writes the name the engine minted.
    edit_card(&mut harness, "Terminal", "/usr/bin/xterm");
    click_label(&mut harness, "Save");
    assert_eq!(stored(&harness)[0].icon, name, "Save lost the picked icon");
}

#[test]
fn a_refused_icon_toasts_in_the_quick_launch_words_and_leaves_the_draft_alone() {
    // `notes.txt` is not an icon: the target mutes the row, so it cannot even be selected — the
    // refusal this test proves is the engine's, from a file whose extension is a lie.
    let tag = "ql-pick-bad";
    let dir = tree(tag);
    std::fs::write(dir.join("lie.svg"), "a text file wearing an icon's name\n").expect("fixture");
    let mut app = app_over(&dir, session(tag));
    app.open_quick_launch_editor(None, QuickLaunch::default());
    let mut harness = card_harness(app);
    let pick = browse_points(&harness)[1];
    click_at(&mut harness, pick);
    let lie = picker_row_point(&harness, "lie.svg");
    click_at(&mut harness, lie);
    click_label(&mut harness, "Select File");
    assert!(
        card(&harness).draft.icon.is_empty(),
        "a refused pick moved the draft"
    );
    assert!(
        toasts(&harness)
            .iter()
            .any(|t| t.starts_with("quick launch: ")),
        "the refusal was silent or in the action editor's words: {:?}",
        toasts(&harness)
    );
    assert!(
        !harness.state().session.paths().icons_dir().exists(),
        "a refused pick still copied the file into the store"
    );
}

#[test]
fn cancelling_a_pick_leaves_the_draft_alone_and_owes_no_answer() {
    let (_dir, app) = card_over("ql-pick-cancel", None, QuickLaunch::default());
    let mut harness = card_harness(app);
    let pick = browse_points(&harness)[0];
    click_at(&mut harness, pick);
    assert!(harness.state().file_picker.is_some());
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().dialogs.is_open(),
        "the picker's <kbd>Escape</kbd> closed the card"
    );
    assert!(
        card(&harness).draft.path.is_empty(),
        "a cancelled pick wrote"
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "a cancelled pick left an answer behind"
    );
}

#[test]
fn enter_over_the_picker_walks_its_bar_and_saves_nothing() {
    // The keystroke belongs to the card on top. Without the mute, the card's unconditional
    // <kbd>Enter</kbd> read would eat the commit meant for the picker's address bar — and
    // <kbd>Enter</kbd> *saves*, so typing a path would quietly write a Quick Launch row underneath.
    let (dir, app) = card_over("ql-enter-muted", None, entry("Terminal", "/usr/bin/xterm"));
    let mut harness = card_harness(app);
    let pick = browse_points(&harness)[0];
    click_at(&mut harness, pick);
    harness
        .state_mut()
        .file_picker
        .as_mut()
        .expect("the picker is open")
        .body_mut()
        .open_address();
    harness.step();
    harness.step();
    for c in dir.join("bin").display().to_string().chars() {
        harness
            .input_mut()
            .events
            .push(egui::Event::Text(c.to_string()));
        harness.run();
    }
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&dir.join("bin")),
        "<kbd>Enter</kbd> did not reach the picker's bar"
    );
    assert!(
        stored(&harness).is_empty(),
        "the card under the picker saved itself"
    );
}

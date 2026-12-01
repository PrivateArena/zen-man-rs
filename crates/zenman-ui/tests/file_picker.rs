//! Step 3a of `.scratch/PLAN_file-picker.md`: the file/folder **picker**.
//!
//! What this file owns, and nothing else does:
//!
//! * the picker opens over a directory of its own, lists it, and walks it — **one click** enters a
//!   folder row (the deliberate deviation from the pane's click semantics, and the reason the whole
//!   suite is here rather than in `file_pane.rs`); a **double**-click enters it *once* and answers
//!   nothing (the second release lands on the new listing, not on the row the user pointed at);
//! * the `..` row walks out, the address bar walks anywhere, and a *refused* address is an error line
//!   beside a listing that did not disappear — re-committing the shown folder clears that line;
//! * the target decides what is a pick: `Files{exts}` mutes and refuses what it will not take,
//!   `Folder` answers with the folder the bar shows, and a symlink to a folder walks like one;
//! * the answer lands in [`ZenApp::take_pending_pick`] for a pick the shell does not own — including
//!   over an open action editor, whose draft that answer must not touch — and Cancel lands nothing;
//! * **the regression the placement exists for**: a picker opened while a dialog is up does not
//!   replace that dialog, and the <kbd>Escape</kbd>s close the surfaces in the right order — the
//!   address field first, then the picker, then the card underneath;
//! * the star writes a favourite **through the shell** — the body never touches config — and it
//!   rides **on** the address bar's line, which is checked by rect, not by a label click.
//!
//! The IO is the *test's* (rule 7): the fixture is built with `std::fs`, and every listing the
//! picker shows comes from the session's own `DirService`.
//!
//! The accessibility check rides along on **every** test and every settled frame. The
//! hand-painted rows, the sidebar, the footer and the star all carry a `widget_info` name, and so
//! do the two text fields (the address field through its `hint_text`, the Save name box through
//! its `widget_info` label) — which is why nothing here needs the check switched off, unlike
//! `tests/dialogs.rs` (whose prompt field has neither). Where a passing check would prove less
//! than the defect needs — the star's *placement* — the test compares rects instead: a label
//! click lands on the star wherever it happens to be painted.

mod common;

use std::path::{Path, PathBuf};

use egui::{Key, Pos2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::Dialog;
use zenman_ui::dialogs::file_picker::FilePicker;
use zenman_ui::state::panes_for;
use zenman_ui::widgets::file_browser::PickerTarget;

/// Every fixture of this binary lives under cargo's own scratch directory, like `common` does.
fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// The tree every test here runs on:
///
/// ```text
/// <scratch>/zenman-ui-fixture-<tag>/
///   pane/          pane-only.txt          (the shell's tab, behind the card)
///   pick/          alpha/one.txt  beta/  icon.svg  notes.txt
///   other/         deep.md
/// ```
///
/// The three directory names are deliberately unlike each other *and* unlike the listing the pane
/// shows, so a test reaches a list row by bare label. Since the review the *sidebar* rows carry
/// qualified accessible names ("`alpha` (recent folder)", "(recent file)", "(bookmark)"), so a
/// recents row never collides with the list row or the crumb chip of the same basename; what is
/// left are the collisions a label genuinely cannot break — the pane behind the card painting its
/// own `alpha` (`a_name_the_pane_shares_is_still_clickable_by_point` is that deliberate case), and
/// a breadcrumb chip sharing a name with a list row — and those are what the point helpers below
/// exist for.
fn tree(tag: &str) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    for dir in ["pane", "pick/alpha", "pick/beta", "other"] {
        std::fs::create_dir_all(root.join(dir)).expect("fixture directory");
    }
    for file in [
        "pane/pane-only.txt",
        "pick/alpha/one.txt",
        "pick/icon.svg",
        "pick/notes.txt",
        "other/deep.md",
    ] {
        std::fs::write(root.join(file), format!("{file}\n")).expect("fixture file");
    }
    root
}

/// A directory of `n` plain `.txt` rows under `<root>/<name>`, for the paging tests (the engine's
/// own page is 200 rows, `state::DEFAULT_PAGE_SIZE`).
fn many_rows(root: &Path, name: &str, n: usize) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("fixture directory");
    for ix in 0..n {
        std::fs::write(dir.join(format!("row-{ix:04}.txt")), "x\n").expect("fixture file");
    }
    dir
}

/// A symlink to a directory: `lstat` reports it as `is_dir: false` (`services/dirs.rs`), which is
/// the shape the body walks anyway (`is_walkable`). `std::os::unix::fs::symlink` is the pattern the
/// other suites use (`zenman-core/tests/contract.rs`).
#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

/// A shell with one pane on `<root>/pane`, and the picker open on `<root>/pick` (or wherever the
/// test asks). Builds the fixture tree first.
fn harness_with_picker(
    tag: &str,
    target: PickerTarget,
    initial: Option<&Path>,
) -> Harness<'static, ZenApp> {
    tree(tag);
    picker_harness(tag, target, initial)
}

/// [`harness_with_picker`] without the fixture build, for the tests that stage their own tree.
fn picker_harness(
    tag: &str,
    target: PickerTarget,
    initial: Option<&Path>,
) -> Harness<'static, ZenApp> {
    let root = scratch(tag);
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    let start = initial
        .map(<Path>::to_path_buf)
        .unwrap_or_else(|| root.join("pick"));
    // No shell owner: the *test* is the caller here, and takes the answer back itself with
    // `take_pending_pick` (the pick the shell answers for itself is the Icon `Browse…`, whose
    // round trip is proven in `tests/action_editor.rs`).
    app.open_file_picker(None, target, Some(fs_path(&start)));
    build(app)
}

/// The picker suite's harness: the real frame loop (`logic` then `ui`, as `apps/zenman` does) at
/// a viewport that fits the card, with the accessibility check on (module doc).
fn build(app: ZenApp) -> Harness<'static, ZenApp> {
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

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..4 {
        harness.run();
    }
}

/// The open picker, or the test's failure.
fn picker<'h>(harness: &'h Harness<'static, ZenApp>) -> &'h FilePicker {
    harness
        .state()
        .file_picker
        .as_ref()
        .expect("the picker is open")
}

/// The folder the bar shows, as a `…/pick`-shaped tail a test can read in its failure message.
fn shown_dir(harness: &Harness<'static, ZenApp>) -> String {
    picker(harness).dir().to_string()
}

/// The rows the list holds, top to bottom.
fn rows(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    let body = picker(harness).body();
    (0..body.rows())
        .map(|ix| body.row_label(ix).unwrap_or_default())
        .collect()
}

fn click_label(harness: &mut Harness<'static, ZenApp>, label: &str) {
    harness.get_by_label(label).click();
    settle(harness);
}

/// One real click (press frame, release frame) at a point — for the frames where two nodes
/// genuinely share one accessible name (the pane behind the card paints the same basename, or a
/// breadcrumb chip does), so no label can single the target out.
fn click_at(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    click_no_settle(harness, at);
    settle(harness);
}

fn click_no_settle(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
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
}

/// Two real clicks at one point with the frames the user's wrist leaves between them: the first
/// release navigates, the next frame repaints, and the second release lands on the NEW listing at
/// the same pointer position — the exact shape a folder row's double-click has.
fn double_click_at(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    for _click in 0..2 {
        click_no_settle(harness, at);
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

fn press_key_with_chord(harness: &mut Harness<'static, ZenApp>, key: Key, ctrl: bool) {
    harness.input_mut().events.push(egui::Event::Key {
        modifiers: egui::Modifiers {
            ctrl,
            ..Default::default()
        },
        physical_key: None,
        key,
        pressed: true,
        repeat: false,
    });
    harness.run();
    settle(harness);
}

fn type_text(harness: &mut Harness<'static, ZenApp>, text: &str) {
    for c in text.chars() {
        harness
            .input_mut()
            .events
            .push(egui::Event::Text(c.to_string()));
        harness.run();
    }
}

/// The picker's own address field, opened the way the bar's pencil opens it (the free-space and
/// pencil nodes are named alike with the pane's bar, so the seam is the honest click target).
fn open_address(harness: &mut Harness<'static, ZenApp>) {
    if let Some(picker) = harness.state_mut().file_picker.as_mut() {
        picker.body_mut().open_address();
    } else {
        panic!("the picker is open when its address bar is clicked");
    }
    // One `step`, not `run`: the field takes focus on the frame it is allocated, and `run` would
    // settle past the frame the caret lands in.
    harness.step();
    harness.step();
}

/// A hard pull of the list's wheel, the way the paging tests reach (or leave) the bottom.
fn wheel(harness: &mut Harness<'static, ZenApp>, dy: f32) {
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::pos2(700.0, 500.0)));
    harness.input_mut().events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::Vec2::new(0.0, dy),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Default::default(),
    });
    harness.run();
}

// --------------------------------------------------------------------------------------- opening

#[test]
fn it_opens_at_the_given_directory_and_lists_it() {
    // The a11y check is on: every row of the picker's list is hand-painted, so this frame is the
    // proof that each of them carries a name (plan §9.2 step 8's rule).
    let harness = harness_with_picker("fp-open", PickerTarget::Files { exts: &[] }, None);
    let root = scratch("fp-open");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick")).to_string(),
        "the bar shows the directory it was opened on"
    );
    let listed = rows(&harness);
    // Row 0 is the walk-out row, then the engine's dirs-first order (`services/sort.rs`), never a
    // re-sort by this body.
    assert_eq!(
        listed,
        vec!["..", "alpha", "beta", "icon.svg", "notes.txt"],
        "the listing is the fixture's, with the `..` row on top"
    );
    // …and the same rows are in the widget tree, exactly once each — which is what a screen reader
    // reads out, and what `get_by_label` demands (a counted assert catches a *duplicate* name too,
    // which a `next().is_some()` read silently allowed).
    for label in ["..", "alpha", "icon.svg"] {
        assert_eq!(
            harness.query_all_by_label(label).count(),
            1,
            "row {label} is not painted exactly once"
        );
    }
}

// -------------------------------------------------------------------------------------- walking

#[test]
fn one_click_on_a_folder_row_enters_it() {
    let mut harness = harness_with_picker("fp-enter", PickerTarget::Folder, None);
    let root = scratch("fp-enter");
    click_label(&mut harness, "alpha");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/alpha")).to_string(),
        "a single click walked into the folder (the picker's deviation from the pane)"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "one.txt"],
        "and the list is the folder it walked into"
    );
    assert!(
        harness.state().file_picker.is_some(),
        "walking is not an answer: the card stays up"
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "and it owes no answer"
    );
}

#[test]
fn a_double_click_on_a_folder_row_walks_once_and_never_answers() {
    // The second release of a double-click lands on whatever the first release's navigation
    // painted at the same pointer position. Ungated, that release was an `Activate` on the NEW
    // listing — a `Picked("one.txt")` the user never asked for, in a target that takes any file.
    let mut harness = harness_with_picker("fp-dbl", PickerTarget::Files { exts: &[] }, None);
    let root = scratch("fp-dbl");
    let at = harness.get_by_label("alpha").rect().center();
    double_click_at(&mut harness, at);
    assert!(
        harness.state().file_picker.is_some(),
        "the double-click answered for a row the user never pointed at: {:?}",
        harness.state().pending_pick
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "walking owes no answer"
    );
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/alpha")).to_string(),
        "the first click walked, and only once (the second release did not walk again either)"
    );
    assert_eq!(rows(&harness), vec!["..", "one.txt"]);
}

#[test]
fn the_dot_dot_row_walks_up_one_level() {
    let root = tree("fp-up");
    let mut harness = harness_with_picker(
        "fp-up",
        PickerTarget::Folder,
        Some(&root.join("pick/alpha")),
    );
    assert_eq!(rows(&harness)[0], "..", "row 0 is the walk-out row");
    click_label(&mut harness, "..");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick")).to_string(),
        "the bar walked out"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "alpha", "beta", "icon.svg", "notes.txt"]
    );
}

#[test]
fn at_a_filesystem_root_there_is_no_dot_dot_row() {
    // `..` at `/` would be a row that navigates to itself; the row is not drawn at all.
    let harness = harness_with_picker("fp-root", PickerTarget::Folder, Some(Path::new("/")));
    let listed = rows(&harness);
    assert!(
        !listed.contains(&"..".to_string()),
        "the root's list still offers the walk-out row: {listed:?}"
    );
    // And the bar still shows the root it is on.
    assert_eq!(shown_dir(&harness), "/");
}

#[test]
fn a_typed_address_navigates_and_a_refused_one_keeps_the_listing() {
    let root = tree("fp-type");
    let mut harness = harness_with_picker(
        "fp-type",
        PickerTarget::Files { exts: &[] },
        Some(&root.join("pick")),
    );
    open_address(&mut harness);
    // The field opens holding the path it stands for, selected, so the first keystroke replaces it
    // (`breadcrumb::open`, Go's `input.select()`).
    type_text(
        &mut harness,
        &scratch("fp-type").join("other").display().to_string(),
    );
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("other")).to_string(),
        "the typed path was resolved and listed"
    );
    assert_eq!(rows(&harness), vec!["..", "deep.md"]);

    // Now a path that cannot be listed. The refusal is the error line; the listing on screen is the
    // one the user was looking at, not a blank card.
    open_address(&mut harness);
    type_text(&mut harness, "/definitely-not-here-3a");
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("other")).to_string(),
        "a refused address does not move the bar"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "deep.md"],
        "and it does not throw the listing away"
    );
    assert!(
        picker(&harness).body().error().is_some(),
        "and the reason is on the card, not in a toast"
    );

    // Re-committing the folder that is already shown — the field reopened holding it, Enter with
    // nothing typed — is the user's way of saying "forget the typo": the listing on screen is the
    // good one, so the red line goes with it (`goto`'s early return clears it).
    open_address(&mut harness);
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("other")).to_string()
    );
    assert!(
        picker(&harness).body().error().is_none(),
        "the error line survived a re-commit of the shown folder"
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_to_a_folder_walks_like_one() {
    // `lstat` reports a link to a directory as `is_dir: false` (`services/dirs.rs`), so a
    // `Folder` target left the row fully inert: not a file the target could take (it has no
    // extension), not a directory it could enter. The body's rule is that an extension-less
    // symlink walks; the page read is the arbiter of whether the link lies.
    let root = tree("fp-sym");
    symlink_dir(&root.join("other"), &root.join("pick/linkdir"));
    let mut harness = picker_harness("fp-sym", PickerTarget::Folder, None);
    assert!(
        rows(&harness).contains(&"linkdir".to_string()),
        "the symlink row is missing: {:?}",
        rows(&harness)
    );
    click_label(&mut harness, "linkdir");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/linkdir")).to_string(),
        "one click walked through the link"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "deep.md"],
        "and the listing is the folder the link points at"
    );
    assert!(
        harness.state().file_picker.is_some(),
        "walking is not an answer"
    );
}

// -------------------------------------------------------------------------------------- targets

#[test]
fn a_files_target_mutes_and_refuses_a_row_it_will_not_take() {
    let mut harness = harness_with_picker("fp-exts", PickerTarget::Files { exts: &["svg"] }, None);
    // The predicate the row painter and the footer share: `.txt` is not an icon.
    let accepted: Vec<String> = picker(&harness)
        .body()
        .entries()
        .iter()
        .filter(|e| !e.is_dir)
        .filter(|e| PickerTarget::Files { exts: &["svg"] }.accepts(e))
        .map(|e| e.name.clone())
        .collect();
    assert_eq!(accepted, vec!["icon.svg"], "only the .svg row is live");

    // A click on a muted row answers nothing and does not even move the cursor.
    click_label(&mut harness, "notes.txt");
    assert_eq!(
        picker(&harness).body().cursor(),
        None,
        "a refused row is inert: the cursor did not move"
    );
    assert!(harness.state().pending_pick.is_none());

    // A click on an allowed row moves the cursor, and the footer then has an answer.
    click_label(&mut harness, "icon.svg");
    assert_eq!(picker(&harness).body().cursor(), Some(3), "the .svg row");
    click_label(&mut harness, "Select File");
    assert!(harness.state().file_picker.is_none(), "the card closed");
    let picked = harness
        .state_mut()
        .take_pending_pick()
        .expect("the pick reached the shell");
    assert_eq!(
        picked.path,
        fs_path(&scratch("fp-exts").join("pick/icon.svg"))
    );
    assert_eq!(picked.name, None, "a `Files` answer is a path, not a name");
}

#[test]
fn a_folder_target_answers_with_the_folder_the_bar_shows() {
    let root = tree("fp-folder");
    let mut harness = harness_with_picker("fp-folder", PickerTarget::Folder, None);
    // Every file row is refused by a `Folder` target, so the rows the card offers are the walk.
    click_label(&mut harness, "icon.svg");
    assert_eq!(
        picker(&harness).body().cursor(),
        None,
        "a file is no answer"
    );
    click_label(&mut harness, "Select Folder");
    let picked = harness
        .state()
        .pending_pick
        .clone()
        .expect("the folder answer reached the shell");
    assert_eq!(picked.path, fs_path(&root.join("pick")));
}

#[test]
fn a_save_target_appends_the_extension_and_answers_with_a_name() {
    let root = tree("fp-save");
    let mut harness = harness_with_picker(
        "fp-save",
        PickerTarget::Save {
            name: "my-icon".to_string(),
            exts: &["svg", "png"],
        },
        None,
    );
    // The box opened seeded from the target, named in the tree (its `widget_info` label — the
    // a11y check rides along, see the module doc), and the footer's word for yes is `Save`.
    assert_eq!(
        harness.query_all_by_label("File name").count(),
        1,
        "the name box is not in the tree exactly once"
    );
    click_label(&mut harness, "Save");
    let picked = harness
        .state()
        .pending_pick
        .clone()
        .expect("the save answer reached the shell");
    assert_eq!(
        picked.name.as_deref(),
        Some("my-icon.svg"),
        "exts[0] was appended to a bare name"
    );
    assert_eq!(picked.path, fs_path(&root.join("pick/my-icon.svg")));
}

#[test]
fn a_save_target_over_an_existing_name_says_so() {
    let root = tree("fp-over-write");
    let mut harness = harness_with_picker(
        "fp-over-write",
        PickerTarget::Save {
            name: "notes".to_string(),
            exts: &["txt"],
        },
        None,
    );
    // `notes.txt` is in the folder the bar shows, and the resolved name is exactly that: the panel
    // says the truth before the user commits, through the engine's `lstat` and not its own. The
    // probe runs once per (dir, name) — the note is *cached* between frames, not re-stat'd.
    assert_eq!(
        harness
            .query_all_by_label_contains("already exists")
            .count(),
        1,
        "the overwrite note is missing: {:?}",
        picker(&harness).body().dir()
    );
    let picked = save_and_take(&mut harness);
    assert_eq!(picked.name.as_deref(), Some("notes.txt"));
    assert_eq!(picked.path, fs_path(&root.join("pick/notes.txt")));
}

/// Click the footer's `Save` and take the answer out of the shell.
fn save_and_take(
    harness: &mut Harness<'static, ZenApp>,
) -> zenman_ui::dialogs::file_picker::Picked {
    click_label(harness, "Save");
    harness
        .state_mut()
        .take_pending_pick()
        .expect("the save answer reached the shell")
}

// -------------------------------------------------------------------------------- the two doors

#[test]
fn cancel_closes_and_owes_nothing() {
    let mut harness = harness_with_picker("fp-cancel", PickerTarget::Folder, None);
    click_label(&mut harness, "Cancel");
    assert!(
        harness.state().file_picker.is_none(),
        "Cancel closed the card"
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "and closed it without an answer"
    );
}

#[test]
fn clicking_outside_an_armed_card_closes_it() {
    let mut harness = harness_with_picker("fp-outside", PickerTarget::Folder, None);
    // The card has been up for the harness's settle frames, so it is armed and one press outside it
    // answers Cancel — Go's document-click handler, verbatim.
    press_outside(&mut harness);
    settle(&mut harness);
    assert!(
        harness.state().file_picker.is_none(),
        "a press outside the card never answered Cancel"
    );
}

#[test]
fn clicks_around_an_open_address_field_are_decided_by_the_card_rect() {
    // What the code actually does, asserted as such, in both directions. *Inside* the card: a
    // press on the title is inside the card's rect, so the click-outside door
    // (`dismiss_by_click`) never sees it and the card stays up; the press is not on the field
    // either, so the focused `TextEdit` loses its focus and `breadcrumb::edit_field`'s own
    // `lost_focus` path closes the edit — the breadcrumb's long-standing click-away rule. The card
    // dismissing on an inside press would be the bug. *Outside* the card: the plain armed-dismiss
    // answer stands — the card closes as a Cancel and the half-typed path answers nothing.
    let mut harness = harness_with_picker("fp-inside", PickerTarget::Folder, None);
    open_address(&mut harness);
    assert!(
        picker(&harness).body().editing_address(),
        "the bar is a field now"
    );
    let at = harness
        .query_all_by_label("Choose a folder")
        .next()
        .expect("the card's title is in the tree")
        .rect()
        .center();
    click_at(&mut harness, at);
    assert!(
        harness.state().file_picker.is_some(),
        "a press inside the card dismissed the card"
    );
    assert!(
        !picker(&harness).body().editing_address(),
        "and the field stayed up over a click that went elsewhere (lost_focus closes it)"
    );

    // …and the other half of "outside": a press *outside the card* while the field is open. The
    // code's current answer is the plain click-outside door — the card closes as a Cancel, and an
    // edit that never committed owes no answer. (The comment here states the behaviour, not an
    // aspiration: the dismiss test compares the press against the card's rect and knows nothing
    // about the field.)
    open_address(&mut harness);
    press_outside(&mut harness);
    settle(&mut harness);
    assert!(
        harness.state().file_picker.is_none(),
        "a press outside the card kept the card up while the address was being edited"
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "and the dismissed edit answered nothing"
    );
}

#[test]
fn the_frame_a_card_opened_in_is_never_dismissed_by_the_press_that_opened_it() {
    // The `armed` guard (`result_menu.rs`, and the reason `open_requested_menu` exists for menus).
    // A press is live for the frame that carries it, and the card that appears in that frame has to
    // survive it — otherwise the `Browse…` row of step 4 would open a card and close it at once.
    let root = tree("fp-armed");
    let mut app = ZenApp::new(common::session("fp-armed"), Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    let mut harness = build(app);
    // The press lands where the card will *not* be, and the card appears in the very next frame.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::pos2(60.0, 60.0)));
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::pos2(60.0, 60.0),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Default::default(),
    });
    harness.state_mut().open_file_picker(
        None,
        PickerTarget::Folder,
        Some(fs_path(&root.join("pick"))),
    );
    harness.step();
    assert!(
        harness.state().file_picker.is_some(),
        "the opening frame dismissed the card it opened"
    );
    // The press is gone, and a second frame with no press keeps the card up.
    harness.step();
    assert!(harness.state().file_picker.is_some());
}

/// Park the pointer outside the card and press there, one real click.
fn press_outside(harness: &mut Harness<'static, ZenApp>) {
    click_no_settle(harness, egui::pos2(60.0, 60.0));
}

// -------------------------------------------------------- the regression the placement exists for

#[test]
fn a_picker_opened_over_a_dialog_leaves_the_dialog_up() {
    let root = tree("fp-over");
    let session = common::session("fp-over");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    // The card underneath: the action editor, which is the step-4 caller and the reason `Dialogs`
    // cannot hold both.
    app.open_action_editor(PaneSlot::Left, None);
    assert!(app.dialogs.is_open(), "the editor is up");
    app.open_file_picker(
        None,
        PickerTarget::Files { exts: &["svg"] },
        Some(fs_path(&root.join("pick"))),
    );
    assert!(
        app.dialogs.is_open(),
        "opening the picker must not take the modal slot away"
    );
    let harness = build(app);
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::ActionEditor(_))
        ),
        "the card underneath is still the action editor"
    );
    assert!(
        harness.state().file_picker.is_some(),
        "and the picker is up as well"
    );
    // The picker actually painted: its rows are in the tree over the editor's, exactly once.
    assert_eq!(
        harness.query_all_by_label("icon.svg").count(),
        1,
        "the picker painted nothing (or twice)"
    );
}

#[test]
fn a_browse_answer_lands_in_the_shell_and_leaves_the_draft_alone() {
    // The other half of step 4's routing, through the shell's real doors: a pick opened for **no
    // owner in the shell** (`None`) is the caller's answer, so it waits in `take_pending_pick` — and
    // the editor card under the picker keeps the draft it was given, because the shell delivers a
    // pick it was *asked* for and nothing else. The addressed round trip is in
    // `tests/action_editor.rs`.
    let root = tree("fp-round");
    let mut app = ZenApp::new(common::session("fp-round"), Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.open_action_editor(PaneSlot::Left, None);
    // A draft in progress — the thing the placement exists to protect.
    if let Some(Dialog::ActionEditor(editor)) = app.dialogs.active_mut() {
        editor.draft.name = "My icon".to_string();
        editor.draft.command = "launch {file}".to_string();
    } else {
        panic!("the editor is up");
    }
    app.open_file_picker(
        None,
        PickerTarget::Files { exts: &["svg"] },
        Some(fs_path(&root.join("pick"))),
    );
    let mut harness = build(app);
    click_label(&mut harness, "icon.svg");
    click_label(&mut harness, "Select File");
    let picked = harness
        .state_mut()
        .take_pending_pick()
        .expect("the answer reached the shell");
    assert_eq!(picked.path, fs_path(&root.join("pick/icon.svg")));
    assert!(
        harness.state().file_picker.is_none(),
        "the card closed on the answer"
    );
    match harness.state().dialogs.active() {
        Some(Dialog::ActionEditor(editor)) => {
            assert_eq!(editor.draft.name, "My icon", "the draft's name survived");
            assert_eq!(
                editor.draft.command, "launch {file}",
                "the draft's command survived"
            );
        }
        other => panic!("the editor card is gone: {other:?}"),
    }
}

#[test]
fn escape_closes_the_picker_first_and_the_card_underneath_second() {
    let root = tree("fp-esc");
    let mut app = ZenApp::new(common::session("fp-esc"), Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.open_action_editor(PaneSlot::Left, None);
    app.open_file_picker(
        None,
        PickerTarget::Folder,
        Some(fs_path(&root.join("pick"))),
    );
    let mut harness = build(app);
    // First <kbd>Escape</kbd>: the top card only. `consume_key` deletes the event, so if the editor
    // read it first the draft would be gone and the picker would be stranded over nothing.
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().file_picker.is_none(),
        "the picker took the first Escape"
    );
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::ActionEditor(_))
        ),
        "and the card underneath is still open"
    );
    // Second: the card.
    press_key(&mut harness, Key::Escape);
    assert!(
        !harness.state().dialogs.is_open(),
        "the second Escape closed the card underneath"
    );
}

#[test]
fn escape_in_the_address_field_cancels_the_edit_and_not_the_card() {
    // The one exception to the picker's first refusal — and it is the *picker* that takes the key
    // on the field's behalf (`escape_first` → `FileBrowser::cancel_address`), so nothing under it
    // can ever see the event.
    let mut harness = harness_with_picker("fp-esc-field", PickerTarget::Folder, None);
    open_address(&mut harness);
    assert!(
        picker(&harness).body().editing_address(),
        "the bar is a field now"
    );
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().file_picker.is_some(),
        "the card survived the field's cancel"
    );
    assert!(
        !picker(&harness).body().editing_address(),
        "and the bar went back to chips"
    );
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().file_picker.is_none(),
        "the next <kbd>Escape</kbd> closed the card"
    );
}

#[test]
fn escape_with_the_address_open_over_a_card_closes_the_field_then_the_picker_then_the_card() {
    // The regression this pins: the old door returned *without* consuming while the field was open, and
    // the card underneath — the action editor reads <kbd>Escape</kbd> unconditionally — ate it,
    // closing the editor and killing the draft over a half-typed path. Three surfaces, three
    // <kbd>Escape</kbd>s, topmost first.
    let root = tree("fp-esc2");
    let mut app = ZenApp::new(common::session("fp-esc2"), Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.open_action_editor(PaneSlot::Left, None);
    app.open_file_picker(
        None,
        PickerTarget::Folder,
        Some(fs_path(&root.join("pick"))),
    );
    let mut harness = build(app);
    open_address(&mut harness);
    press_key(&mut harness, Key::Escape);
    assert!(
        !picker(&harness).body().editing_address(),
        "the first Escape closed the FIELD"
    );
    assert!(
        harness.state().file_picker.is_some(),
        "and left the picker up"
    );
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::ActionEditor(_))
        ),
        "and left the card underneath up — the event never reached it"
    );
    press_key(&mut harness, Key::Escape);
    assert!(
        harness.state().file_picker.is_none(),
        "the second Escape closed the picker"
    );
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::ActionEditor(_))
        ),
        "and the card underneath is still open"
    );
    press_key(&mut harness, Key::Escape);
    assert!(
        !harness.state().dialogs.is_open(),
        "the third Escape closed the card"
    );
}

#[test]
fn the_panes_do_not_answer_keys_while_the_picker_is_up() {
    // The picker owns the keyboard the way a modal does (plan F15). `Select all` is the observable
    // chord: its effect would be a selected row in the pane behind the card.
    let mut harness = harness_with_picker("fp-keys", PickerTarget::Folder, None);
    let before = harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|p| p.active_tab())
        .map(|t| t.sel.len())
        .unwrap_or_default();
    press_key_with_chord(&mut harness, egui::Key::A, true);
    let after = harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|p| p.active_tab())
        .map(|t| t.sel.len())
        .unwrap_or_default();
    assert_eq!(after, before, "the pane ate a chord meant for the card");
}

// -------------------------------------------------------------------------------------- the star

#[test]
fn the_star_toggles_a_favourite_through_the_shell() {
    let mut harness = harness_with_picker("fp-star", PickerTarget::Folder, None);
    let root = scratch("fp-star");
    let pick = fs_path(&root.join("pick")).to_string();
    assert!(
        !harness
            .state()
            .session
            .favourites()
            .iter()
            .any(|b| b.path == pick),
        "the fixture starts with no bookmark for the folder"
    );
    assert_eq!(
        harness.query_all_by_label("Bookmark this folder").count(),
        1,
        "the unlit star is not in the tree exactly once"
    );
    click_label(&mut harness, "Bookmark this folder");
    let books: Vec<String> = harness
        .state()
        .session
        .favourites()
        .iter()
        .map(|b| b.path.clone())
        .collect();
    assert!(
        books.contains(&pick),
        "the star wrote the favourite through the shell: {books:?}"
    );
    // The snapshot the star reads its own lit state from came back, and the button is now the other
    // verb. (The body never writes config: this is the only writer, and it is the shell's.)
    assert_eq!(
        harness
            .query_all_by_label("Remove this folder from bookmarks")
            .count(),
        1,
        "the star did not light up (or lit twice)"
    );
    click_label(&mut harness, "Remove this folder from bookmarks");
    assert!(
        !harness
            .state()
            .session
            .favourites()
            .iter()
            .any(|b| b.path == pick),
        "and the same star took it back out"
    );
}

#[test]
fn the_star_shares_the_address_bar_s_line_and_sits_at_its_right_end() {
    // The comment in `show_path_bar` claims the star rides *on* the trail's line. It used to be
    // allocated after the trail's whole-line box in a TopDown parent — i.e. on the FOLLOWING line,
    // hard-left, with the reserved width subtracted for nothing and the card a `nav_button` taller
    // than designed. A label click lands on the star wherever it is painted, so this test compares
    // rects: the star's y-range must overlap the current crumb chip's, and its right edge must sit
    // at the card's right edge — which is the ✕'s right edge.
    let harness = harness_with_picker("fp-starline", PickerTarget::Folder, None);
    let star = harness.get_by_label("Bookmark this folder").rect();
    // The `pick` crumb chip. The arrival listing is not recorded, so the sidebar has no `pick`
    // row (and a recent-folder row would carry a qualified name anyway); the min-by-y stays as
    // the cheap defence if the tree ever grows a second one.
    let crumb = harness
        .query_all_by_label("pick")
        .map(|node| node.rect())
        .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
        .expect("the `pick` crumb is in the tree");
    assert!(
        star.min.y < crumb.max.y && crumb.min.y < star.max.y,
        "the star is not on the bar's line: star {star:?} vs the `pick` crumb {crumb:?}"
    );
    assert!(
        star.min.x > crumb.max.x,
        "the star is left of the trail instead of right of it: star {star:?} vs {crumb:?}"
    );
    let close = harness.get_by_label("Close (Escape)").rect();
    assert!(
        (star.max.x - close.max.x).abs() <= 2.0,
        "the star does not end at the card's right edge: star {star:?} vs the ✕ {close:?}"
    );
}

#[test]
fn the_sidebar_lists_the_favourites_and_walks_to_one() {
    let root = tree("fp-side");
    let other = fs_path(&root.join("other"));
    let session = common::session("fp-side");
    // The favourite is written by the *engine's* facade, the same seam the drawer's `+` uses.
    session
        .add_favourite(&other.to_string())
        .expect("the favourite is stored");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.open_file_picker(
        None,
        PickerTarget::Folder,
        Some(fs_path(&root.join("pick"))),
    );
    let mut harness = build(app);
    // The bookmark row's qualified accessible name (S4): the painted text is the bare `other`,
    // the a11y node says which section it belongs to.
    assert_eq!(
        harness.query_all_by_label("other (bookmark)").count(),
        1,
        "the sidebar does not paint the favourite it was handed, exactly once"
    );
    click_label(&mut harness, "other (bookmark)");
    assert_eq!(
        shown_dir(&harness),
        other.to_string(),
        "a sidebar row walked the bar to its folder"
    );
}

// ------------------------------------------------------------------------------------ the arrows

#[test]
fn the_arrows_move_the_row_cursor_and_enter_walks() {
    let root = tree("fp-arrows");
    let mut harness = harness_with_picker("fp-arrows", PickerTarget::Folder, None);
    press_key(&mut harness, Key::ArrowDown);
    assert_eq!(picker(&harness).body().cursor(), Some(0), "the `..` row");
    press_key(&mut harness, Key::ArrowDown);
    assert_eq!(picker(&harness).body().cursor(), Some(1), "then `alpha`");
    // <kbd>Enter</kbd> on a directory row walks, exactly as a click does.
    press_key(&mut harness, Key::Enter);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/alpha")).to_string()
    );
    assert_eq!(
        picker(&harness).body().cursor(),
        None,
        "a new listing starts with no cursor"
    );
}

#[test]
fn up_from_nothing_lands_on_the_last_row() {
    // The doc promises wrap: Down from nothing takes the first row, Up the LAST. The old
    // arithmetic (`(-2).rem_euclid(len)`) landed on the third row instead.
    let mut harness = harness_with_picker("fp-upwrap", PickerTarget::Folder, None);
    press_key(&mut harness, Key::ArrowUp);
    let last = picker(&harness).body().rows() - 1;
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(last),
        "Up from nothing wraps to the last row"
    );
    press_key(&mut harness, Key::ArrowDown);
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(0),
        "and Down from the last row wraps to the first"
    );
}

// --------------------------------------------------------------------------------------- paging

#[test]
fn a_second_page_appends_and_keeps_the_cursor() {
    // The engine's own page size is 200 (`state::DEFAULT_PAGE_SIZE`); a directory of 205 rows is
    // the smallest fixture that proves the body keeps the CURSOR across an append — the old test
    // asserted only the row count, which a replace-instead-of-append would have passed too.
    let root = tree("fp-page");
    let many = many_rows(&root, "many", 205);
    let mut harness = picker_harness("fp-page", PickerTarget::Files { exts: &[] }, Some(&many));
    let first = picker(&harness).body().rows();
    assert!(
        first > 0 && first < 206,
        "the first page is a page: {first}"
    );
    assert!(
        picker(&harness).body().has_more(),
        "the folder has a page the body has not asked for yet"
    );
    // Put the cursor on a visible row *before* paging.
    click_label(&mut harness, "row-0005.txt");
    let cursor = picker(&harness)
        .body()
        .cursor()
        .expect("the click selected a row");
    // Scroll to the bottom: the scroller emits `LoadMore`, and the body fetches the next page.
    for _ in 0..12 {
        wheel(&mut harness, -1200.0);
    }
    settle(&mut harness);
    let after = picker(&harness).body().rows();
    assert_eq!(
        after, 206,
        "the append filled the listing: {first} → {after}"
    );
    assert!(
        picker(&harness).body().row_label(first).is_some(),
        "the appended rows are reachable"
    );
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(cursor),
        "the append moved or dropped the cursor the user had"
    );
    assert!(
        !picker(&harness).body().has_more(),
        "the whole listing is on screen and the body still promises a page"
    );
    // And the kept cursor still *walks*.
    press_key(&mut harness, Key::ArrowDown);
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(cursor + 1),
        "the arrow did not continue from the kept cursor"
    );
}

#[test]
fn navigating_after_an_append_starts_the_new_folder_s_own_pages() {
    // After every page of `many` is on screen, walking out must drop the OLD folder's page state:
    // the parent's listing is whole, and re-entering `many` asks for its own first page's
    // successor rather than resuming a stale cursor.
    let root = tree("fp-page-nav");
    let many = many_rows(&root, "many", 205);
    let mut harness = picker_harness(
        "fp-page-nav",
        PickerTarget::Files { exts: &[] },
        Some(&many),
    );
    for _ in 0..12 {
        wheel(&mut harness, -1200.0);
    }
    settle(&mut harness);
    assert_eq!(picker(&harness).body().rows(), 206);
    assert!(
        !picker(&harness).body().has_more(),
        "the listing is complete"
    );
    // Wheel back to the top so the `..` row is painted, and walk out.
    for _ in 0..8 {
        wheel(&mut harness, 4000.0);
    }
    settle(&mut harness);
    click_label(&mut harness, "..");
    assert_eq!(
        rows(&harness),
        vec!["..", "many", "other", "pane", "pick"],
        "the parent's whole listing, in the engine's order"
    );
    assert!(
        !picker(&harness).body().has_more(),
        "`many`'s page state leaked into the parent"
    );
    // Back in: a fresh first page, with a fresh promise of the rest. (`many` was the arrival
    // listing, which is not recorded, and a RECENT FOLDERS row would carry a qualified name
    // anyway — the bare `many` in the tree is the list row alone.)
    click_label(&mut harness, "many");
    assert_eq!(picker(&harness).body().rows(), 201, "a fresh first page");
    assert!(
        picker(&harness).body().has_more(),
        "re-entering the folder did not ask for its own first page's successor"
    );
}

#[test]
fn a_failed_next_page_says_the_rest_is_unavailable_and_a_reenter_pages_again() {
    // The scroller's `load_more_fired` latch is one-shot per page; a failed fetch that keeps the
    // request and leaves the latch fired kills paging for that folder *silently*. The chosen rule
    // (`load_more`'s doc): drop the request and SAY so — and prove the folder is pageable again
    // after a walk out and back in.
    let root = tree("fp-page-fail");
    let many = many_rows(&root, "many", 205);
    let mut harness = picker_harness(
        "fp-page-fail",
        PickerTarget::Files { exts: &[] },
        Some(&many),
    );
    // The folder is taken away while its first page is on screen — the engine's next read refuses.
    common::remove_tree(&many);
    for _ in 0..12 {
        wheel(&mut harness, -1200.0);
    }
    settle(&mut harness);
    let error = picker(&harness)
        .body()
        .error()
        .expect("the failed page is on the card, not in a toast")
        .to_string();
    assert!(
        error.contains("unavailable"),
        "the error line does not say the rest of the listing is gone: {error:?}"
    );
    assert_eq!(
        picker(&harness).body().rows(),
        201,
        "the rows on screen survived the failed page"
    );
    assert!(
        !picker(&harness).body().has_more(),
        "a failed page left a page pending that will never be asked again"
    );
    // The failure is not a life sentence: put the folder back, walk out and in.
    many_rows(&root, "many", 205);
    for _ in 0..8 {
        wheel(&mut harness, 4000.0);
    }
    settle(&mut harness);
    click_label(&mut harness, "..");
    assert!(
        picker(&harness).body().error().is_none(),
        "walking out left the old refusal on the card"
    );
    click_label(&mut harness, "many");
    assert_eq!(picker(&harness).body().rows(), 201, "a fresh first page");
    assert!(
        picker(&harness).body().has_more(),
        "the folder pages again after a re-enter"
    );
}

// ---------------------------------------------------- the fixture-name collision

#[test]
fn a_name_the_pane_shares_is_still_clickable_by_point() {
    // The suite dodges label collisions by fixture design; this is the test that does NOT. The
    // pane behind the card lists a folder named `alpha`, and so does the picker: the widget tree
    // has two nodes with that name and `get_by_label` would panic. The product does not care —
    // the card's row wins the pointer (last-allocated rect) — so the test clicks a POINT.
    let root = tree("fp-clash");
    std::fs::create_dir_all(root.join("pane/alpha")).expect("fixture directory");
    let mut harness = picker_harness("fp-clash", PickerTarget::Files { exts: &[] }, None);
    let rects: Vec<egui::Rect> = harness
        .query_all_by_label("alpha")
        .map(|node| node.rect())
        .collect();
    assert_eq!(
        rects.len(),
        2,
        "the collision the test exists for did not happen: {rects:?}"
    );
    // The pane's row starts at the pane's left edge; the picker's row starts after the card's
    // sidebar. The one further right is the card's.
    let card_row = rects
        .iter()
        .max_by(|a, b| a.min.x.total_cmp(&b.min.x))
        .expect("two rects");
    let pane_row = rects
        .iter()
        .min_by(|a, b| a.min.x.total_cmp(&b.min.x))
        .expect("two rects");
    assert!(
        card_row.min.x > pane_row.min.x + 100.0,
        "the two `alpha` rows are not distinguishable by position: {rects:?}"
    );
    click_at(&mut harness, card_row.center());
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/alpha")).to_string(),
        "the click did not reach the card's row"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "one.txt"],
        "and the card is listing the folder it walked into"
    );
    let pane_path = harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|p| p.active_tab())
        .map(|t| t.path.to_string())
        .unwrap_or_default();
    assert_eq!(
        pane_path,
        fs_path(&root.join("pane")).to_string(),
        "the click leaked through the card into the pane behind it"
    );
}

// -------------------------------------------------------------------------------- the recents ring

/// The ring as the shell's store holds it (the writer is `ZenApp::record_recent`, the reader of
/// truth is `persist` — the sidebar is a *painting* of this, so the tests assert this first and
/// the painting second). The type lives in `persist` (S6): the file format is the store's.
fn ring(harness: &Harness<'static, ZenApp>) -> zenman_ui::persist::Recents {
    harness.state().persist.recents()
}

/// The ring's folders tail, for readable failure messages.
fn ring_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|p| {
            p.rsplit_once('/')
                .map_or_else(|| p.clone(), |(_, tail)| tail.to_string())
        })
        .collect()
}

#[test]
fn walking_into_a_folder_puts_it_in_the_ring_and_the_sidebar() {
    // The listing is the event, and only a walk the *user* caused is a listing: the folder the
    // card was opened on — the arrival listing, which nobody chose to pick in — is NOT recorded;
    // one walk puts the walked-in folder at the FRONT.
    let root = tree("fp-rec-walk");
    let mut harness = harness_with_picker("fp-rec-walk", PickerTarget::Folder, None);
    let pick = fs_path(&root.join("pick"));
    let alpha = fs_path(&root.join("pick/alpha"));
    assert!(
        ring(&harness).folders.is_empty(),
        "the arrival listing was recorded: {:?}",
        ring(&harness).folders
    );
    click_label(&mut harness, "alpha");
    let folders = ring(&harness).folders;
    assert_eq!(
        ring_paths(&folders),
        vec!["alpha"],
        "the walked-in folder is in the ring and nothing else is"
    );
    assert_eq!(
        folders.first().map(String::as_str),
        Some(alpha.to_string().as_str()),
        "the ring holds the absolute path, not the basename: {folders:?}"
    );
    assert!(
        !folders.iter().any(|kept| kept == &pick.to_string()),
        "the arrival folder `pick` became a recent without a walk to it: {folders:?}"
    );
    // The sidebar paints the ring: RECENT FOLDERS heads a row that PAINTS the basename (the
    // full path is the hover text, which the a11y name deliberately is not) and carries a
    // QUALIFIED accessible name — `alpha` is also a crumb chip now, and was a list row a frame
    // ago; the screen reader (and `get_by_label`) hears `alpha (recent folder)`.
    assert_eq!(
        harness.query_all_by_label("Recent folders").count(),
        1,
        "the section heading is missing"
    );
    let row = harness.get_by_label("alpha (recent folder)").rect();
    let list_row = harness
        .query_all_by_label("one.txt")
        .map(|node| node.rect())
        .next()
        .expect("the listing is painted");
    assert!(
        row.max.x < list_row.min.x,
        "the RECENT FOLDERS row must sit in the sidebar, left of the list: {row:?} vs {list_row:?}"
    );
    assert_eq!(
        shown_dir(&harness),
        alpha.to_string(),
        "and the walk that recorded the folder is the walk the user sees"
    );
}

#[test]
fn a_refused_listing_is_not_a_recent() {
    // The half the ring's honesty rests on: a nonsense address shows its error line and adds
    // NOTHING. The body reports listings that *landed* (`FileBrowser::take_listed`), never
    // attempts — and not even the arrival listing (the card was opened on `pick`; only the
    // walk below enters the ring).
    tree("fp-rec-refused");
    let mut harness = picker_harness("fp-rec-refused", PickerTarget::Files { exts: &[] }, None);
    // A walk the user caused, so the ring holds one entry a refusal must not grow.
    click_label(&mut harness, "beta");
    let before: Vec<String> = harness.state().persist.recents().folders;
    assert_eq!(
        ring_paths(&before),
        vec!["beta"],
        "the walk is the one entry (the arrival listing is not recorded)"
    );
    open_address(&mut harness);
    type_text(&mut harness, "/definitely-not-here-3b");
    press_key(&mut harness, Key::Enter);
    assert!(
        picker(&harness).body().error().is_some(),
        "the refusal is on the card"
    );
    assert_eq!(
        harness.state().persist.recents().folders,
        before,
        "a refused listing became a recent"
    );
}

#[test]
fn re_visiting_a_folder_moves_it_to_the_front_and_never_duplicates() {
    let mut harness = harness_with_picker("fp-rec-revisit", PickerTarget::Folder, None);
    // alpha -> pick (via `..`) -> beta. The OPENING on `pick` records nothing (arrival listing),
    // but the `..` walk lists `pick` — and a re-visit must MOVE, not double.
    click_label(&mut harness, "alpha");
    click_label(&mut harness, "..");
    click_label(&mut harness, "beta");
    let folders = ring(&harness).folders;
    let names = ring_paths(&folders);
    assert_eq!(
        names.iter().filter(|n| *n == "pick").count(),
        1,
        "`pick` was recorded twice: {names:?}"
    );
    assert_eq!(
        names,
        vec!["beta", "pick", "alpha"],
        "newest first, with the re-visit moved up"
    );
}

#[test]
fn accepting_a_file_puts_it_in_the_file_ring_and_a_folder_answer_does_not() {
    let root = tree("fp-rec-file");
    let mut harness = harness_with_picker("fp-rec-file", PickerTarget::Files { exts: &[] }, None);
    click_label(&mut harness, "icon.svg");
    click_label(&mut harness, "Select File");
    let picked = harness
        .state_mut()
        .take_pending_pick()
        .expect("the answer reached the shell");
    assert_eq!(picked.path, fs_path(&root.join("pick/icon.svg")));
    let files = ring(&harness).files;
    assert_eq!(
        files,
        vec![fs_path(&root.join("pick/icon.svg")).to_string()],
        "the accepted file is the ring's newest"
    );
    // A `Folder` answer is a folder the listing already recorded — it must NOT land in the FILE
    // ring. Fresh card, fresh answer, same store.
    harness.state_mut().open_file_picker(
        None,
        PickerTarget::Folder,
        Some(fs_path(&root.join("other"))),
    );
    settle(&mut harness);
    click_label(&mut harness, "Select Folder");
    assert_eq!(
        ring(&harness).files,
        files,
        "a folder answer wrote into the file ring"
    );
}

#[test]
fn the_cap_holds_at_fifty_one_visits_and_the_oldest_is_gone() {
    // The cap through the *picker*, not only through `persist`'s own test: fifty-one walks, each
    // one a click the user caused — the arrival listing records nothing, so the old staging of
    // "fifty-one fresh cards, one open each" now records nothing at all. The folders are NESTED
    // (`r00/r01/…`): every target is then the single child row of the folder on screen, which a
    // virtualised twelve-row list always paints — a flat 51-sibling listing would hide most of
    // its rows outside the viewport. `RECENT_CAP` is 50, so the first walked-in folder (`r01`)
    // is the one evicted; `r00`, the arrival listing, never enters the ring at all.
    let root = scratch("fp-rec-cap");
    common::remove_tree(&root);
    let mut chain = Vec::with_capacity(52);
    let mut path = root.clone();
    for ix in 0..=51 {
        path = path.join(format!("r{ix:02}"));
        std::fs::create_dir_all(&path).expect("fixture directory");
        chain.push(path.clone());
    }
    let session = common::session("fp-rec-cap");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    // The pane parks at the chain ROOT, outside the picker's path: its one row (`r00`) must
    // never share a name with the row the next click targets.
    app.open_tab(PaneSlot::Left, fs_path(&root));
    app.open_file_picker(None, PickerTarget::Folder, Some(fs_path(&chain[0])));
    let mut harness = build(app);
    for ix in 1..=51 {
        // One click *is* the walk (the picker's deviation): the row lands, the shell records.
        click_label(&mut harness, &format!("r{ix:02}"));
    }
    let folders = harness.state().persist.recents().folders;
    assert_eq!(
        folders.len(),
        50,
        "the cap does not hold: {}",
        folders.len()
    );
    assert_eq!(
        folders.first().map(String::as_str),
        Some(chain[51].display().to_string().as_str()),
        "the newest visit is not at the front"
    );
    assert!(
        !folders
            .iter()
            .any(|kept| kept == &chain[0].display().to_string()),
        "the arrival listing entered the ring"
    );
    assert!(
        !folders
            .iter()
            .any(|kept| kept == &chain[1].display().to_string()),
        "the oldest WALK did not evict: {:?}",
        ring_paths(&folders)
    );
    assert!(
        folders
            .iter()
            .any(|kept| kept == &chain[2].display().to_string()),
        "the cap evicted more than the oldest"
    );
}

#[test]
fn a_recent_file_row_jumps_to_the_parent_and_preselects_the_file() {
    // The reference's behaviour and the reason the body carries a *pending selection*: clicking
    // a RECENT FILES row must land the listing on the parent AND put the cursor on the file, so
    // the footer's `Select File` is an answer one keystroke away.
    let root = tree("fp-rec-jump");
    let mut harness = harness_with_picker("fp-rec-jump", PickerTarget::Files { exts: &[] }, None);
    // Earn the entry honestly: accept the file once, then reopen the card elsewhere.
    click_label(&mut harness, "icon.svg");
    click_label(&mut harness, "Select File");
    harness.state_mut().take_pending_pick();
    harness.state_mut().open_file_picker(
        None,
        PickerTarget::Files { exts: &[] },
        Some(fs_path(&root.join("other"))),
    );
    settle(&mut harness);
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("other")).to_string(),
        "the reopened card is elsewhere"
    );
    // The RECENT FILES row for `icon.svg` carries a qualified accessible name — it is reachable
    // by label even where the listing will carry the same basename (here the listing shows
    // `deep.md`, so the qualified name is also the only `icon.svg` node — assert that).
    let rows = harness.query_all_by_label("icon.svg (recent file)").count();
    assert_eq!(rows, 1, "icon.svg should only be the sidebar's: {rows}");
    click_label(&mut harness, "icon.svg (recent file)");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick")).to_string(),
        "the row did not walk to the parent"
    );
    // The cursor sits on `icon.svg`: rows are `..`, alpha, beta, icon.svg, notes.txt.
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(3),
        "the file was not pre-selected"
    );
    // …and the footer took it: enabled, and the answer is the file.
    click_label(&mut harness, "Select File");
    let picked = harness
        .state_mut()
        .take_pending_pick()
        .expect("the pre-selected row answered");
    assert_eq!(picked.path, fs_path(&root.join("pick/icon.svg")));
}

#[test]
fn a_recent_file_that_is_gone_leaves_the_selection_empty_and_stays_in_the_ring() {
    // The listing decides: if the parent no longer carries the file, the jump still walks (the
    // folder is fine), the cursor stays empty, and the vanished path hides its ROW while the
    // ring keeps the entry (only the cap evicts). The entry is seeded straight into the store —
    // a *deleted* file is exactly what no real accept can produce, and the engine's page cache
    // would replay a once-listed folder as it was; `pick` is never listed in this session, so
    // the jump's listing is the honest, fresh readdir that says `ghost.txt` is not there.
    let root = tree("fp-rec-gone");
    let session = common::session("fp-rec-gone");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.persist.record_recent(
        zenman_ui::persist::RecentKind::File,
        &fs_path(&root.join("pick/ghost.txt")).to_string(),
    );
    app.open_file_picker(
        None,
        PickerTarget::Files { exts: &[] },
        Some(fs_path(&root.join("other"))),
    );
    let mut harness = build(app);
    click_label(&mut harness, "ghost.txt (recent file)");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick")).to_string(),
        "the jump did not reach the parent"
    );
    assert_eq!(
        rows(&harness),
        vec!["..", "alpha", "beta", "icon.svg", "notes.txt"],
        "the parent listed fresh"
    );
    assert_eq!(
        picker(&harness).body().cursor(),
        None,
        "a vanished file must not steal the cursor"
    );
    assert!(
        harness.state().pending_pick.is_none(),
        "nothing was answered"
    );
    // The row hides itself: the ring still holds the path, the sidebar no longer shows it.
    assert!(
        ring(&harness)
            .files
            .iter()
            .any(|kept| kept.ends_with("ghost.txt")),
        "the vanished file left the ring — only the cap evicts"
    );
    settle(&mut harness);
    assert_eq!(
        harness
            .query_all_by_label("ghost.txt (recent file)")
            .count(),
        0,
        "a row the complete listing never carried is still painted"
    );
}

#[test]
fn a_recent_folder_row_walks_the_card_to_it() {
    let root = tree("fp-rec-back");
    let mut harness = harness_with_picker("fp-rec-back", PickerTarget::Folder, None);
    // Earn the entries honestly: walk in, walk out. The `..` lists `pick` — the OPENING on it
    // recorded nothing — and both folders are sidebar rows now, by qualified name.
    click_label(&mut harness, "alpha");
    click_label(&mut harness, "..");
    assert_eq!(
        ring_paths(&ring(&harness).folders),
        vec!["pick", "alpha"],
        "the two walks, newest first"
    );
    // The sidebar row's qualified name reaches it directly — `alpha` is a crumb chip besides
    // its list row here, which is exactly the collision S4 was about.
    click_label(&mut harness, "alpha (recent folder)");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&root.join("pick/alpha")).to_string(),
        "the recent-folder row did not walk the card"
    );
    assert_eq!(rows(&harness), vec!["..", "one.txt"]);
}

#[test]
fn a_recent_file_past_the_first_page_is_preselected_when_its_page_arrives() {
    // The blocker the review named: the promise a RECENT FILES row arms must survive the pages
    // the engine still OWES. `many` holds 205 rows and the first page is 200
    // (`ListDir::first`), so `row-0201.txt` lives on the second page — a landing frame that
    // consumed the promise there would mark a perfectly live file `gone` and hide its sidebar
    // row for the rest of the card's life.
    let root = tree("fp-rec-page");
    let many = many_rows(&root, "many", 205);
    let late = fs_path(&many.join("row-0201.txt"));
    let session = common::session("fp-rec-page");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root.join("pane")));
    app.persist
        .record_recent(zenman_ui::persist::RecentKind::File, &late.to_string());
    app.open_file_picker(
        None,
        PickerTarget::Files { exts: &[] },
        Some(fs_path(&root.join("other"))),
    );
    let mut harness = build(app);
    // The qualified name reaches the SIDEBAR row even though the list will carry the same
    // basename the moment `many` is on screen.
    click_label(&mut harness, "row-0201.txt (recent file)");
    assert_eq!(
        shown_dir(&harness),
        fs_path(&many).to_string(),
        "the recent-file row did not walk to the parent"
    );
    assert!(
        picker(&harness).body().has_more(),
        "the first page is on screen and still owes another"
    );
    assert_eq!(
        picker(&harness).body().cursor(),
        None,
        "a name the first page does not carry must not be adopted early"
    );
    assert_eq!(
        harness
            .query_all_by_label("row-0201.txt (recent file)")
            .count(),
        1,
        "the row was hidden while the listing still owed a page"
    );
    // Page to the bottom: `LoadMore` appends the second page, and the appended page gets its
    // chance at the adoption.
    for _ in 0..12 {
        wheel(&mut harness, -1200.0);
    }
    settle(&mut harness);
    assert_eq!(
        picker(&harness).body().rows(),
        206,
        "the whole folder is on screen"
    );
    assert_eq!(
        picker(&harness).body().cursor(),
        Some(202),
        "the appended page did not adopt the pending row (`..` + the 201 entries before it)"
    );
    assert_eq!(
        harness
            .query_all_by_label("row-0201.txt (recent file)")
            .count(),
        1,
        "a file past the first page was marked gone by a listing that never saw it"
    );
    // …and the footer answers for the pre-selected row.
    click_label(&mut harness, "Select File");
    let picked = harness
        .state_mut()
        .take_pending_pick()
        .expect("the pre-selected row answered");
    assert_eq!(picked.path, late);
}

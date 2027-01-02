//! The step-10c dialogs, driven through the shell's real seams: a live `Session`, a real directory,
//! real `Event::Key`s and real clicks on real buttons.
//!
//! What this file owns (plan §7 row 10's dialog half, and its two named criteria):
//!
//! * **F2 rename is in-cell** — the editor is the row's own (`Tab::rename_editor`), Enter commits it,
//!   Escape cancels it, and a taken name is refused *in the cell* instead of clobbering (Go asked in a
//!   `window.prompt`, `context-menu.js:435`, and then in a second `alert()`);
//! * **toasts stack** — N notices render as N cards, in posting order, newest last, each expiring on its
//!   own clock, capped;
//! * the three prompts that already had a home: `NewFolder` → `Session::mkdir` and its file twin
//!   `NewFile` → `Session::create_file`, the `Chmod` menu row →
//!   `Session::chmod`, `PermanentDelete` → `Session::delete` behind plan **D6**'s answer;
//! * the paste-conflict question, asked *before* anything is written, and each of its answers.
//!
//! The safety property is asserted as an on-disk fact, not as a toast: a cancelled confirm leaves the
//! file where it was.

mod common;

use std::path::{Path, PathBuf};

use egui::{Key, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::ops::clipboard::{ClipOp, ClipScope, ClipboardStore};
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::{Confirm, Dialog, Prompt};
use zenman_ui::keymap::{Chord, Command};
use zenman_ui::state::{Tab, panes_for};
use zenman_ui::widgets::toast;
use zenman_ui::widgets::virtual_list::RowColumns;

const SETTLE: usize = 6;

// --------------------------------------------------------------------- harness plumbing

/// A fixture directory with the named files (leftovers from an earlier run of this target are
/// removed — the trees persist across runs, plan §9.2 step 9).
fn tree(tag: &str, files: &[&str]) -> PathBuf {
    // The trees live in `CARGO_TARGET_TMPDIR` and persist between runs (plan §9.2 step 9), so every
    // fixture starts by being removed: a rename test that left its result behind would otherwise make
    // the next run refuse its own target name.
    let root = clean(tag);
    std::fs::create_dir_all(&root).expect("fixture directory");
    for name in files {
        let path = root.join(name);
        std::fs::write(&path, format!("{name} original\n")).expect("fixture file");
    }
    root
}

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

fn clean(tag: &str) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    root
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(abs(path))
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn build_harness(app: ZenApp, size: Vec2) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_size(size)
        // Dialogs, jobs and the coalesced `DirChanged` window stretch the frame loop (plan §9.2 10a/10b).
        .with_max_steps(64)
        // The fork's `TextEdit` never surfaces an accessible name (its `hint_text` placeholder does not
        // reach the a11y node once the field holds text), so every frame with an open prompt trips the
        // harness's unnamed-input assertion. The fields do carry hover and hint text; the check stays on
        // everywhere else.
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

/// A single-pane shell listing `dir`.
fn pane_harness(tag: &str, dir: &Path) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(dir));
    build_harness(app, egui::vec2(1200.0, 800.0))
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

fn shown<'h>(harness: &'h Harness<'static, ZenApp>, slot: PaneSlot) -> &'h Tab {
    harness
        .state()
        .model
        .panes
        .get(&slot)
        .and_then(|p| p.active_tab())
        .unwrap_or_else(|| panic!("the harness has a shown tab in {slot:?}"))
}

fn names(tab: &Tab) -> Vec<String> {
    tab.entries
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

// ------------------------------------------------------------------------- the driving seams

/// Run one command through the shell's single seam (`ZenApp::dispatch`, the same call a menu row makes).
fn dispatch(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, command: Command) {
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(slot, command, &ctx);
    settle(harness);
}

fn press(harness: &mut Harness<'static, ZenApp>, chord: Chord) {
    harness.input_mut().events.push(chord.event());
    harness.run();
    harness.run();
}

fn click(harness: &mut Harness<'static, ZenApp>, label: &str) {
    harness.get_by_label(label).click();
    settle(harness);
}

/// The open prompt, mutably — the test's stand-in for the user's keystrokes in the field.
fn edit_prompt(harness: &mut Harness<'static, ZenApp>, text: &str) {
    let found = {
        let app = harness.state_mut();
        match app.dialogs.active_mut() {
            Some(Dialog::Prompt(prompt)) => {
                prompt.buffer = text.to_string();
                prompt.error = None;
                true
            }
            other => {
                panic!("no prompt is open, only {other:?}")
            }
        }
    };
    assert!(found);
    harness.run();
}

fn prompt(harness: &Harness<'static, ZenApp>) -> Prompt {
    match harness.state().dialogs.active() {
        Some(Dialog::Prompt(prompt)) => prompt.clone(),
        other => panic!("expected a prompt, found {other:?}"),
    }
}

fn dialog_open(harness: &Harness<'static, ZenApp>) -> bool {
    harness.state().dialogs.is_open()
}

// ------------------------------------------------------------------------ in-cell rename

#[test]
fn f2_rename_is_in_the_row_and_enter_commits_it() {
    let dir = tree("dlg-rename", &["gamma-source.txt"]);
    let mut harness = pane_harness("dlg-rename", &dir);
    harness.get_by_label("gamma-source.txt").click();
    settle(&mut harness);
    press(&mut harness, Chord::key(Key::F2));
    settle(&mut harness);

    // The editor is the *row's*, not a modal: no dialog is open, and the tab carries the field.
    assert!(!dialog_open(&harness), "rename is in-cell, not a dialog");
    let editor = shown(&harness, PaneSlot::Left)
        .rename_editor
        .clone()
        .expect("F2 opened the in-cell editor");
    assert_eq!(editor.buf, "gamma-source.txt");
    assert_eq!(
        editor.select, 12,
        "the base name is selected, `.txt` is not"
    );

    edit_editor(&mut harness, "gamma-renamed.txt");
    press(&mut harness, Chord::key(Key::Enter));
    common::settle_until(
        &mut harness,
        "the rename lands and the listing follows",
        |h| {
            dir.join("gamma-renamed.txt").is_file()
                && !dir.join("gamma-source.txt").exists()
                && names(shown(h, PaneSlot::Left)).contains(&"gamma-renamed.txt".to_string())
        },
    );
    assert!(
        shown(&harness, PaneSlot::Left).rename_editor.is_none(),
        "a committed rename closes its editor"
    );
    assert!(
        names(shown(&harness, PaneSlot::Left)).contains(&"gamma-renamed.txt".to_string()),
        "the listing reloaded onto the new name"
    );
}

/// The two bugs the in-cell editor had, measured off the field's own rect in the a11y tree: it was
/// laid out from the row's left padding, so egui's frame filled an opaque box over the row's
/// **icon** (it vanished on F2), and its text began a padding-width left of where the name's glyphs
/// had been (the word jumped). Both are one geometry mistake — the field must be the name *text*,
/// not the name *cell* — and the fix is [`zenman_ui::widgets::entry_row::rename_rects`], whose
/// arithmetic this test spells out again so a wrong helper cannot hide behind itself.
#[test]
fn the_rename_field_takes_the_name_text_and_leaves_the_icon() {
    let dir = tree("dlg-rename-rect", &["gamma-source.txt"]);
    let mut harness = pane_harness("dlg-rename-rect", &dir);
    harness.get_by_label("gamma-source.txt").click();
    settle(&mut harness);
    let row = harness.get_by_label("gamma-source.txt").rect();
    let tokens = harness.state().tokens;
    press(&mut harness, Chord::key(Key::F2));
    settle(&mut harness);

    // The pane is in the plain list's flex table, so this is the row's name cell.
    let inner = row.width() - 2.0 * tokens.row_pad_x;
    let name_width = RowColumns::LIST.widths(inner)[0];
    let name_left = row.min.x + tokens.row_pad_x;
    let icon_right = name_left + tokens.row_icon_size;
    let glyph_x = icon_right + tokens.row_icon_gap;

    let fields: Vec<egui_kittest::Node<'_>> =
        harness.query_all_by_role(egui::Role::TextInput).collect();
    assert_eq!(fields.len(), 1, "F2 opened exactly the in-cell field");
    let field = fields.first().expect("just asserted one").rect();
    assert!(
        (field.min.x - glyph_x).abs() < 0.01,
        "the field's text must start on the name's first glyph, not a padding-width left of it: \
         {field:?} vs {glyph_x}"
    );
    assert!(
        field.min.x >= icon_right,
        "the field must never reach into the row's icon column (it ends at {icon_right}): {field:?}"
    );
    assert!(
        (field.max.x - (name_left + name_width)).abs() < 0.01,
        "and it owns the rest of the name cell: {field:?}"
    );
    // The baseline claim's other half: the field is centred on the row, which is the one rule
    // `entry_row::paint_text` uses, so the two agree without anyone naming the font's row height.
    assert!(
        (field.center().y - row.center().y).abs() < 0.01,
        "the field sits on the row's mid-line: {field:?} in {row:?}"
    );
}

/// The same claim as [`the_rename_field_takes_the_name_text_and_leaves_the_icon`], off the rendered
/// frame rather than off the a11y tree: opening the editor must not repaint a single pixel of the
/// row's icon, and must not move the name's glyphs.
///
/// Both frames are compared with the buffer *untouched*, over two windows:
///
/// * the icon column, which the old editor filled with egui's opaque text-edit background;
/// * the tail of the name. The editor selects the base name, and a selection paints an accent
///   rectangle behind its glyphs, so the selected part of the word cannot be compared pixel for
///   pixel — but `.txt` is not selected, and it is drawn on the bare row in both frames, which makes
///   it a pure glyph comparison in both axes.
///
/// The vertical band is the glyph band (`+/- 6` of the row's mid-line), not the whole row: the
/// accent frame's top and bottom strokes are new pixels by design, at `+/- 10`.
#[test]
fn entering_rename_mode_moves_no_pixel_of_the_row() {
    let name = "gamma-source.txt";
    let dir = tree("dlg-rename-pixels", &[name]);
    let mut harness = pane_harness("dlg-rename-pixels", &dir);
    harness.get_by_label(name).click();
    settle(&mut harness);
    let row = harness.get_by_label(name).rect();
    let before = match harness.render() {
        Ok(image) => image,
        Err(_) => {
            println!("SKIP: no raster adapter, and this test measures painted pixels");
            return;
        }
    };
    press(&mut harness, Chord::key(Key::F2));
    settle(&mut harness);
    let after = harness.render().expect("the first render had an adapter");

    let scale = harness.ctx.pixels_per_point();
    let tokens = harness.state().tokens;
    let name_cell = zenman_ui::widgets::entry_row::column_rects(row, &RowColumns::LIST, &tokens)[0];
    let col = |x: f32| (x * scale).floor().max(0.0) as u32;
    let icon_right = col(name_cell.min.x + tokens.row_icon_size);
    let glyph_x = col(name_cell.min.x + tokens.row_icon_size + tokens.row_icon_gap);
    let glyph_band = col(row.center().y - 6.0)..col(row.center().y + 6.0);
    let ink = |img: &image::RgbaImage, x: u32, y: u32| {
        let p = img.get_pixel(x, y);
        (u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3 > 60
    };
    let same = |x: u32, y: u32| before.get_pixel(x, y).0 == after.get_pixel(x, y).0;

    // The icon column, from the name cell's left edge to the icon's right edge: the old editor
    // filled exactly this with egui's opaque text-edit background.
    let mut repainted = Vec::new();
    for x in col(name_cell.min.x)..icon_right {
        for y in glyph_band.clone() {
            if !same(x, y) {
                repainted.push((x, y));
            }
        }
    }
    assert!(
        repainted.is_empty(),
        "F2 repainted {} pixels of the row's icon: {repainted:?}",
        repainted.len()
    );

    // The name's ink run: its first inked column to the last one before its first gap of three
    // blank columns. The walk stops at that gap because the pane paints other ink further right
    // inside the same cell, and that ink is not the name.
    let run = |img: &image::RgbaImage| {
        let inked = |x: u32| glyph_band.clone().any(|y| ink(img, x, y));
        let first = (glyph_x..col(name_cell.max.x)).find(|x| inked(*x))?;
        let mut last = first;
        let mut blank = 0;
        for x in first..col(name_cell.max.x) {
            if inked(x) {
                blank = 0;
                last = x;
            } else {
                blank += 1;
                if blank >= 3 {
                    break;
                }
            }
        }
        Some(first..last)
    };
    let was = run(&before).expect("the row painted a name to compare");
    let now = run(&after).expect("and so does the editor, on the same string");
    assert_eq!(
        was, now,
        "the word occupies different columns once the editor owns it"
    );

    // And inside it, the tail: the unselected `.txt`, drawn on the bare row in both frames. The same
    // pixels in the same places is the claim about the baseline as much as about the x.
    let tail = was.end.saturating_sub(13)..=was.end;
    let mut moved = Vec::new();
    for x in tail.clone() {
        for y in glyph_band.clone() {
            if !same(x, y) {
                moved.push((x, y));
            }
        }
    }
    assert!(
        moved.is_empty(),
        "F2 moved the name's glyphs: {} pixels of the unselected tail {tail:?} came out different, \
         the first at {:?}",
        moved.len(),
        moved.first()
    );
}

fn edit_editor(harness: &mut Harness<'static, ZenApp>, text: &str) {
    {
        let app = harness.state_mut();
        let tab = app
            .model
            .panes
            .get_mut(&PaneSlot::Left)
            .and_then(|p| p.active_tab_mut())
            .expect("a shown tab");
        let editor = tab.rename_editor.as_mut().expect("an open in-cell editor");
        editor.buf = text.to_string();
    }
    harness.run();
}

#[test]
fn escape_in_the_cell_leaves_the_name_alone() {
    let dir = tree("dlg-rename-esc", &["keepme.txt"]);
    let mut harness = pane_harness("dlg-rename-esc", &dir);
    harness.get_by_label("keepme.txt").click();
    settle(&mut harness);
    press(&mut harness, Chord::key(Key::F2));
    settle(&mut harness);
    edit_editor(&mut harness, "not-this-name.txt");
    press(&mut harness, Chord::key(Key::Escape));
    settle(&mut harness);
    assert!(
        dir.join("keepme.txt").is_file() && !dir.join("not-this-name.txt").exists(),
        "Escape is a cancel, not a partial write"
    );
    assert!(
        shown(&harness, PaneSlot::Left).rename_editor.is_none(),
        "the editor is gone"
    );
    assert_eq!(names(shown(&harness, PaneSlot::Left)), vec!["keepme.txt"]);
}

#[test]
fn a_taken_name_is_refused_in_the_cell_and_overwrites_nothing() {
    let dir = tree("dlg-rename-taken", &["one.txt", "two.txt"]);
    let mut harness = pane_harness("dlg-rename-taken", &dir);
    harness.get_by_label("one.txt").click();
    settle(&mut harness);
    press(&mut harness, Chord::key(Key::F2));
    settle(&mut harness);
    edit_editor(&mut harness, "two.txt");
    press(&mut harness, Chord::key(Key::Enter));
    settle(&mut harness);
    let editor = shown(&harness, PaneSlot::Left)
        .rename_editor
        .clone()
        .expect("the refusal keeps the editor open");
    assert!(
        editor.error.is_some(),
        "the reason is shown where the name was typed"
    );
    assert!(
        dir.join("one.txt").is_file() && dir.join("two.txt").is_file(),
        "both files are exactly where they were"
    );
    assert_eq!(
        std::fs::read(dir.join("two.txt")).expect("readable"),
        b"two.txt original\n"
    );
}

// ---------------------------------------------------------------------------- new folder

#[test]
fn new_folder_prompt_creates_the_directory() {
    let dir = tree("dlg-mkdir", &["neighbour.txt"]);
    let mut harness = pane_harness("dlg-mkdir", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    let opened = prompt(&harness);
    assert_eq!(
        opened.label, "Enter new folder name:",
        "Go's own copy (`context-menu.js:548`)"
    );
    assert_eq!(opened.buffer, "New Folder", "Go's own default");
    edit_prompt(&mut harness, "fresh-dir");
    click(&mut harness, "Create");
    common::settle_until(&mut harness, "the new directory exists", |_| {
        dir.join("fresh-dir").is_dir()
    });
    assert!(!dialog_open(&harness), "the prompt closed on its answer");
    assert!(harness.state().name_prompt_slot.is_none());
}

#[test]
fn new_folder_prompt_refuses_a_duplicate_name_inline() {
    let root = clean("dlg-mkdir-dupe");
    std::fs::create_dir_all(root.join("taken")).expect("a directory fixture");
    let mut harness = pane_harness("dlg-mkdir-dupe", &root);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    edit_prompt(&mut harness, "taken");
    click(&mut harness, "Create");
    assert!(
        dialog_open(&harness),
        "a taken name does not close the prompt"
    );
    assert!(
        prompt(&harness)
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("already exists"),
        "the refusal is inline, in the dialog that asked"
    );
    // Only one directory is in the fixture, so nothing new appeared.
    assert_eq!(std::fs::read_dir(&root).expect("readable").count(), 1);
}

#[test]
fn new_folder_prompt_refuses_an_empty_name_inline() {
    let dir = tree("dlg-mkdir-empty", &["only.txt"]);
    let mut harness = pane_harness("dlg-mkdir-empty", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    edit_prompt(&mut harness, "   ");
    click(&mut harness, "Create");
    assert!(
        dialog_open(&harness),
        "an empty name is refused, not created"
    );
    assert!(prompt(&harness).error.is_some());
    assert_eq!(names(shown(&harness, PaneSlot::Left)), vec!["only.txt"]);
}

#[test]
fn new_folder_prompt_cancel_creates_nothing() {
    let dir = tree("dlg-mkdir-cancel", &["only.txt"]);
    let mut harness = pane_harness("dlg-mkdir-cancel", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    edit_prompt(&mut harness, "never-created");
    click(&mut harness, "Cancel");
    settle(&mut harness);
    assert!(!dialog_open(&harness));
    assert!(
        !dir.join("never-created").exists(),
        "Cancel is not a silent Enter"
    );
}

// ---------------------------------------------------------------------------- new file

#[test]
fn new_file_prompt_creates_the_file() {
    let dir = tree("dlg-touch", &["neighbour.txt"]);
    let mut harness = pane_harness("dlg-touch", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFile);
    let opened = prompt(&harness);
    assert_eq!(
        opened.label, "Enter new file name:",
        "the folder prompt's copy, aimed at a file"
    );
    assert_eq!(
        opened.buffer, "untitled.txt",
        "a default whose extension the opening selection leaves alone"
    );
    edit_prompt(&mut harness, "fresh.txt");
    click(&mut harness, "Create");
    common::settle_until(&mut harness, "the new file exists", |_| {
        dir.join("fresh.txt").is_file()
    });
    assert_eq!(
        std::fs::read(dir.join("fresh.txt")).expect("readable"),
        b"",
        "created empty — the whole promise of the row"
    );
    assert!(!dialog_open(&harness), "the prompt closed on its answer");
    assert!(harness.state().name_prompt_slot.is_none());
    let successes: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .filter(|notice| notice.level == toast::Level::Success)
        .map(|notice| notice.text.clone())
        .collect();
    assert!(
        successes.iter().any(|text| text == "new file: fresh.txt"),
        "the receipt toast names the new row: {successes:?}"
    );
}

#[test]
fn new_file_prompt_refuses_a_duplicate_name_inline() {
    let dir = tree("dlg-touch-dupe", &["taken.txt"]);
    let mut harness = pane_harness("dlg-touch-dupe", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFile);
    edit_prompt(&mut harness, "taken.txt");
    click(&mut harness, "Create");
    assert!(
        dialog_open(&harness),
        "a taken name does not close the prompt"
    );
    assert!(
        prompt(&harness)
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("already exists"),
        "the refusal is inline, in the dialog that asked"
    );
    // Only the fixture file is in the tree, so nothing new appeared.
    assert_eq!(std::fs::read_dir(&dir).expect("readable").count(), 1);
}

#[test]
fn new_file_prompt_refuses_an_empty_name_inline() {
    let dir = tree("dlg-touch-empty-line", &["only.txt"]);
    let mut harness = pane_harness("dlg-touch-empty-line", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFile);
    edit_prompt(&mut harness, "   ");
    click(&mut harness, "Create");
    assert!(
        dialog_open(&harness),
        "an empty name is refused, not created"
    );
    assert!(prompt(&harness).error.is_some());
    assert_eq!(names(shown(&harness, PaneSlot::Left)), vec!["only.txt"]);
}

#[test]
fn new_file_prompt_cancel_creates_nothing() {
    let dir = tree("dlg-touch-cancel", &["only.txt"]);
    let mut harness = pane_harness("dlg-touch-cancel", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFile);
    edit_prompt(&mut harness, "never-created.txt");
    click(&mut harness, "Cancel");
    settle(&mut harness);
    assert!(!dialog_open(&harness));
    assert!(
        !dir.join("never-created.txt").exists(),
        "Cancel is not a silent Enter"
    );
}

// ------------------------------------------------------------------------------- chmod

#[test]
fn chmod_prompt_seeds_the_current_mode_and_applies_the_new_one() {
    let dir = tree("dlg-chmod", &["script.sh"]);
    set_mode(&dir.join("script.sh"), 0o640);
    let mut harness = pane_harness("dlg-chmod", &dir);
    harness.get_by_label("script.sh").click();
    settle(&mut harness);
    dispatch(&mut harness, PaneSlot::Left, Command::Chmod);
    let opened = prompt(&harness);
    assert_eq!(
        opened.buffer, "0640",
        "the field opens on the row's own mode, in the four-digit octal spelling the log carries"
    );
    assert!(
        opened.label.contains("Changing permissions for 1 item(s)."),
        "Go's own prompt copy (`context-menu.js:476-484`)"
    );
    assert!(
        opened
            .label
            .contains("Enter 3 or 4-digit octal permissions:")
    );
    edit_prompt(&mut harness, "600");
    click(&mut harness, "Apply");
    settle(&mut harness);
    assert_eq!(
        mode_of(&dir.join("script.sh")),
        0o600,
        "the mode is really set"
    );
}

#[test]
fn chmod_prompt_refuses_a_bad_octal_inline() {
    let dir = tree("dlg-chmod-bad", &["script.sh"]);
    set_mode(&dir.join("script.sh"), 0o644);
    let mut harness = pane_harness("dlg-chmod-bad", &dir);
    harness.get_by_label("script.sh").click();
    settle(&mut harness);
    dispatch(&mut harness, PaneSlot::Left, Command::Chmod);
    edit_prompt(&mut harness, "999");
    click(&mut harness, "Apply");
    assert!(
        dialog_open(&harness),
        "Go re-asked with a second `alert`; we stay put"
    );
    assert_eq!(
        prompt(&harness).error.as_deref(),
        // `context-menu.js:489`, verbatim.
        Some(
            "Invalid permission format. Please enter a 3 or 4-digit octal number (e.g., 755 or 644)."
        ),
        "the refusal is the one Go printed"
    );
    assert_eq!(
        mode_of(&dir.join("script.sh")),
        0o644,
        "nothing was changed"
    );
}

// --------------------------------------------------------------------- permanent delete

#[test]
fn permanent_delete_asks_then_destroys_and_says_what_it_cost() {
    let dir = tree("dlg-perm-del", &["gone.txt"]);
    let mut harness = pane_harness("dlg-perm-del", &dir);
    harness.get_by_label("gone.txt").click();
    settle(&mut harness);
    press(&mut harness, Chord::shift(Key::Delete));
    settle(&mut harness);
    assert!(
        dir.join("gone.txt").is_file(),
        "the chord alone destroys nothing"
    );
    // Go's copy (`context-menu.js:507`), plus the part a browser `confirm` could not carry.
    assert!(dialog_open(&harness));
    click(&mut harness, "Delete permanently");
    common::settle_until(&mut harness, "the file is gone", |_| {
        !dir.join("gone.txt").exists()
    });
    // The delete is a *job* (plan §4.1), so it reports itself by the row disappearing rather than by
    // a synchronous receipt toast; an error would have been one, and none was posted.
    common::settle_until(&mut harness, "the listing drops the row", |h| {
        !names(shown(h, PaneSlot::Left)).contains(&"gone.txt".to_string())
    });
    let errors: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .filter(|notice| notice.level == toast::Level::Error)
        .map(|notice| notice.text.clone())
        .collect();
    assert!(
        errors.is_empty(),
        "a successful delete is not an error: {errors:?}"
    );
}

#[test]
fn permanent_delete_cancelled_leaves_the_bytes_on_disk() {
    // Plan D6's safety property, asserted on the filesystem rather than in a toast.
    let dir = tree("dlg-perm-keep", &["lives.txt"]);
    let mut harness = pane_harness("dlg-perm-keep", &dir);
    harness.get_by_label("lives.txt").click();
    settle(&mut harness);
    press(&mut harness, Chord::shift(Key::Delete));
    settle(&mut harness);
    click(&mut harness, "Cancel");
    settle(&mut harness);
    assert!(!dialog_open(&harness));
    assert!(
        dir.join("lives.txt").is_file(),
        "a cancelled confirmation deletes nothing at all"
    );
    assert_eq!(names(shown(&harness, PaneSlot::Left)), vec!["lives.txt"]);
}

// -------------------------------------------------------------------------- paste conflicts

/// `src/dup.txt` onto `dst/dup.txt`, then the card's answers, one per test.
fn conflict_scene(tag: &str) -> (Harness<'static, ZenApp>, PathBuf, PathBuf) {
    let root = clean(tag);
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    std::fs::write(src.join("dup.txt"), b"incoming bytes\n").expect("src file");
    std::fs::write(dst.join("dup.txt"), b"existing bytes\n").expect("dst file");
    let session = common::session(tag);
    session
        .clipboard_store(&ClipboardStore {
            op: ClipOp::Copy,
            sources: vec![fs_path(&src.join("dup.txt"))],
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes the copy");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dst));
    (build_harness(app, egui::vec2(1200.0, 800.0)), src, dst)
}

#[test]
fn a_colliding_paste_asks_first_and_overwrites_only_when_told() {
    let (mut harness, src, dst) = conflict_scene("dlg-paste-over");
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    assert!(
        dialog_open(&harness),
        "the collision is asked about before a byte moves"
    );
    assert_eq!(
        std::fs::read(dst.join("dup.txt")).expect("readable"),
        b"existing bytes\n",
        "opening the question wrote nothing"
    );
    click(&mut harness, "Overwrite");
    common::settle_until(&mut harness, "the overwrite lands", |_| {
        std::fs::read(dst.join("dup.txt")).is_ok_and(|bytes| bytes == b"incoming bytes\n")
    });
    assert!(src.join("dup.txt").is_file(), "a copy leaves its source");
}

#[test]
fn a_colliding_paste_answered_skip_keeps_the_destination_bytes() {
    let (mut harness, _src, dst) = conflict_scene("dlg-paste-skip");
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Skip");
    settle(&mut harness);
    // `SkipExisting` is core's `ConflictPolicy::DEFAULT` — Go's silent skip. The answer makes it a
    // *decision* rather than an accident: the destination keeps its bytes, and nothing is added.
    assert!(!dialog_open(&harness), "the question was answered");
    assert_eq!(
        std::fs::read(dst.join("dup.txt")).expect("readable"),
        b"existing bytes\n",
        "Skip never overwrites"
    );
    assert_eq!(
        std::fs::read_dir(&dst).expect("readable").count(),
        1,
        "and never adds a second name"
    );
}

#[test]
fn a_colliding_paste_answered_smart_rename_keeps_both_files() {
    let (mut harness, _src, dst) = conflict_scene("dlg-paste-rename");
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Smart rename");
    common::settle_until(&mut harness, "the second copy appears", |_| {
        std::fs::read(dst.join("dup.txt")).is_ok_and(|bytes| bytes == b"existing bytes\n")
            && std::fs::read_dir(&dst).is_ok_and(|entries| entries.count() > 1)
    });
    let names: Vec<String> = std::fs::read_dir(&dst)
        .expect("readable")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"dup.txt".to_string()), "{names:?}");
    assert!(
        names.iter().any(|name| name != "dup.txt"),
        "both names are there: {names:?}"
    );
}

// ------------------------------------------------------------------ bulk folder moves

/// A folder with a lot of subfolders and files in it: the shape a real application bundle has, and the
/// shape a half-finished move needs to show itself. Empty bodies — the *walk* is what is under test.
fn build_folder(root: &Path, branches: usize, levels: usize, per_dir: usize) {
    for b in 0..branches {
        let mut cur = root.join(format!("branch{b:02}"));
        std::fs::create_dir_all(&cur).expect("branch");
        std::fs::write(cur.join("top.txt"), b"").expect("branch file");
        for d in 0..levels {
            cur = cur.join(format!("lvl{d}"));
            std::fs::create_dir_all(&cur).expect("level");
            for f in 0..per_dir {
                std::fs::write(cur.join(format!("file{f}.dat")), b"").expect("leaf");
            }
        }
    }
}

/// Every path beneath `dir`, relative to it, sorted — so two trees can be compared for equality.
fn tree_paths(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(open) = stack.pop() {
        for entry in std::fs::read_dir(&open).expect("readable") {
            let entry = entry.expect("entry");
            let path = entry.path();
            if entry.file_type().expect("type").is_dir() {
                stack.push(path.clone());
            }
            if let Ok(rel) = path.strip_prefix(dir) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

/// `src/pkg` — a folder with a lot in it — queued as `op`, with the pane showing `dst`, which
/// `build_dst` gets to fill first.
fn folder_scene(
    tag: &str,
    op: ClipOp,
    build_dst: impl FnOnce(&Path),
) -> (Harness<'static, ZenApp>, PathBuf, PathBuf) {
    let root = clean(tag);
    let src = root.join("src");
    let dst = root.join("dst");
    build_folder(&src.join("pkg"), 6, 3, 2);
    std::fs::create_dir_all(&dst).expect("dst");
    build_dst(&dst);
    let session = common::session(tag);
    session
        .clipboard_store(&ClipboardStore {
            op,
            sources: vec![fs_path(&src.join("pkg"))],
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes the folder");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dst));
    (build_harness(app, egui::vec2(1200.0, 800.0)), src, dst)
}

/// The user's gesture end to end: cut a folder with subfolders, paste it into the other directory.
/// Every entry arrives, and the source keeps none of them.
#[test]
fn a_cut_folder_moves_every_entry_of_it() {
    let (mut harness, src, dst) = folder_scene("dlg-fold-cut", ClipOp::Cut, |_| {});
    let before = tree_paths(&src.join("pkg"));
    assert!(
        before.len() > 40,
        "the fixture is a folder with a lot in it: {before:?}"
    );
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    assert!(
        !dialog_open(&harness),
        "nothing is in the way, so nothing is asked"
    );
    common::settle_until(&mut harness, "the move finishes", |_| {
        !src.join("pkg").exists()
    });
    assert_eq!(
        tree_paths(&dst.join("pkg")),
        before,
        "the destination holds every file and folder that moved"
    );
}

/// The destination already holds part of the folder — the state an interrupted move leaves behind. The
/// card asks, and `Overwrite` is the answer that finishes the job: merged, and the source gone.
#[test]
fn a_colliding_folder_paste_answers_overwrite_by_finishing_the_move() {
    let (mut harness, src, dst) = folder_scene("dlg-fold-over", ClipOp::Cut, |dst| {
        build_folder(&dst.join("pkg"), 2, 3, 2);
        std::fs::write(dst.join("pkg/branch00/top.txt"), b"what was already there").expect("bytes");
    });
    let before = tree_paths(&src.join("pkg"));
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    assert!(
        dialog_open(&harness),
        "a folder in the way is asked about before anything is merged"
    );
    assert!(
        src.join("pkg").is_dir(),
        "and opening the question moved nothing"
    );
    click(&mut harness, "Overwrite");
    common::settle_until(&mut harness, "the merge finishes", |_| {
        !src.join("pkg").exists()
    });
    let after = tree_paths(&dst.join("pkg"));
    for missing in &before {
        assert!(after.contains(missing), "the merge left {missing} out");
    }
    assert_eq!(
        std::fs::read(dst.join("pkg/branch00/top.txt")).expect("readable"),
        b"",
        "and the file whose name matched was replaced"
    );
}

/// `Skip` on a folder collision touches neither tree. Go could not give this answer: it merged a folder
/// pairing whatever the user replied, which is why a cut that met an existing folder could not be
/// stopped, only finished differently.
#[test]
fn a_colliding_folder_paste_answers_skip_by_touching_neither_tree() {
    let (mut harness, src, dst) = folder_scene("dlg-fold-skip", ClipOp::Cut, |dst| {
        std::fs::create_dir_all(dst.join("pkg")).expect("pkg");
        std::fs::write(dst.join("pkg/kept.txt"), b"ORIGINAL").expect("kept");
    });
    let before = tree_paths(&src.join("pkg"));
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Skip");
    settle(&mut harness);
    assert_eq!(
        tree_paths(&src.join("pkg")),
        before,
        "the source kept it all"
    );
    assert_eq!(
        std::fs::read(dst.join("pkg/kept.txt")).expect("readable"),
        b"ORIGINAL",
        "and the destination kept its own bytes"
    );
    assert!(
        !dst.join("pkg/branch00").exists(),
        "not one entry of the folder arrived"
    );
}

/// `Smart rename` on a folder collision means two folders, not one merged one.
#[test]
fn a_colliding_folder_paste_answers_smart_rename_by_keeping_two_folders() {
    let (mut harness, src, dst) = folder_scene("dlg-fold-rename", ClipOp::Copy, |dst| {
        std::fs::create_dir_all(dst.join("pkg")).expect("pkg");
        std::fs::write(dst.join("pkg/kept.txt"), b"ORIGINAL").expect("kept");
    });
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Smart rename");
    // The whole entry count, not one path: the walk's order is its own business, and the shell of
    // `pkg-1` appears long before it is full.
    let wanted = tree_paths(&src.join("pkg")).len();
    common::settle_until(&mut harness, "the second folder is complete", |_| {
        tree_paths(&dst.join("pkg-1")).len() == wanted
    });
    assert!(dst.join("pkg").is_dir(), "the folder that was there stayed");
    assert!(
        std::fs::read(dst.join("pkg-1/branch00/top.txt")).is_ok(),
        "and the incoming one came in beside it, with its own tree inside"
    );
}

// ---------------------------------------------------------------- same-place paste conflicts

/// `wd/test` queued with `op` while the pane shows `wd` itself — the same-place paste, where the
/// card must say "here" and the Overwrite answer has nothing to mean.
fn same_place_scene(tag: &str, op: ClipOp) -> (Harness<'static, ZenApp>, PathBuf) {
    let wd = clean(tag);
    std::fs::create_dir_all(wd.join("test")).expect("test");
    std::fs::write(wd.join("test/inner.txt"), b"inside\n").expect("inner");
    let session = common::session(tag);
    session
        .clipboard_store(&ClipboardStore {
            op,
            sources: vec![fs_path(&wd.join("test"))],
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes the folder");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&wd));
    (build_harness(app, egui::vec2(1200.0, 800.0)), wd)
}

/// The open confirm — its question and buttons, read off the state, not the screen.
fn confirm_of(harness: &Harness<'static, ZenApp>) -> Confirm {
    match harness.state().dialogs.active() {
        Some(Dialog::Confirm(confirm)) => confirm.clone(),
        other => panic!("expected a confirm, found {other:?}"),
    }
}

fn confirm_labels(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    confirm_of(harness)
        .buttons
        .iter()
        .map(|button| button.label.clone())
        .collect()
}

fn toast_texts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|notice| notice.text.clone())
        .collect()
}

fn error_toasts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .filter(|notice| notice.level == toast::Level::Error)
        .map(|notice| notice.text.clone())
        .collect()
}

#[test]
fn a_same_place_paste_asks_a_here_question_and_offers_no_overwrite() {
    let (mut harness, wd) = same_place_scene("dlg-here-card", ClipOp::Cut);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    assert!(
        dialog_open(&harness),
        "pasting a folder into its own folder is asked about"
    );
    let card = confirm_of(&harness);
    assert!(
        card.question.contains("already here"),
        "the entry is *here*, not merely there: {:?}",
        card.question
    );
    assert_eq!(
        card.buttons
            .iter()
            .map(|button| button.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Skip", "Smart rename", "Rename…", "Cancel"],
        "the same-place card has no Overwrite button: there is nothing to overwrite"
    );
    assert!(
        wd.join("test").is_dir(),
        "and opening the question moved nothing"
    );
}

#[test]
fn a_same_place_paste_answered_skip_leaves_the_folder_and_says_it_was_here() {
    let (mut harness, wd) = same_place_scene("dlg-here-skip", ClipOp::Cut);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Skip");
    // Core's count line stays silent about *why*; the shell's SamePlace sentence may not.
    common::settle_until(&mut harness, "the honest skip line arrives", |h| {
        toast_texts(h)
            .iter()
            .any(|text| text.contains("already here"))
    });
    assert!(!dialog_open(&harness), "the question was answered");
    assert!(
        wd.join("test").is_dir() && wd.join("test/inner.txt").is_file(),
        "Skip leaves the folder exactly where it is"
    );
    let errors = error_toasts(&harness);
    assert!(
        errors.is_empty(),
        "a same-place skip is an outcome, not an error: {errors:?}"
    );
}

#[test]
fn a_same_place_cut_answered_smart_rename_lands_beside_itself() {
    let (mut harness, wd) = same_place_scene("dlg-here-rename-cut", ClipOp::Cut);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Smart rename");
    common::settle_until(&mut harness, "test-1 exists and test is gone", |_| {
        wd.join("test-1").is_dir() && !wd.join("test").exists()
    });
    assert_eq!(
        std::fs::read(wd.join("test-1/inner.txt")).expect("readable"),
        b"inside\n",
        "the tree arrived with its folder — a cut renamed in place"
    );
}

#[test]
fn a_same_place_copy_answered_smart_rename_keeps_the_original_too() {
    let (mut harness, wd) = same_place_scene("dlg-here-rename-copy", ClipOp::Copy);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Smart rename");
    common::settle_until(&mut harness, "the duplicate appears", |_| {
        wd.join("test-1").is_dir()
    });
    assert!(wd.join("test").is_dir(), "a copy keeps what it copied");
    assert!(wd.join("test-1").is_dir());
}

/// A real collision — the destination holds its own `pkg`: the card's `Rename…` opens the name
/// dialog prefilled with the first free suffixed name, and the typed name is what lands.
#[test]
fn the_conflict_rename_answer_asks_a_name_and_pastes_under_it() {
    let (mut harness, src, dst) = folder_scene("dlg-rename-flow", ClipOp::Cut, |dst| {
        std::fs::create_dir_all(dst.join("pkg")).expect("pkg");
    });
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Rename…");
    let opened = prompt(&harness);
    assert_eq!(opened.title, "Rename and paste");
    assert_eq!(opened.ok_label, "Paste");
    assert_eq!(
        opened.buffer, "pkg-1",
        "prefilled with the first free suffixed name the engine can offer"
    );
    edit_prompt(&mut harness, "renamed-folder");
    click(&mut harness, "Paste");
    common::settle_until(
        &mut harness,
        "the folder lands under the typed name",
        |_| dst.join("renamed-folder").is_dir(),
    );
    assert!(
        std::fs::read(dst.join("renamed-folder/branch00/top.txt")).is_ok(),
        "the whole tree went under the typed name"
    );
    assert!(!src.join("pkg").exists(), "a cut carries its source away");
    assert!(
        !dst.join("pkg-1").exists(),
        "the prefill is an offer, not a second result"
    );
}

#[test]
fn the_conflict_rename_prompt_refuses_a_name_the_folder_already_holds() {
    let (mut harness, src, dst) = folder_scene("dlg-rename-dupe", ClipOp::Cut, |dst| {
        std::fs::create_dir_all(dst.join("pkg")).expect("pkg");
    });
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    click(&mut harness, "Rename…");
    edit_prompt(&mut harness, "pkg");
    click(&mut harness, "Paste");
    assert!(
        dialog_open(&harness),
        "a taken name does not close the prompt: it stays with the refusal"
    );
    assert!(
        prompt(&harness)
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("is already in this folder"),
        "the refusal names the folder's own reason: {:?}",
        prompt(&harness).error
    );
    assert!(
        src.join("pkg").is_dir() && dst.join("pkg").is_dir(),
        "and nothing was pasted while the dialog is open"
    );
    assert!(
        !dst.join("pkg-1").exists(),
        "nor was anything renamed behind it"
    );
}

#[test]
fn several_collisions_hide_the_typed_rename_and_smart_rename_covers_them_all() {
    let root = clean("dlg-multi-dupe");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    for name in ["a", "b"] {
        std::fs::write(src.join(name), b"incoming\n").expect("src file");
        std::fs::write(dst.join(name), b"existing\n").expect("dst file");
    }
    let session = common::session("dlg-multi-dupe");
    session
        .clipboard_store(&ClipboardStore {
            op: ClipOp::Copy,
            sources: vec![fs_path(&src.join("a")), fs_path(&src.join("b"))],
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes both files");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dst));
    let mut harness = build_harness(app, egui::vec2(1200.0, 800.0));
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    let labels = confirm_labels(&harness);
    assert!(
        !labels.iter().any(|label| label.starts_with("Rename")),
        "one typed name cannot answer two collisions: {labels:?}"
    );
    click(&mut harness, "Smart rename");
    common::settle_until(&mut harness, "both duplicates arrive", |_| {
        dst.join("a-1").is_file() && dst.join("b-1").is_file()
    });
}

/// The pre-flight is asked of the engine, not of a listing: a destination no pane has ever read still
/// names what is in the way. The version this replaced could answer only for a directory some tab had
/// loaded, and for the first page of it.
#[test]
fn the_collision_pre_flight_answers_for_a_directory_no_pane_has_listed() {
    let root = clean("dlg-paste-cold");
    let dest = root.join("never-listed");
    build_folder(&dest.join("pkg"), 1, 1, 1);
    let session = common::session("dlg-paste-cold");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&root));
    let dest_abs = AbsPath::try_from(dest.as_path()).expect("absolute");
    let hits = app.paste_conflicts(&dest_abs, &[fs_path(&dest.join("pkg"))]);
    assert_eq!(
        hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
        vec!["pkg"],
        "a cold destination still answers its taken name"
    );
    assert!(
        hits.first().is_some_and(|hit| hit.is_dir),
        "and it says what kind of thing is in the way"
    );
}

#[test]
fn a_paste_with_no_collision_runs_without_a_question() {
    let root = clean("dlg-paste-clean");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    std::fs::write(src.join("unique.txt"), b"copy me\n").expect("src file");
    let session = common::session("dlg-paste-clean");
    session
        .clipboard_store(&ClipboardStore {
            op: ClipOp::Copy,
            sources: vec![fs_path(&src.join("unique.txt"))],
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes the copy");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dst));
    let mut harness = build_harness(app, egui::vec2(1200.0, 800.0));
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    assert!(!dialog_open(&harness), "no collision, no question");
    common::settle_until(&mut harness, "the copy lands", |_| {
        dst.join("unique.txt").is_file()
    });
}

// ----------------------------------------------------------------------------- toast stack

#[test]
fn five_notices_render_as_five_stacked_toasts_in_order() {
    let dir = tree("dlg-toasts", &["one.txt"]);
    let mut harness = pane_harness("dlg-toasts", &dir);
    let texts: Vec<String> = (0..5).map(|ix| format!("stacked notice {ix}")).collect();
    {
        let app = harness.state_mut();
        for text in &texts {
            app.notices.post(toast::Level::Info, text.clone());
        }
    }
    harness.run();
    let queue: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|notice| notice.text.clone())
        .collect();
    assert_eq!(queue, texts, "the queue is posting order, oldest first");
    for text in &texts {
        assert_eq!(
            harness.query_all_by_label(text.as_str()).count(),
            1,
            "{text} is drawn exactly once, as its own card"
        );
    }
}

#[test]
fn toasts_expire_on_their_own_clock_and_the_stack_caps() {
    let t0 = std::time::Instant::now();
    let mut state = toast::State::default();
    // Three at once, then one much later: the late one must not drag the early two down with it.
    state.post_at(t0, toast::Level::Info, "early a");
    state.post_at(t0, toast::Level::Warning, "early b");
    state.post_at(t0, toast::Level::Error, "early c");
    let late = t0 + toast::NOTICE_TTL / 2;
    state.post_at(late, toast::Level::Info, "late d");
    assert_eq!(state.queued().len(), 4, "they stack rather than replace");
    assert_eq!(
        state.expire(t0 + toast::NOTICE_TTL),
        3,
        "only the three old ones go"
    );
    assert_eq!(
        state
            .queued()
            .iter()
            .map(|n| n.text.as_str())
            .collect::<Vec<_>>(),
        vec!["late d"],
        "the young notice survives its elders"
    );
    for ix in 0..toast::NOTICE_CAP + 5 {
        state.post_at(late, toast::Level::Info, format!("flood {ix}"));
    }
    assert_eq!(
        state.queued().len(),
        toast::NOTICE_CAP,
        "a flood is capped, not stacked forever"
    );
    assert_eq!(
        state.queued().back().map(|n| n.text.clone()),
        Some(format!("flood {}", toast::NOTICE_CAP + 4)),
        "and the newest is the one that survives"
    );
}

// --------------------------------------------------------------------------- modal safety

#[test]
fn a_second_dialog_is_refused_while_one_is_open_and_keys_do_not_reach_the_panes() {
    let dir = tree("dlg-modal", &["only.txt"]);
    let mut harness = pane_harness("dlg-modal", &dir);
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    let first = prompt(&harness).title;
    // The same command again: refused, and the first dialog is untouched.
    dispatch(&mut harness, PaneSlot::Left, Command::NewFolder);
    assert_eq!(prompt(&harness).title, first, "still the first dialog");
    // While a modal is up, the panes must not eat its keys: `Select all` is a chord-backed command,
    // and its effect (every row selected) would be visible.
    let before = shown(&harness, PaneSlot::Left).sel.len();
    press(&mut harness, Chord::ctrl(Key::A));
    settle(&mut harness);
    assert_eq!(
        shown(&harness, PaneSlot::Left).sel.len(),
        before,
        "the modal owns the keyboard (plan F15)"
    );
    click(&mut harness, "Cancel");
    assert!(!dialog_open(&harness));
}

// ---------------------------------------------------------------------------------- unix bits

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("chmod {}: {e}", path.display()));
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

#[cfg(not(unix))]
fn mode_of(_path: &Path) -> u32 {
    0
}

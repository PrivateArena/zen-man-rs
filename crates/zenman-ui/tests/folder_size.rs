//! The folder-size gesture (design §11, step 6 of `docs/size-cache-design.md` §16): the 1.5 s
//! right-button hold of `app.js:93-164`, its menu row, and the cell the walk lands in.
//!
//! What this file owns that the pure cases in `panels/file_pane.rs` cannot: the **pointer**. The
//! state machine is unit-tested against a synthetic clock and a synthetic row rect; the things
//! worth proving with a real frame are that egui's row response actually says
//! `is_pointer_button_down_on` for a right press, that the press survives the frames the hold needs
//! (`kittest` advances egui's clock by `step_dt` per step, so 1.5 s is six frames and no test
//! sleeps), that a quick right-click still opens the menu, that a fired hold does not, that a press
//! released inside egui's click **dead zone** (past its 0.8 s `max_click_duration`, short of the
//! 1.5 s timer) still gets the menu out of the pane, that a file row never arms, and that a
//! right-button tremor no longer starts a file drag.
//!
//! The walk is the real engine's: `Session::dir_size` fans a job out on a worker thread, the job
//! records the cache rows, `DirSizeReady` marks the tab, and the next logic pass reads the numbers
//! back into `Tab::sizes` — the same route §10.4 built, entered now by the gesture instead of by a
//! test calling `dir_size_walk` by hand (`tests/file_pane.rs::a_walked_directory_row_paints_its_size`).

mod common;

use std::path::{Path, PathBuf};

use egui::{Event, Modifiers, PointerButton, Pos2, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::jobs::JobKind;
use zenman_core::path::FsPath;
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::menus::MenuTarget;
use zenman_ui::panels::file_pane::PaneCommand;
use zenman_ui::state::{Tab, panes_for};

/// Frames to let the shell settle after an action that starts no job.
const SETTLE: usize = 6;

/// One frame of `kittest`'s clock (`HarnessBuilder::with_step_dt`'s default is 1/4 s), so the
/// hold's 1.5 s is exactly this many steps — and no test sleeps for it.
const FRAMES_TO_FIRE: usize = 7;

fn build(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(Vec2::new(1200.0, 800.0))
        // A hold asks for the next repaint on purpose (the ring is an animation), and the walk is
        // a live job: `run()`'s default budget is for settled frames, not for these.
        .with_max_steps(64)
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

/// A single-pane shell listing [`common::listing_tree`]: `docs/` (three files, 4 111 bytes) and
/// `reports/` (one, 1 byte) above 450 bulk files.
fn pane_harness(tag: &str) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let dir = common::listing_tree(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dir));
    build(app)
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

fn shown<'h>(harness: &'h Harness<'static, ZenApp>) -> &'h Tab {
    harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|p| p.active_tab())
        .expect("the harness has a shown tab")
}

/// The absolute path of the tab's row `name`, which is the key the size map is kept under.
fn row_abs(harness: &Harness<'static, ZenApp>, name: &str) -> zenman_core::path::AbsPath {
    let tab = shown(harness);
    tab.entries
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .and_then(|entry| tab.row_abs(entry))
        .unwrap_or_else(|| panic!("`{name}` is a row of the listing"))
}

/// The size walks this tab is waiting on.
fn waiting(harness: &Harness<'static, ZenApp>) -> usize {
    shown(harness).pending_size.len()
}

/// The size walks the shell has started this session, live or not.
fn walks(harness: &Harness<'static, ZenApp>) -> usize {
    harness
        .state()
        .jobs
        .foreground
        .iter()
        .filter(|job| job.kind == JobKind::DirSize)
        .count()
}

fn hold_armed(harness: &Harness<'static, ZenApp>) -> bool {
    harness
        .state()
        .model
        .panes
        .values()
        .any(|pane| pane.hold.armed.is_some())
}

fn ring_painted(harness: &Harness<'static, ZenApp>) -> bool {
    harness.state().size_ring.is_some()
}

// --------------------------------------------------------------------------- the pointer

/// Press the right button at `at` and hold: one frame per call, `kittest`'s clock included.
fn press(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    harness.input_mut().events.push(Event::PointerMoved(at));
    harness.input_mut().events.push(Event::PointerButton {
        pos: at,
        button: PointerButton::Secondary,
        pressed: true,
        modifiers: Modifiers::default(),
    });
    harness.step();
}

/// …and let go, which is the frame whose `secondary_clicked` a fired hold owns.
fn release(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    harness.input_mut().events.push(Event::PointerButton {
        pos: at,
        button: PointerButton::Secondary,
        pressed: false,
        modifiers: Modifiers::default(),
    });
    harness.step();
    harness.step();
}

/// Hold the right button on the row labelled `name` for `frames` frames.
fn hold_row(harness: &mut Harness<'static, ZenApp>, name: &str, frames: usize) -> Pos2 {
    let at = harness.get_by_label(name).rect().center();
    press(harness, at);
    for _ in 0..frames {
        harness.step();
    }
    at
}

// ------------------------------------------------------------------------------- the tests

/// The gesture, end to end: a directory row held past the timer starts **one** walk, and the row
/// later paints the number the walk wrote.
#[test]
fn a_held_directory_row_starts_one_walk_and_then_paints_its_size() {
    let mut harness = pane_harness("size-hold");
    let docs = row_abs(&harness, "docs");
    assert!(
        shown(&harness).sizes.is_empty(),
        "an un-warmed listing knows no sizes (§10.2's `--`)"
    );
    let at = hold_row(&mut harness, "docs", FRAMES_TO_FIRE);
    // The walk is a live worker thread, so `Tab::pending_size` may already have been cleared by the
    // time the frame loop reports it — the job list is the durable record of "one walk started".
    // (`two_asks_for_one_directory_are_one_walk_and_a_gone_row_is_none` pins the dedup itself,
    // without a frame between the two asks.)
    assert_eq!(
        walks(&harness),
        1,
        "the hold fired exactly one walk ({} pending)",
        waiting(&harness)
    );
    assert!(
        !hold_armed(&harness),
        "a fired hold is over, not still armed"
    );
    assert!(!ring_painted(&harness), "and the ring went with it");
    // A second hold on the *same* row while the first is still on the books must not ask twice
    // (§11.2). The tab's `pending_size` is the dedup, and it is only cleared by the terminal event.
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::FolderSize {
            key: "docs".to_string(),
        },
    );
    // A second ask for the same directory while the first is still on the books must not start a
    // second walk (§11.2's dedup); by now the first may have been answered, in which case the
    // cache is what refuses. Either way: one job, and `walks` is the count that cannot race.
    assert_eq!(walks(&harness), 1, "the same directory, twice: one walk");
    release(&mut harness, at);
    // The walk is a worker thread and a real filesystem read, so it is waited for on the wall clock
    // (`common::settle_until`, the same helper the flat listings use).
    common::settle_until(&mut harness, "the size of docs/", |h| {
        h.state()
            .model
            .panes
            .values()
            .any(|pane| pane.tabs.iter().any(|tab| tab.sizes.contains_key(&docs)))
    });
    let sizes = shown(&harness).sizes[&docs];
    assert_eq!(
        (sizes.bytes, sizes.files),
        (9 + 6 + 4_096, Some(3)),
        "readme.md + notes.txt + big.bin, off the walk the gesture started"
    );
    assert_eq!(walks(&harness), 1, "and still exactly one walk");
    let cell = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "docs")
            .expect("`docs` is still listed");
        zenman_ui::widgets::entry_row::size_cell(entry, Some(sizes))
    };
    assert!(
        cell.contains("file") && cell != "--",
        "the row reads the number out of the tab: {cell:?}"
    );
}

/// §1.3 and the rule the design's §19 review made a blocker: a right-click that is *not* held is
/// still a right-click.
#[test]
fn a_quick_right_click_opens_the_menu_and_walks_nothing() {
    let mut harness = pane_harness("size-quick");
    let at = harness.get_by_label("docs").rect().center();
    press(&mut harness, at);
    assert!(hold_armed(&harness), "the press arms the hold at once");
    assert_eq!(waiting(&harness), 0, "but nothing is owed until 1.5 s");
    release(&mut harness, at);
    settle(&mut harness);
    assert!(
        harness.state().menu.is_some(),
        "the menu opened: {:?}",
        harness.state().menu
    );
    assert_eq!(waiting(&harness), 0, "and no walk started");
    let labels: Vec<String> = harness
        .state()
        .menu_specs()
        .iter()
        .flatten()
        .map(|spec| spec.label.clone())
        .collect();
    assert!(
        labels.contains(&"Folder size".to_string()),
        "and the menu offers the verb: {labels:?}"
    );
}

/// A hold that fired is not also a right-click: the release must not open the menu it suppressed.
#[test]
fn a_hold_that_fires_does_not_open_the_menu() {
    let mut harness = pane_harness("size-fired");
    let at = hold_row(&mut harness, "docs", FRAMES_TO_FIRE);
    assert_eq!(walks(&harness), 1, "the hold became a walk");
    release(&mut harness, at);
    settle(&mut harness);
    assert!(
        harness.state().menu.is_none(),
        "a fired hold swallowed its own release click, and opened {:?}",
        harness.state().menu.as_ref().map(|m| m.target)
    );
}

/// The **click dead zone**, which is a defect and not a hypothesis: egui stops calling a right
/// press a click at `InputOptions::max_click_duration` (0.8 s — `input_state/mod.rs:115`, read by
/// `could_any_button_be_click` at `:1551-1563`), which is *before* [`HOLD_DURATION`]'s 1.5 s. A
/// release in that window asked for nothing at all: the timer had not fired, and `row_event` saw no
/// `secondary_clicked`, so no `Context` was ever sent. Legacy opened the menu there
/// (`app.js:145-164`), so the pane now owes it — the debt of [`Hold::owed`], paid by
/// [`file_pane::show`](zenman_ui::panels::file_pane::show) as the very command the row would have
/// sent. This is the case that dies with the debt: the menu below comes from the pane, not egui.
#[test]
fn a_release_in_the_click_dead_zone_opens_the_menu_and_walks_nothing() {
    let mut harness = pane_harness("size-deadzone");
    // The press frame plus three steps of `with_step_dt`'s 1/4 s is 1.0 s of egui's clock: past
    // the 0.8 s a press has to stay a click, short of the 1.5 s that starts a walk.
    let at = hold_row(&mut harness, "docs", 3);
    assert!(
        hold_armed(&harness),
        "1.0 s is a hold: armed, and nowhere near fired"
    );
    assert_eq!(waiting(&harness), 0, "and nothing measured yet");
    release(&mut harness, at);
    settle(&mut harness);
    assert_eq!(waiting(&harness), 0, "the release started no walk");
    assert_eq!(walks(&harness), 0, "and filed no job at all");
    let target = harness.state().menu.as_ref().map(|open| open.target);
    assert!(
        matches!(target, Some(MenuTarget::Row { on_dir: true, .. })),
        "the menu the release owed opened, over the row that was held: {target:?}"
    );
    let labels: Vec<String> = harness
        .state()
        .menu_specs()
        .iter()
        .flatten()
        .map(|spec| spec.label.clone())
        .collect();
    assert!(
        labels.contains(&"Folder size".to_string()),
        "and it is the directory row's own menu: {labels:?}"
    );
}

/// The other half of the release rule: too short a hold cancels, starts nothing, and lets the menu
/// through — the timer must never be a tax on the ordinary right-click.
#[test]
fn a_release_before_the_timer_starts_no_walk_and_still_opens_the_menu() {
    let mut harness = pane_harness("size-early");
    // Three frames is 0.75 s of egui's clock: held, but short. It is also inside egui's own
    // `max_click_duration` (0.8 s), so the release still reads as a click.
    let at = hold_row(&mut harness, "docs", 2);
    assert!(hold_armed(&harness), "still holding at 0.75 s");
    release(&mut harness, at);
    settle(&mut harness);
    assert_eq!(waiting(&harness), 0, "no walk was started");
    assert_eq!(walks(&harness), 0, "and no job was ever filed");
    assert!(
        harness.state().menu.is_some(),
        "and the menu the release asked for opened"
    );
}

/// The `data-dir === "true"` gate of `app.js:99`: a file's size is `st_size`, already painted, so
/// the gesture has nothing to do on a file row (§1.7).
#[test]
fn a_file_row_never_arms() {
    let mut harness = pane_harness("size-file");
    let at = harness.get_by_label("a.txt").rect().center();
    press(&mut harness, at);
    assert!(!hold_armed(&harness), "a file row cannot arm a hold");
    for _ in 0..FRAMES_TO_FIRE {
        harness.step();
    }
    assert!(!hold_armed(&harness), "and never starts one while held");
    assert!(!ring_painted(&harness), "so there is no ring to paint");
    release(&mut harness, at);
    settle(&mut harness);
    assert_eq!(waiting(&harness), 0, "and no walk");
    // …and the file row is not broken by the gate: a *quick* right-click on it still menus. (A
    // held one does not, and that is egui's own rule, not ours: a press longer than
    // `InputOptions::max_click_duration` (0.8 s) is not a click at all — which is also why the
    // `consumed` flag below is a belt, not the braces.)
    press(&mut harness, at);
    release(&mut harness, at);
    settle(&mut harness);
    assert!(
        harness.state().menu.is_some(),
        "a quick right-click on a file row still opens its menu"
    );
}

/// The trap §11.1 names: `Response::drag_started()` is button-agnostic, so before the gate a
/// right-button tremor during a hold fired `RowEvent::DndGrab` and started a file drag.
#[test]
fn a_right_button_tremor_does_not_start_a_file_drag() {
    let mut harness = pane_harness("size-tremor");
    let start = harness.get_by_label("docs").rect().center();
    press(&mut harness, start);
    // A movement past egui's drag threshold (`max_click_dist` is 6 px) while the right button is
    // down: exactly what a holding hand does. Still inside the row, so the hold survives it.
    let jitter = Pos2::new(start.x + 12.0, start.y + 1.0);
    harness.input_mut().events.push(Event::PointerMoved(jitter));
    harness.step();
    harness.input_mut().events.push(Event::PointerMoved(start));
    harness.step();
    assert!(
        harness.state().drag.is_none(),
        "a right-drag must not grab the row for a file drag"
    );
    assert!(hold_armed(&harness), "and the hold is still alive");
    release(&mut harness, start);
    settle(&mut harness);
    assert_eq!(waiting(&harness), 0, "released early: nothing was measured");
}

/// A pointer that leaves the row is a cancelled hold, not a walk of whatever the cursor drifted on
/// to — the defect `app.js:103-146` shipped (its timer measured the *press*, wherever it ended).
#[test]
fn moving_off_the_row_cancels_the_hold() {
    let mut harness = pane_harness("size-leave");
    let at = harness.get_by_label("docs").rect().center();
    press(&mut harness, at);
    assert!(hold_armed(&harness), "the press armed on `docs`");
    // Two rows down, well outside the row's rect plus the slack.
    let away = Pos2::new(at.x, at.y + 90.0);
    harness.input_mut().events.push(Event::PointerMoved(away));
    harness.step();
    assert!(
        !hold_armed(&harness),
        "leaving the row cancels the hold, timer and all"
    );
    for _ in 0..FRAMES_TO_FIRE {
        harness.step();
    }
    assert_eq!(waiting(&harness), 0, "and nothing is measured");
    assert!(
        !hold_armed(&harness),
        "an abandoned row must not re-arm on the press egui still gives it"
    );
    release(&mut harness, away);
    settle(&mut harness);
    assert!(
        harness.state().menu.is_none(),
        "and the release of a hold the cursor left owes its row no menu: {:?}",
        harness.state().menu.as_ref().map(|m| m.target)
    );
}

/// The menu row is the same verb as the hold (§11.2), through `dispatch` and the selection.
#[test]
fn the_folder_size_menu_row_measures_the_directory() {
    let mut harness = pane_harness("size-menu");
    let docs = row_abs(&harness, "docs");
    // Right-click the row, then click its `Folder size` row — real pointer events both.
    let at = harness.get_by_label("docs").rect().center();
    press(&mut harness, at);
    release(&mut harness, at);
    settle(&mut harness);
    assert!(harness.state().menu.is_some(), "the row menu opened");
    let row = harness.get_by_label("Folder size").rect().center();
    for pressed in [true, false] {
        harness.input_mut().events.push(Event::PointerButton {
            pos: row,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::default(),
        });
    }
    harness.step();
    settle(&mut harness);
    assert_eq!(walks(&harness), 1, "the menu row started the walk");
    common::settle_until(&mut harness, "the menu's walk", |h| {
        h.state()
            .model
            .panes
            .values()
            .any(|pane| pane.tabs.iter().any(|tab| tab.sizes.contains_key(&docs)))
    });
    assert_eq!(shown(&harness).sizes[&docs].files, Some(3));
}

/// §11.2's dedup, stated where it is cheapest to state: two asks for one directory, before the
/// first has been answered, are one job — and the key that answers is the row's, so a row that has
/// gone away answers nothing at all.
#[test]
fn two_asks_for_one_directory_are_one_walk_and_a_gone_row_is_none() {
    let mut harness = pane_harness("size-dedup");
    {
        let app = harness.state_mut();
        app.run_command(
            PaneSlot::Left,
            PaneCommand::FolderSize {
                key: "docs".to_string(),
            },
        );
        app.run_command(
            PaneSlot::Left,
            PaneCommand::FolderSize {
                key: "docs".to_string(),
            },
        );
    }
    assert_eq!(
        waiting(&harness),
        1,
        "the second ask found the first on the books"
    );
    // A key that names no row is a no-op, not a panic and not a walk of the wrong directory.
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::FolderSize {
            key: "no-such-row".to_string(),
        },
    );
    assert_eq!(
        waiting(&harness),
        1,
        "and the listing's key space is the whole guard"
    );
    // …and the walk is keyed by the row's absolute path, which is the cache's key (§4).
    let docs = row_abs(&harness, "docs");
    assert_eq!(
        shown(&harness).pending_size.values().next(),
        Some(&docs),
        "the wait is filed under the path the cache will be read by"
    );
}

/// An archive listing gets nothing (§1.8): its rows' [`Tab::row_abs`] is the *container*, so a walk
/// aimed at a member would measure the `.zip`.
#[test]
fn an_archive_row_gets_nothing() {
    let root = clean("size-archive");
    let zip = root.join("box.zip");
    write_zip(&zip, &[("inner/", b""), ("inner/a.txt", b"member\n")]);
    let session = common::session("size-archive");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(
        PaneSlot::Left,
        fs_path(&zip).as_store().expect("a zip opens as a store"),
    );
    let mut harness = build(app);
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.entries
            .entries
            .iter()
            .any(|entry| entry.name == "inner" && entry.is_dir),
        "the premise: the store lists `inner/` as a directory row, and it got {:?}",
        tab.entries
            .entries
            .iter()
            .map(|e| (e.name.clone(), e.is_dir))
            .collect::<Vec<_>>()
    );
    let before = walks(&harness);
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::FolderSize {
            key: "inner".to_string(),
        },
    );
    assert_eq!(walks(&harness), before, "no walk from an archive listing");
    assert_eq!(waiting(&harness), 0, "and nothing filed as a wait");
}

// --------------------------------------------------------------------------- zip plumbing
//
// The container writer is `tests/archives.rs`'s, copied small: the point here is only that a tab
// listing a store refuses the verb.

fn clean(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"));
    common::remove_tree(&root);
    std::fs::create_dir_all(&root).expect("fixture directory");
    root
}

/// The bytes of a stored (uncompressed, so the sizes are the ones written) zip.
fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, body) in entries {
        if name.ends_with('/') {
            writer
                .add_directory(name.trim_end_matches('/'), opts)
                .expect("add a directory member");
        } else {
            writer.start_file(*name, opts).expect("start a member");
            writer.write_all(body).expect("write a member");
        }
    }
    writer.finish().expect("finish the container").into_inner()
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    std::fs::write(path, zip_bytes(entries)).expect("write the container");
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(
        zenman_core::path::AbsPath::try_from(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
}

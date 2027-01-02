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

use zenman_core::events::ChangeCause;
use zenman_core::index::intent::IndexOp;
use zenman_core::jobs::JobKind;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::services::dirs::{DirSizeOpts, SilentSink};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::menus::MenuTarget;
use zenman_ui::panels::file_pane::PaneCommand;
use zenman_ui::state::{FlatMode, Tab, panes_for};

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
        .by_origin
        .values()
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
    // Part D changed this test's expectation, deliberately: a second hold is **not** answered
    // from the cache. The row is clean by now — `measure_size` used to answer `Receipt::Done`
    // in-frame on exactly such a row — and the gesture says "measure this now", so the fresh
    // route forgets the chain and walks again. (The dedup that refuses a second ask while a job
    // is *live* is `two_asks_for_one_directory_are_one_walk_and_a_gone_row_is_none`, which asks
    // twice in one frame where the first cannot have finished.)
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::FolderSize {
            key: "docs".to_string(),
        },
    );
    assert_eq!(
        walks(&harness),
        2,
        "a clean cached row does not answer a hold: the gesture walks again"
    );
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
/// egui suppresses a click at 1.75 s on its own (the reviewer's finding 7a: this assertion held even
/// with `Hold::consumed` deleted), so what is under test here is the *debt* — the fire drops the
/// press record, and a row the walk already answered is not owed a menu on top of it. Delete that
/// line and this test dies; the flag's own story is pinned where the flag lives, in
/// `file_pane::tests::a_fired_hold_swallows_one_click_and_nothing_after_it`.
#[test]
fn a_fired_hold_opens_no_menu_on_its_release() {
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

/// The **file row's** half of the dead zone, which the commit that closed the directory row's left
/// open: the debt was keyed to the *hold*, and a file row can never arm one, so a right press held
/// past egui's 0.8 s opened nothing at all — “I right-clicked and nothing happened”, on the other
/// half of the rows (review finding 4). The timer stays a directory's; the menu does not.
#[test]
fn a_press_on_a_file_row_in_the_dead_zone_opens_its_menu() {
    let mut harness = pane_harness("size-file-deadzone");
    // The press frame plus three steps of `with_step_dt`'s 1/4 s is 1.0 s: past the window egui
    // still calls a press a click, short of the 1.5 s a walk needs — and a file row has no 1.5 s.
    let at = hold_row(&mut harness, "a.txt", 3);
    assert!(!hold_armed(&harness), "a file row arms no timer (§1.7)");
    assert!(
        !ring_painted(&harness),
        "so there is no ring while it waits"
    );
    release(&mut harness, at);
    settle(&mut harness);
    assert_eq!(walks(&harness), 0, "and it walked nothing at all");
    let target = harness.state().menu.as_ref().map(|open| open.target);
    assert!(
        matches!(target, Some(MenuTarget::Row { on_dir: false, .. })),
        "the release was owed the file row's own menu: {target:?}"
    );
    let labels: Vec<String> = harness
        .state()
        .menu_specs()
        .iter()
        .flatten()
        .map(|spec| spec.label.clone())
        .collect();
    assert!(
        !labels.contains(&"Folder size".to_string()),
        "and it is a file's menu, not a directory's: {labels:?}"
    );
}

/// The band below the rows, the third case of the same finding. The band *can* see the press —
/// `show` allocates it every frame — but not on the release frame, where egui has already dropped
/// the flag for a `Sense::click()` rect; the debt is therefore recorded while the flag is still up.
#[test]
fn a_press_on_the_background_band_in_the_dead_zone_opens_its_menu() {
    let session = common::session("size-band");
    let dir = common::nested_tree("size-band");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dir));
    let mut harness = build(app);
    // Empty space below the three rows of `nested_tree`, inside the listing.
    let last = harness.get_by_label("top.txt").rect();
    let at = Pos2::new(last.center().x, last.max.y + 40.0);
    press(&mut harness, at);
    for _ in 0..3 {
        harness.step();
    }
    assert_eq!(walks(&harness), 0, "a press on nothing measures nothing");
    release(&mut harness, at);
    settle(&mut harness);
    let target = harness.state().menu.as_ref().map(|open| open.target);
    assert!(
        matches!(target, Some(MenuTarget::Background)),
        "the band's own menu opened over the release egui refused to call a click: {target:?}"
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
    assert!(
        harness.state().menu.is_some(),
        "…and the release of a long press on a file row is owed its menu like any other row's \n         (see [`a_press_on_a_file_row_in_the_dead_zone_opens_its_menu`])"
    );
    // A *quick* right-click on the same row menus the same way, through egui's own click: the debt
    // is a fallback, never a replacement.
    harness.key_press(egui::Key::Escape);
    settle(&mut harness);
    assert!(
        harness.state().menu.is_none(),
        "the fixture: Escape closed it"
    );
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

/// Part D's selection route: `Folder size` over several selected directories asks the engine to
/// forget the whole selection **once** — one `size_reset`, one flush, one fsync — and then walks
/// **each** directory. The session is durable here because the thing counted is commits: a
/// memory-only cache has none to count.
#[test]
fn a_folder_size_over_a_selection_resets_once_and_walks_every_directory() {
    let root = clean("size-multi-fresh");
    let run = root.join(".run"); // the data dir: a sibling, never an ancestor (§9.5)
    let listing = root.join("listing");
    for (dir, file, bytes) in [("a", "a.txt", 7usize), ("b", "b.txt", 11)] {
        std::fs::create_dir_all(listing.join(dir)).expect("fixture directory");
        std::fs::write(listing.join(dir).join(file), vec![b'x'; bytes]).expect("fixture file");
    }
    std::fs::create_dir_all(run.join("probe")).expect("probe dir");
    let (session, _notes) = zenman_core::session::Session::open(
        zenman_core::session::SessionPaths::new(
            run.join("config.json"),
            run.join("action.log"),
            Some(run.join("zen-man.db")),
            run.join("probe"),
        )
        .with_db_open(1, std::time::Duration::from_millis(1)),
        zenman_core::store::config::ZenConfig::default(),
        std::sync::Arc::new(common::NoDesktopEnv::new())
            as std::sync::Arc<dyn zenman_core::platform::Env>,
        zenman_core::limits::Limits::default(),
    )
    .expect("a session opens over a fresh directory");
    for _ in 0..2_500 {
        if session.size_cache().is_ready() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&listing));
    let mut harness = build(app);
    settle(&mut harness);
    // Warm both directories, durably: the gesture below is aimed at a cache that **can** answer,
    // which is exactly the case the old shortcut used to answer synchronously.
    for name in ["a", "b"] {
        harness
            .state()
            .session
            .dir_size_walk(
                &row_abs(&harness, name),
                &DirSizeOpts::default(),
                &zenman_core::jobs::CancelToken::new(),
                &SilentSink,
            )
            .expect("the warm walk");
    }
    harness.state().session.flush_sizes();
    let before = harness.state().session.size_cache().durable_commits();
    // Select both directories and ask once: the click seam's own algebra, one plain click and
    // one ctrl-add.
    {
        let app = harness.state_mut();
        let tab = app.model.tab_at_mut((PaneSlot::Left, 0)).expect("the tab");
        let key_at = |ix: usize| match ix {
            0 => Some("a"),
            1 => Some("b"),
            _ => None,
        };
        tab.sel.apply(
            zenman_ui::widgets::virtual_list::SelKind::Single,
            0,
            2,
            key_at,
        );
        tab.sel
            .apply(zenman_ui::widgets::virtual_list::SelKind::Add, 1, 2, key_at);
        assert_eq!(tab.sel.len(), 2, "both directories are selected");
    }
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::FolderSize, &ctx);
    assert_eq!(walks(&harness), 2, "one walk per selected directory");
    assert_eq!(
        harness.state().session.size_cache().durable_commits(),
        before + 1,
        "the reset of a whole selection is one fsync, not one per directory"
    );
}

// ------------------------------------------------------------- a toast belongs to the shown tab
//
// Part A's contract, at the seam that owns it: `route` gives a failed job's error to the asking
// tab, but only raises the toast when the asking tab is the shown tab of its pane — or when no
// tab owns the job at all. The F5 scenario this removes: every background tab rooted at a
// deleted directory re-runs its List job on every reload, and each one used to post an Error
// toast about a folder the user cannot see.

/// A tracked job slot paneled to the left, owned by `tab` (or by nobody).
fn job_slot(
    id: zenman_core::jobs::JobId,
    origin: zenman_core::session::Origin,
    tab: Option<zenman_ui::state::TabId>,
) -> zenman_ui::jobs_ui::JobSlot {
    zenman_ui::jobs_ui::JobSlot {
        id,
        origin,
        kind: JobKind::List,
        label: "listing".into(),
        pane: Some(PaneSlot::Left),
        tab,
        frac: 0.0,
        spinner: true,
        live: true,
        current: None,
        bytes_done: 0,
        bytes_total: None,
        files_done: 0,
        files_total: None,
        phase: zenman_core::jobs::JobPhase::default(),
    }
}

/// One failed List job with the typed error `route` writes onto the asking tab.
fn failed_list(
    id: zenman_core::jobs::JobId,
    origin: zenman_core::session::Origin,
) -> zenman_core::events::EngineEvent {
    zenman_core::events::EngineEvent::JobFinished {
        id,
        kind: JobKind::List,
        origin,
        outcome: zenman_core::jobs::JobOutcome {
            status: zenman_core::jobs::JobStatus::Failed,
            summary: "listing failed".into(),
            moved: Vec::new(),
            warnings: Vec::new(),
            error: Some("no such directory".into()),
            bytes_copied: 0,
        },
        payload: zenman_core::events::JobPayload::None,
        error: Some(std::sync::Arc::new(
            zenman_core::error::CoreError::NotFound {
                path: "/gone".into(),
                source_path: None,
            },
        )),
    }
}

#[test]
fn a_failed_job_on_a_hidden_tab_sets_the_error_and_posts_no_toast() {
    // (was: every failed job toasted, shown tab or not — part A asked for the gate, and this
    // suite had no case either way; the active-tab half keeps the old promise alive.)
    let mut harness = pane_harness("size-hidden-fail");
    // A second tab in the pane, **not** active: the shown tab stays index 0.
    let hidden = {
        let app = harness.state_mut();
        let id = app.model.next_tab_id();
        let pane = app.model.pane_mut(PaneSlot::Left);
        pane.tabs.push(Tab::new(id, FsPath::ROOT, "/gone"));
        assert_eq!(pane.active, 0, "the new tab is not the shown tab");
        id
    };
    let notices = {
        let app = harness.state_mut();
        let origin = zenman_core::session::Origin(101);
        app.jobs.by_origin.insert(
            origin,
            job_slot(zenman_core::jobs::JobId(101), origin, Some(hidden)),
        );
        zenman_ui::jobs_ui::route(
            &mut app.jobs,
            &mut app.model,
            failed_list(zenman_core::jobs::JobId(101), origin),
        )
    };
    assert!(
        !notices
            .iter()
            .any(|(level, _)| *level == zenman_ui::widgets::toast::Level::Error),
        "a hidden tab's failure is not a toast: {notices:?}"
    );
    assert!(
        harness
            .state()
            .model
            .tab_at((PaneSlot::Left, 1))
            .expect("the hidden tab")
            .error
            .is_some(),
        "the error still belongs to the asking tab"
    );
    // The same failure on the **shown** tab still toasts.
    let shown_id = harness.state().model.panes[&PaneSlot::Left].tabs[0].id;
    let notices = {
        let app = harness.state_mut();
        let origin = zenman_core::session::Origin(102);
        app.jobs.by_origin.insert(
            origin,
            job_slot(zenman_core::jobs::JobId(102), origin, Some(shown_id)),
        );
        zenman_ui::jobs_ui::route(
            &mut app.jobs,
            &mut app.model,
            failed_list(zenman_core::jobs::JobId(102), origin),
        )
    };
    assert!(
        notices
            .iter()
            .any(|(level, _)| *level == zenman_ui::widgets::toast::Level::Error),
        "a failure the user can see is still an Error toast: {notices:?}"
    );
    // …and a job no tab owns speaks up too (there is no tab to keep the error).
    let notices = {
        let app = harness.state_mut();
        let origin = zenman_core::session::Origin(103);
        zenman_ui::jobs_ui::route(
            &mut app.jobs,
            &mut app.model,
            failed_list(zenman_core::jobs::JobId(103), origin),
        )
    };
    assert!(
        notices
            .iter()
            .any(|(level, _)| *level == zenman_ui::widgets::toast::Level::Error),
        "an unowned job still raises its failure: {notices:?}"
    );
}

// --------------------------------------------------------------------- the refresh pass (§10.4)
//
// The gesture is the shell's loudest writer, but `Tab.sizes` is a cache of the engine's answer, and
// §2's rule — a number is painted only while the engine believes it — has to hold in that layer too.
// These three are the shapes review finding 1 named: the row whose directory was mutated from
// somewhere else, the row whose total the user just declared untrustworthy, and the flat listing
// where one mutation invalidates a whole chain of rows at once.

/// The absolute path of a fixture file, or a panic that says which one failed.
fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Walk one directory of the fixture and hand the answer to the tab that shows it as a row — the
/// landing `DirSizeReady` + `refresh_stale_sizes` do together, run here by hand so the test starts
/// from a tab that *believes a number*.
fn measure_and_land(harness: &mut Harness<'static, ZenApp>, path: &AbsPath) {
    harness
        .state()
        .session
        .dir_size_walk(
            path,
            &DirSizeOpts {
                prune: false,
                ..DirSizeOpts::default()
            },
            &zenman_core::jobs::CancelToken::new(),
            &SilentSink,
        )
        .expect("the fixture's directory walks");
    harness.state_mut().model.mark_sizes_stale(path);
    settle(harness);
}

/// `<scratch>/zenman-ui-fixture-<tag>/listing`: one directory row (`child`, two files, 20 bytes)
/// beside a plain file row. The shape review finding 1's repro needs — and rebuilt from an empty
/// directory, because these tests write into it and a previous run's `note.txt` would move every
/// number the assertions quote.
fn parent_child_tree(tag: &str) -> PathBuf {
    let root = clean(tag);
    let listing = root.join("listing");
    std::fs::create_dir_all(listing.join("child")).expect("fixture directory");
    std::fs::write(listing.join("child/f1.txt"), vec![b'x'; 10]).expect("fixture write");
    std::fs::write(listing.join("child/f2.txt"), vec![b'x'; 10]).expect("fixture write");
    std::fs::write(listing.join("sibling.txt"), b"row\n").expect("fixture write");
    listing
}

/// A single-pane shell listing [`parent_child_tree`].
fn child_harness(tag: &str) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let dir = parent_child_tree(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&dir));
    build(app)
}

/// A paste into a directory that is a **row of another tab** takes that row's number back. The tab
/// listing the changed directory is re-listed by the `DirChanged` (it lists `path` or below); the
/// tab showing it as a row is not, and used to keep painting the total the mutation had just
/// deleted, for the rest of the session.
#[test]
fn a_mutation_inside_a_directory_row_takes_its_number_back() {
    let mut harness = child_harness("size-invalidate");
    let docs = row_abs(&harness, "child");
    measure_and_land(&mut harness, &docs);
    assert_eq!(
        shown(&harness).sizes.get(&docs).map(|s| s.bytes),
        Some(20),
        "the fixture: the tab believes the number the walk landed"
    );
    // A file lands *inside* `child`. §9.2 deletes the row for `child` and for every ancestor of it,
    // and the `DirChanged` names `child` — whose parent this tab lists, and whose row this is.
    std::fs::write(docs.as_path().join("note.txt"), b"pasted\n").expect("fixture write");
    harness.state().session.note_index_all(&[IndexOp::Created {
        path: abs(&docs.as_path().join("note.txt")),
    }]);
    harness
        .state()
        .session
        .invalidate(&fs_path(docs.as_path()), ChangeCause::LocalJob);
    // The wall clock, not the frame count: `DirService::invalidate` coalesces on a real-time window
    // (`DirService::inner.coalesce`), and kittest's fake clock never advances it — which is the
    // same reason `common::settle_until` exists for the flat listings.
    common::settle_until(&mut harness, "`docs/` going back to `--`", |h| {
        h.state()
            .model
            .panes
            .values()
            .all(|pane| pane.tabs.iter().all(|tab| !tab.sizes.contains_key(&docs)))
    });
    assert_eq!(
        harness.state().session.dir_sizes(&[&docs]),
        vec![None],
        "the engine stopped believing `docs/`"
    );
    assert!(
        !shown(&harness).sizes.contains_key(&docs),
        "…and the tab stopped painting it: §2 prefers `--` to a number the engine deleted, and the\n         refresh pass is the only place that can say so (the row was never re-listed: {} rows)",
        shown(&harness).entries.entries.len()
    );
}

/// The verb the user themselves reaches for when a number looks wrong: `Recalculate` (and the hold
/// over a row that already has one) deletes the row and re-walks it. The pass that runs afterwards
// used to skip the row *because* the tab had a value for it — so the row next door kept the number
/// the user had just declared untrustworthy while the engine answered something else entirely.
#[test]
fn a_re_measured_row_lands_its_new_number_instead_of_keeping_its_old_one() {
    let mut harness = child_harness("size-recalc");
    let docs = row_abs(&harness, "child");
    measure_and_land(&mut harness, &docs);
    assert_eq!(shown(&harness).sizes[&docs].bytes, 20, "the fixture");
    // 5 000 bytes arrive by a route the app knows nothing about — the same shape as a foreign
    // write — and then the user asks for the truth.
    std::fs::write(docs.as_path().join("late.bin"), vec![b'x'; 5_000]).expect("fixture write");
    let origin = harness.state().session.next_origin();
    assert!(
        matches!(
            harness.state().session.dir_size_fresh(&docs, origin),
            zenman_core::session::Receipt::Running { .. }
        ),
        "a directory the cache believes is re-measured by a job, which is what makes the landing\n         the moment the row has to be re-asked"
    );
    common::settle_until(&mut harness, "the fresh walk landing on the row", |h| {
        h.state().model.panes.values().any(|pane| {
            pane.tabs
                .iter()
                .any(|tab| tab.sizes.get(&docs).is_some_and(|s| s.bytes == 5_020))
        })
    });
    assert_eq!(
        shown(&harness).sizes[&docs].bytes,
        5_020,
        "the row shows the number the walk it asked for wrote, not the one it had"
    );
}

/// A flat (`Mixed`) listing shows several generations of ancestors of any mutated path, so one
/// delete inside `beta/inner` invalidates the `beta/inner` row, the `beta` row, and the root's —
/// while a sibling row nobody is an ancestor of keeps its number. This is the case the old
/// insert-only pass got worst: the rows it already believed were the rows it never re-asked.
#[test]
fn one_delete_in_a_flat_listing_empties_its_whole_ancestor_chain() {
    let session = common::session("size-flat");
    let nested = common::nested_tree("size-flat");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&nested));
    let mut harness = build(app);
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::SetFlat(FlatMode::Mixed));
    common::settle_until(&mut harness, "the flat page", |h| {
        h.state()
            .model
            .panes
            .values()
            .any(|pane| pane.tabs.iter().any(|tab| tab.entries.entries.len() >= 8))
    });
    let root = abs(nested.as_path());
    let inner = abs(&nested.join("beta/inner"));
    measure_and_land(&mut harness, &root);
    let beta = abs(&nested.join("beta"));
    let alpha = abs(&nested.join("alpha"));
    assert!(
        shown(&harness).sizes.contains_key(&beta) && shown(&harness).sizes.contains_key(&inner),
        "the fixture: a tab that believes two generations of one chain: {:?}",
        shown(&harness).sizes.keys().collect::<Vec<_>>()
    );
    // Take `b2.txt` away. §9.2's answer is `beta/inner`, `beta` and the root — three rows gone.
    let gone = abs(&nested.join("beta/inner/b2.txt"));
    std::fs::remove_file(gone.as_path()).expect("fixture delete");
    harness
        .state()
        .session
        .note_index_all(&[IndexOp::Deleted { path: gone }]);
    harness
        .state()
        .session
        .invalidate(&fs_path(&nested.join("beta/inner")), ChangeCause::LocalJob);
    common::settle_until(&mut harness, "the ancestor chain going back to `--`", |h| {
        h.state()
            .model
            .panes
            .values()
            .all(|pane| pane.tabs.iter().all(|tab| !tab.sizes.contains_key(&beta)))
    });
    let sizes = &shown(&harness).sizes;
    assert!(
        !sizes.contains_key(&inner) && !sizes.contains_key(&beta),
        "both rows of the chain fall back to `--` with the engine: {:?}",
        sizes.keys().collect::<Vec<_>>()
    );
    assert!(
        sizes.contains_key(&alpha),
        "and the sibling that no op named keeps the number it had"
    );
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

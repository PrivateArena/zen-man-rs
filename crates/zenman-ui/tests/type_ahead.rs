//! Type-ahead (`crate::typing::TypeAhead`, `ZenApp::type_ahead_pass`, `ZenApp::type_ahead_jump`),
//! driven through the real shell: a live `Session`, a real directory, real `Event::Text`
//! keystrokes exactly as `egui-winit` delivers a bare printable key.
//!
//! What this file owns (the behavioural half of `crate::typing`'s module docs):
//!
//! * **the jump** — a bare letter moves the cursor (`SelKind::Single`, asserted on
//!   `Selection::origin`) onto the first row of the strongest tier that answers the buffer,
//!   and **hides nothing**: `RowOrder::build(tab).len()` keeps counting every fixture row;
//! * **the buffer** — a second letter narrows it (`d` → `o` stays, `v` reaches `dove.txt`),
//!   the same letter three times cycles the rows that answer it, a letter no name answers
//!   moves nothing while the buffer keeps growing, `Backspace` drops one character and
//!   re-jumps, `Escape` forgets the run — and the next letter starts a fresh buffer;
//! * **the swallowed chords** — `Backspace` must not become `Command::GoUp` (the tab's path
//!   stays put) and `Escape` must not become `Command::SelectNone` (the selection survives);
//! * **the `h` collision** — bare <kbd>H</kbd> is Go's action-log chord *and* a letter: the
//!   log opens only when no shown name answers `h`; when one does, the letter jumps and the
//!   log stays shut (the key event and the `Event::Text` ride the same frame, because that
//!   is what a real backend sends and the collision logic reads both);
//! * **ownership** — the buffer and the jump belong to the shown tab of the *active* pane,
//!   and not to the other pane's tab;
//! * **the modal door** — with the quick-find dialog open (`Ctrl+F`) the letter types into
//!   the dialog, not into the listing's buffer.
//!
//! The tiering itself (prefix > word-start > substring, the cyclic scan, the doubled-letter
//! "next one") is pinned exactly by `typing.rs`'s own unit tests; this suite pins that the
//! shell *reaches* those rules through real keystrokes and real state, on names chosen to
//! separate the tiers. Assertions are on **row keys** (`Tab::row_key` — the name in an
//! ordinary directory), never on indices, so the tests survive the dirs-first sort.

mod common;

use std::path::{Path, PathBuf};

use egui::Key;
use egui_kittest::Harness;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::Dialog;
use zenman_ui::keymap::Chord;
use zenman_ui::panels::file_pane::RowOrder;
use zenman_ui::state::{Tab, panes_for};

/// Frames to let the shell settle after a non-job action (same budget as `tests/keymap.rs`).
const SETTLE: usize = 6;

/// The shared type-ahead fixture: names chosen to separate the tiers.
///
/// `apple.txt` / `application.log` split the prefix tier from the substring tier (`a` lands
/// on the nearer prefix, `p` answers the word `application` only); `dog` / `dove` give the
/// doubled-letter cycle two rows; `my-report.txt` is the word-start answer; `report.pdf` is
/// the prefix answer `r` must prefer.
const NAMES: &[&str] = &[
    "apple.txt",
    "application.log",
    "banana.md",
    "dog.txt",
    "dove.txt",
    "my-report.txt",
    "orange.txt",
    "report.pdf",
];

// --------------------------------------------------------------------- harness plumbing

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// A flat root of exactly these files (the trees persist between runs, so the old one goes
/// first — the `tests/quick_find.rs` pattern).
fn tree(tag: &str, files: &[&str]) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    std::fs::create_dir_all(&root).expect("fixture root");
    for name in files {
        std::fs::write(root.join(name), "type-ahead fixture\n").expect("fixture file");
    }
    root
}

fn fixture_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

fn build_harness(app: ZenApp, size: egui::Vec2) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(size)
        // Jobs and the `DirChanged` coalescing window make a frame loop outlive the
        // builder's 4-step settle budget (the same reason `tests/keymap.rs` raises it).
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

/// A single-pane shell showing a fixture root of exactly `files`.
fn pane_harness(tag: &str, files: &[&str]) -> Harness<'static, ZenApp> {
    let dir = tree(tag, files);
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&dir));
    build_harness(app, egui::vec2(1200.0, 800.0))
}

/// A two-pane shell: `left` in [`PaneSlot::Left`], `right` in [`PaneSlot::Right`]
/// (the `tests/keymap.rs` builder).
fn split_harness(tag: &str, left: &Path, right: &Path) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Split));
    app.open_tab(PaneSlot::Left, fixture_path(left));
    app.open_tab(PaneSlot::Right, fixture_path(right));
    build_harness(app, egui::vec2(1600.0, 800.0))
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

/// Push one real key event and run a frame — the chord arrives through egui's event queue
/// exactly as a physical press would (the `tests/keymap.rs` helper).
fn press(harness: &mut Harness<'static, ZenApp>, chord: Chord) {
    harness.input_mut().events.push(chord.event());
    harness.run();
    harness.run();
}

/// One bare printable character: exactly the `Event::Text` a real backend pushes for an
/// unmodified key (`tests/quick_find.rs`'s driver; no key event is needed — and pushing one
/// would only feed the *keymap*, which is the point of the `h` test below, not of these).
fn type_char(harness: &mut Harness<'static, ZenApp>, c: char) {
    harness
        .input_mut()
        .events
        .push(egui::Event::Text(c.to_string()));
    harness.run();
}

/// Bare <kbd>H</kbd> the way a real backend sends it: the key event the keymap reads *and*
/// the `Event::Text` the buffer reads, in the same frame.
fn press_bare_h(harness: &mut Harness<'static, ZenApp>) {
    let chord = Chord::parse("H").expect("the bare-H chord parses");
    let input = harness.input_mut();
    input.events.push(chord.event());
    input.events.push(egui::Event::Text("h".to_string()));
    harness.run();
    harness.run();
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

/// The visible order's length — the "hides nothing" probe.
fn order_len(tab: &Tab) -> usize {
    RowOrder::build(tab).len()
}

/// The shown tab's cursor (the `SelKind::Single` origin `cursor_to_row` leaves behind).
fn origin(harness: &Harness<'static, ZenApp>, slot: PaneSlot) -> Option<String> {
    shown(harness, slot).sel.origin().map(str::to_owned)
}

// --------------------------------------------------------------------------- the jump

#[test]
fn a_bare_letter_jumps_the_cursor_and_hides_nothing() {
    let mut harness = pane_harness("type-ahead-jump", NAMES);
    let before = order_len(shown(&harness, PaneSlot::Left));
    assert_eq!(before, NAMES.len(), "the fixture lists every row");

    type_char(&mut harness, 'a');

    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.sel.origin(),
        Some("apple.txt"),
        "`a` takes the nearest prefix answer, not the substring of `banana`"
    );
    assert_eq!(tab.type_ahead.text(), "a", "the buffer holds the letter");
    assert_eq!(
        order_len(tab),
        NAMES.len(),
        "type-ahead hides nothing: every row stays in the order"
    );
    assert!(
        tab.sel.contains("apple.txt"),
        "the cursor is a `Single` selection, and the only one"
    );
    assert_eq!(tab.sel.len(), 1, "the jump selects exactly one row");
}

#[test]
fn a_second_letter_narrows_the_buffer_and_a_third_reaches_the_longer_name() {
    let mut harness = pane_harness("type-ahead-narrow", NAMES);

    type_char(&mut harness, 'd');
    assert_eq!(origin(&harness, PaneSlot::Left).as_deref(), Some("dog.txt"));

    type_char(&mut harness, 'o');
    {
        let tab = shown(&harness, PaneSlot::Left);
        assert_eq!(tab.type_ahead.text(), "do", "the buffer grew in place");
        assert_eq!(
            tab.sel.origin(),
            Some("dog.txt"),
            "`do` still names the row the cursor stands on — the scan starts *at* the cursor"
        );
    }

    type_char(&mut harness, 'v');
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(tab.type_ahead.text(), "dov");
    assert_eq!(
        tab.sel.origin(),
        Some("dove.txt"),
        "`dov` answers only `dove.txt`, so the cursor moves"
    );
    assert_eq!(order_len(tab), NAMES.len(), "and still nothing is hidden");
}

#[test]
fn the_same_letter_three_times_cycles_the_matches() {
    let mut harness = pane_harness("type-ahead-cycle", NAMES);

    // Press 1: the first `d` name from the (cursor-less) top.
    type_char(&mut harness, 'd');
    assert_eq!(origin(&harness, PaneSlot::Left).as_deref(), Some("dog.txt"));

    // Press 2: `dd` answers nothing, so it means "the next `d`".
    type_char(&mut harness, 'd');
    assert_eq!(
        origin(&harness, PaneSlot::Left).as_deref(),
        Some("dove.txt")
    );

    // Press 3: the cycle wraps back to the first.
    type_char(&mut harness, 'd');
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.sel.origin(),
        Some("dog.txt"),
        "the scan is cyclic: the third `d` wraps past `dove.txt` back to `dog.txt`"
    );
    assert_eq!(
        tab.type_ahead.text(),
        "d",
        "the doubled letter keeps the buffer as it stands"
    );
    assert_eq!(order_len(tab), NAMES.len());
}

#[test]
fn a_letter_answering_a_word_start_wins_over_a_plain_substring() {
    // `arrow.txt` contains an `r` mid-name; only `my-report.txt` has a *word* starting with
    // one, and the word tier outranks the substring tier (`typing.rs`, `Tier::Word`).
    let mut harness = pane_harness("type-ahead-word", &["arrow.txt", "my-report.txt"]);
    type_char(&mut harness, 'r');
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.sel.origin(),
        Some("my-report.txt"),
        "`r` lands on the word start, not on the earlier substring"
    );
    assert_eq!(order_len(tab), 2, "the loser stays visible");
}

#[test]
fn a_letter_no_name_answers_moves_nothing_and_the_buffer_keeps_growing() {
    let mut harness = pane_harness("type-ahead-miss", NAMES);
    type_char(&mut harness, 'd');
    assert_eq!(origin(&harness, PaneSlot::Left).as_deref(), Some("dog.txt"));

    // `dx` answers nothing — and the *previous* needle still did, so the cursor holds while
    // the buffer keeps the miss: the next character may be the one that lands (typing
    // through `zz` to reach `zzyzzy`, `type_ahead_pass`'s tail comment).
    type_char(&mut harness, 'x');
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.sel.origin(),
        Some("dog.txt"),
        "a letter nothing answers leaves the selection exactly where it was"
    );
    assert_eq!(tab.type_ahead.text(), "dx", "the buffer absorbed the miss");
    assert_eq!(order_len(tab), NAMES.len());
}

// --------------------------------------------------------------------------- the chords it eats

#[test]
fn backspace_shortens_the_buffer_and_does_not_go_up_a_folder() {
    let mut harness = pane_harness("type-ahead-backspace", NAMES);
    let path_before = shown(&harness, PaneSlot::Left).path.clone();

    type_char(&mut harness, 'd');
    type_char(&mut harness, 'o');
    assert_eq!(origin(&harness, PaneSlot::Left).as_deref(), Some("dog.txt"));

    // The buffer is live, so `Backspace` is the buffer's key: one character back, re-jump,
    // and the `Command::GoUp` bound to the very same chord must be swallowed.
    press(&mut harness, Chord::key(Key::Backspace));

    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(tab.type_ahead.text(), "d", "one character dropped");
    assert_eq!(
        tab.sel.origin(),
        Some("dog.txt"),
        "the shorter needle re-jumped — and `dog.txt` still answers `d` from where it stands"
    );
    assert_eq!(tab.path, path_before, "Backspace did NOT go up a folder");
    assert_eq!(order_len(tab), NAMES.len(), "and still nothing is hidden");
}

#[test]
fn escape_cancels_the_buffer_and_keeps_the_selection() {
    let mut harness = pane_harness("type-ahead-escape", NAMES);
    type_char(&mut harness, 'a');
    assert_eq!(
        origin(&harness, PaneSlot::Left).as_deref(),
        Some("apple.txt")
    );

    // A live buffer spends Escape: the buffer is gone and `Command::SelectNone` — the very
    // command the bare Escape is bound to — must not run.
    press(&mut harness, Chord::key(Key::Escape));
    {
        let tab = shown(&harness, PaneSlot::Left);
        assert!(
            tab.type_ahead.text().is_empty(),
            "Escape cancelled the buffer"
        );
        assert_eq!(
            tab.sel.origin(),
            Some("apple.txt"),
            "Escape did not clear the selection: the cursor keeps the row the buffer chose"
        );
        assert!(
            tab.sel.contains("apple.txt"),
            "and the row is still selected"
        );
    }

    // The next letter starts over: a fresh one-character buffer, not `a` + `d`.
    type_char(&mut harness, 'd');
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.type_ahead.text(),
        "d",
        "a fresh buffer, not a continuation"
    );
    assert_eq!(
        tab.sel.origin(),
        Some("dog.txt"),
        "and it jumps against the whole listing from the cursor"
    );
}

// --------------------------------------------------------------------------- the h collision

#[test]
fn bare_h_jumps_when_a_name_answers_it_and_the_log_stays_shut() {
    let mut harness = pane_harness(
        "type-ahead-h-listing",
        &["hedge.txt", "dog.txt", "report.pdf"],
    );
    press_bare_h(&mut harness);
    let tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        tab.sel.origin(),
        Some("hedge.txt"),
        "a shown name answers `h`, so the listing wins the letter"
    );
    assert_eq!(
        tab.type_ahead.text(),
        "h",
        "the letter went into the buffer"
    );
    assert!(
        !harness.state().model.log_panel.is_shown(),
        "the action log stayed shut: the `H` chord was swallowed by the jump"
    );
}

#[test]
fn bare_h_opens_the_log_when_no_name_answers_it() {
    // No shown name answers `h` at any tier, so the buffer was empty, no jump was possible,
    // and the letter is Go's again (`action-log-init.js:16`).
    let mut harness = pane_harness("type-ahead-h-log", &["apple.txt", "dog.txt", "report.pdf"]);
    press_bare_h(&mut harness);
    let tab = shown(&harness, PaneSlot::Left);
    assert!(
        harness.state().model.log_panel.is_shown(),
        "the log opened: `h` was nobody's answer here"
    );
    assert_eq!(
        origin(&harness, PaneSlot::Left),
        None,
        "and the cursor did not move"
    );
    assert!(
        tab.type_ahead.text().is_empty(),
        "the letter went to the chord, not to the buffer"
    );
}

// --------------------------------------------------------------------------- ownership

#[test]
fn the_buffer_and_the_jump_belong_to_the_active_pane() {
    let left = tree("type-ahead-split-left", &["left-dog.txt", "left-apple.txt"]);
    let right = tree(
        "type-ahead-split-right",
        &["right-dove.txt", "right-apple.txt"],
    );
    let mut harness = split_harness("type-ahead-split", &left, &right);
    // The way a click on the right pane would (`tests/keymap.rs`'s routing).
    harness.state_mut().model.active_pane = PaneSlot::Right;

    type_char(&mut harness, 'd');

    let right_tab = shown(&harness, PaneSlot::Right);
    assert_eq!(
        right_tab.sel.origin(),
        Some("right-dove.txt"),
        "the active pane's cursor took the jump"
    );
    assert_eq!(
        right_tab.type_ahead.text(),
        "d",
        "and its buffer holds the letter"
    );

    let left_tab = shown(&harness, PaneSlot::Left);
    assert_eq!(
        left_tab.sel.origin(),
        None,
        "the other pane's cursor did not move"
    );
    assert!(
        left_tab.type_ahead.text().is_empty(),
        "the buffer is per-tab: the left tab typed nothing"
    );
}

#[test]
fn a_letter_with_a_dialog_open_types_into_the_dialog_not_the_listing() {
    let mut harness = pane_harness("type-ahead-dialog", NAMES);
    press(&mut harness, Chord::ctrl(Key::F));
    assert!(
        matches!(harness.state().dialogs.active(), Some(Dialog::QuickFind(_))),
        "Ctrl+F opened the quick-find dialog"
    );

    type_char(&mut harness, 'd');

    let query = match harness.state().dialogs.active() {
        Some(Dialog::QuickFind(find)) => find.query.clone(),
        other => panic!("the quick-find dialog is not open: {other:?}"),
    };
    assert_eq!(query, "d", "the letter went into the dialog's field");
    let tab = shown(&harness, PaneSlot::Left);
    assert!(
        tab.type_ahead.text().is_empty(),
        "the listing's buffer saw nothing (plan F15: the modal owns the keys)"
    );
    assert_eq!(tab.sel.origin(), None, "and the cursor did not move");
}

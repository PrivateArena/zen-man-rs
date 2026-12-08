//! The filter bar (`crate::typing::Filter`, `Command::FilterCurrent` on <kbd>Ctrl+I</kbd>,
//! `ZenApp::toggle_filter`, `file_pane::filter_row`, `RowOrder::build` / `drop_hidden`),
//! driven through the real shell: a live `Session`, a real directory, a real `Event::Text`
//! landing in the bar's own focused field the way a real keystroke does.
//!
//! What this file owns (the [`Filter`] tier of `crate::typing`'s module docs):
//!
//! * **open and narrow** — <kbd>Ctrl+I</kbd> opens the bar and takes the keyboard, typed text
//!   reaches `tab.filter.text()`, and the visible order (`RowOrder::build`) shrinks to the
//!   loaded rows whose name contains the needle;
//! * **the needle** — trimmed, folded, substring-based: `"  do "` and `OR` both narrow, an
//!   empty bar hides nothing even while open;
//! * **no recursion** — the bar is a *view* filter on the loaded listing: `sub/matchme.txt` on
//!   disk stays invisible to `matchme` (the top-level order simply ends up empty, the `sub` row
//!   itself hidden because its own name does not answer);
//! * **the walk** — a hidden row leaves `RowOrder::key_at` entirely, so the arrow cursor can
//!   only ever stop on a survivor;
//! * **closing** — <kbd>Ctrl+I</kbd> toggles it shut whether or not the field owns the
//!   keyboard, and closing empties it;
//! * **the two Escape rungs** — empty the text, then leave the bar, the field keeping the
//!   keyboard in between, and the selection untouched by either. The rungs are answered by
//!   `ZenApp::filter_escape` and not by the draw: the pinned egui surrenders a focused field
//!   in its own event pass, so in the frame a bare <kbd>Escape</kbd> lands the field is
//!   already unfocused (`Filter::had_focus` is last frame's claim, and the bar's
//!   `has_focus()`-gated rung would be dead code and the key would fall through to
//!   `Command::SelectNone`);
//! * **the folder boundary** — navigating clears the bar: a new folder must never open
//!   pre-filtered ([`Tab::navigate_to`] closes it, `state.rs`);
//! * **grouped headers** — in the `Grouped` flat view a header drops when no row survives
//!   under it (`drop_hidden`), and the surviving group keeps its header.
//!
//! The pane directory is `scratch(tag)/listing`, so the *parent* is a private directory with
//! exactly one row — which is what lets the navigation test assert "the new folder shows
//! everything" without tripping over other tests' fixtures.
//!
//! [`Filter`]: zenman_ui::typing::Filter
//! [`Tab::navigate_to`]: zenman_ui::state::Tab::navigate_to

mod common;

use std::path::{Path, PathBuf};

use egui::Key;
use egui_kittest::Harness;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::keymap::{Chord, Command, KeyMap};
use zenman_ui::panels::file_pane::{PaneCommand, RowOrder, VisualRowRef};
use zenman_ui::state::{FlatMode, Tab, panes_for};

/// Frames to let the shell settle after a non-job action (same budget as `tests/keymap.rs`).
const SETTLE: usize = 6;

/// The shared filter fixture. `sub/matchme.txt` is the row the filter must *never* reach,
/// `my-report.txt` the substring answer (`or` sits mid-name), `dog`/`dove` the pair a `do`
/// needle keeps.
const FILES: &[&str] = &[
    "apple.txt",
    "dog.txt",
    "dove.txt",
    "my-report.txt",
    "orange.txt",
    "sub/matchme.txt",
];

/// The rows of the *top-level* listing, dirs first: the six the pane shows before filtering.
const TOP_ROWS: usize = 6;

// --------------------------------------------------------------------- harness plumbing

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// A fixture under `scratch(tag)/listing` with exactly these (possibly nested) names; the old
/// tree goes first because the scratch trees persist between runs (`tests/quick_find.rs`).
fn tree(tag: &str, files: &[&str]) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    let listing = root.join("listing");
    std::fs::create_dir_all(&listing).expect("fixture root");
    for name in files {
        let path = listing.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture directory");
        }
        std::fs::write(path, "filter fixture\n").expect("fixture file");
    }
    listing
}

fn fixture_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

fn build_harness(app: ZenApp, size: egui::Vec2) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        // A `TextEdit` the test seeds never surfaces an a11y name in this fork — the reason
        // `tests/quick_find.rs` runs its dialog suites with the check off (`tests/quick_find.rs`,
        // "plan §9.2 step 10 trap"). The bar's field is exactly that shape.
        .with_accessibility_check(false)
        .with_size(size)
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

/// A single-pane shell showing `tree(tag, FILES)`'s listing directory.
fn pane_harness(tag: &str) -> Harness<'static, ZenApp> {
    pane_harness_at(tag, &tree(tag, FILES))
}

/// …and one showing an arbitrary directory (the grouped test's `common::nested_tree`).
fn pane_harness_at(tag: &str, dir: &Path) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(dir));
    build_harness(app, egui::vec2(1200.0, 800.0))
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

/// Push one real key event and run — the `tests/keymap.rs` helper.
fn press(harness: &mut Harness<'static, ZenApp>, chord: Chord) {
    harness.input_mut().events.push(chord.event());
    harness.run();
    harness.run();
}

/// Press the chord a command's *hint* spells — the `tests/keymap.rs` helper.
fn press_command(harness: &mut Harness<'static, ZenApp>, command: Command) {
    let map = KeyMap::default();
    let chord = map.hint(command).unwrap_or_else(|| {
        panic!("{command:?} is menu-only; a behavioural test must name a chord")
    });
    let parsed = Chord::parse(&chord).unwrap_or_else(|| panic!("hint {chord:?} does not parse"));
    press(harness, parsed);
}

/// <kbd>Ctrl+I</kbd> — the hint-spelled `FilterCurrent` chord, so the binding is on trial too.
fn open_filter(harness: &mut Harness<'static, ZenApp>) {
    press_command(harness, Command::FilterCurrent);
}

/// Hand the keyboard from the field back to the list (`filter_row`: <kbd>Enter</kbd> keeps the
/// bar and surrenders focus — the point of the tier is a narrowed listing to walk).
fn surrender_the_field(harness: &mut Harness<'static, ZenApp>) {
    press(harness, Chord::key(Key::Enter));
}

/// Text into the *focused field* — the real path: after <kbd>Ctrl+I</kbd> the bar owns the
/// keyboard, so an `Event::Text` lands in it and never reaches the type-ahead buffer.
fn type_text(harness: &mut Harness<'static, ZenApp>, text: &str) {
    harness
        .input_mut()
        .events
        .push(egui::Event::Text(text.to_string()));
    harness.run();
    harness.run();
}

fn shown<'h>(harness: &'h Harness<'static, ZenApp>) -> &'h Tab {
    harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|p| p.active_tab())
        .unwrap_or_else(|| panic!("the harness has a shown tab"))
}

/// The visible order's rows, by selection key — what the arrows walk and what hiding removes.
fn order_keys(tab: &Tab) -> Vec<String> {
    let order = RowOrder::build(tab);
    (0..order.len())
        .filter_map(|ix| order.key_at(ix))
        .map(str::to_owned)
        .collect()
}

/// The visible order's display names, in order — the assertion the narrowing tests read.
fn order_names(tab: &Tab) -> Vec<String> {
    let order = RowOrder::build(tab);
    (0..order.len())
        .map(|ix| order.name_at(ix).unwrap_or("<unnamed>").to_string())
        .collect()
}

/// The grouped order the `tests/file_pane.rs` way: `"[key:count]"` for a header, the row key
/// for an entry — headers are paint-only, so this is where they are visible.
fn visual_rows(tab: &Tab) -> Vec<String> {
    let order = RowOrder::build(tab);
    (0..order.len())
        .map(|ix| match order.get(ix) {
            Some(VisualRowRef::Group { key, count }) => format!("[{key}:{count}]"),
            _ => order.key_at(ix).unwrap_or("<unknown>").to_string(),
        })
        .collect()
}

// --------------------------------------------------------------------------- open and narrow

#[test]
fn ctrl_i_opens_the_bar_typing_reaches_the_field_and_the_order_narrows() {
    let mut harness = pane_harness("filter-open");
    {
        let tab = shown(&harness);
        assert!(!tab.filter.is_open(), "the bar starts shut");
        assert_eq!(
            order_keys(tab).len(),
            TOP_ROWS,
            "the whole folder is visible"
        );
    }

    open_filter(&mut harness);
    assert!(shown(&harness).filter.is_open(), "Ctrl+I opened the bar");
    assert!(
        shown(&harness).filter.text().is_empty(),
        "and opened it empty: an empty bar is an open bar, not a narrowed one"
    );

    type_text(&mut harness, "do");
    let tab = shown(&harness);
    assert_eq!(
        tab.filter.text(),
        "do",
        "the keystroke landed in the field, not in the type-ahead buffer"
    );
    assert!(
        tab.type_ahead.text().is_empty(),
        "the buffer saw nothing: the field owns the keyboard (plan F15)"
    );
    assert_eq!(
        order_names(tab),
        ["dog.txt", "dove.txt"],
        "only the two `do` names stay in the visible order"
    );
}

#[test]
fn an_empty_bar_hides_nothing_and_a_typed_one_narrows_the_same_folder() {
    let mut harness = pane_harness("filter-empty");
    open_filter(&mut harness);
    assert_eq!(
        order_keys(shown(&harness)).len(),
        TOP_ROWS,
        "the open-but-empty bar hides nothing"
    );
    type_text(&mut harness, "do");
    assert_eq!(
        order_names(shown(&harness)),
        ["dog.txt", "dove.txt"],
        "and now the same order is the narrowed one"
    );
}

#[test]
fn the_needle_is_trimmed_and_case_free_and_a_substring_counts() {
    // Trimmed: `"  do "` is the same needle as `"do"`.
    let mut harness = pane_harness("filter-trim");
    open_filter(&mut harness);
    type_text(&mut harness, "  do ");
    assert_eq!(
        order_names(shown(&harness)),
        ["dog.txt", "dove.txt"],
        "the needle is trimmed before it hides"
    );

    // Case-free and substring-based: `OR` answers `my-report.txt` mid-name and `orange.txt`
    // at the front alike, and the fold makes the capital answer like the lowercase.
    let mut harness = pane_harness("filter-substring");
    open_filter(&mut harness);
    type_text(&mut harness, "OR");
    assert_eq!(
        order_names(shown(&harness)),
        ["my-report.txt", "orange.txt"],
        "a case-insensitive substring: `or` sits inside `report` and in front of `orange`"
    );
}

#[test]
fn the_bar_never_recurses_a_sub_folder_name_stays_invisible() {
    let mut harness = pane_harness("filter-recurse");
    let path_before = shown(&harness).path.clone();

    open_filter(&mut harness);
    type_text(&mut harness, "matchme");

    let tab = shown(&harness);
    assert!(
        order_keys(tab).is_empty(),
        "the top-level listing has no name answering `matchme`, so nothing stays: \
         the bar must not walk into `sub` to find `sub/matchme.txt`"
    );
    assert_eq!(
        tab.path, path_before,
        "and no navigation or walk was asked for"
    );
    assert!(
        tab.filter.is_open() && tab.filter.text() == "matchme",
        "the bar keeps the needle that matched nothing (the pane says so on the spot)"
    );
    // The `sub` directory row itself is hidden because *its own name* does not answer —
    // the loaded page still holds all six top-level rows, hidden is a view answer.
    assert_eq!(tab.entries.entries.len(), TOP_ROWS, "nothing left the page");
}

// --------------------------------------------------------------------------- the walk

#[test]
fn a_hidden_row_is_out_of_the_order_and_the_cursor_walks_only_survivors() {
    let mut harness = pane_harness("filter-walk");
    open_filter(&mut harness);
    type_text(&mut harness, "do");
    assert_eq!(
        order_keys(shown(&harness)),
        ["dog.txt", "dove.txt"],
        "the survivors, in listing order, are the whole addressable world"
    );

    // Hand the keyboard to the list and walk it: every stop is a survivor, and a hidden row
    // is not merely painted away — it is not in `RowOrder::key_at` at all.
    surrender_the_field(&mut harness);
    press_command(&mut harness, Command::MoveDown);
    assert_eq!(
        shown(&harness).sel.origin(),
        Some("dog.txt"),
        "the first MoveDown lands on the first survivor"
    );
    press_command(&mut harness, Command::MoveDown);
    assert_eq!(
        shown(&harness).sel.origin(),
        Some("dove.txt"),
        "the second lands on the second"
    );
    press_command(&mut harness, Command::MoveDown);
    let tab = shown(&harness);
    assert_eq!(
        tab.sel.origin(),
        Some("dove.txt"),
        "past the last survivor the cursor holds — `apple.txt` is not one step away"
    );
    let keys = order_keys(tab);
    for hidden in ["apple.txt", "my-report.txt", "orange.txt", "sub"] {
        assert!(
            !keys.iter().any(|key| key == hidden),
            "{hidden} is filtered out and must be unreachable by key_at"
        );
    }
}

// --------------------------------------------------------------------------- the rungs

#[test]
fn ctrl_i_again_closes_the_bar_and_closing_empties_it() {
    let mut harness = pane_harness("filter-toggle");
    open_filter(&mut harness);
    type_text(&mut harness, "do");
    assert_eq!(order_names(shown(&harness)), ["dog.txt", "dove.txt"]);

    // Straight from the field: <kbd>Ctrl+I</kbd> is the bar's own off switch, and the field has
    // no use for it, so `handle_keys` lets this one chord through its text-field gate
    // (`Filter::had_focus`) rather than standing down.
    press_command(&mut harness, Command::FilterCurrent);

    let tab = shown(&harness);
    assert!(!tab.filter.is_open(), "Ctrl+I toggled the bar shut");
    assert!(
        tab.filter.text().is_empty(),
        "a closed bar keeps nothing hidden — and keeps no text"
    );
    assert_eq!(
        order_keys(tab).len(),
        TOP_ROWS,
        "closing brings the whole listing back"
    );
}

#[test]
fn navigating_clears_the_bar_a_new_folder_never_opens_pre_filtered() {
    let mut harness = pane_harness("filter-navigate");
    let path_before = shown(&harness).path.clone();
    open_filter(&mut harness);
    type_text(&mut harness, "do");
    assert_eq!(order_names(shown(&harness)), ["dog.txt", "dove.txt"]);

    // Hand the keys to the list, then Backspace — with no type-ahead buffer live that is the
    // `GoUp` chord again, and leaving the folder must take the bar's needle with it.
    surrender_the_field(&mut harness);
    press_command(&mut harness, Command::GoUp);

    common::settle_until(&mut harness, "the parent folder to be shown", |h| {
        shown(h).path != path_before && !shown(h).entries.entries.is_empty()
    });
    let tab = shown(&harness);
    assert_ne!(tab.path, path_before, "the tab navigated up");
    assert!(
        !tab.filter.is_open(),
        "the bar is gone with the folder it was typed for"
    );
    assert!(tab.filter.text().is_empty(), "and its needle went too");
    // The parent is `scratch(tag)` itself: exactly one row, the `listing` directory — and
    // `RowOrder` answers it, because nothing is hidden on a freshly opened folder.
    assert_eq!(
        order_keys(tab),
        ["listing"],
        "the new folder shows everything it loaded"
    );
}

// --------------------------------------------------------------------------- grouped headers

#[test]
fn in_the_grouped_view_a_header_drops_when_no_row_survives_under_it() {
    let dir = common::nested_tree("filter-grouped");
    let mut harness = pane_harness_at("filter-grouped", &dir);

    // Enter the grouped flat view through the pane's own command (the `tests/size_tree.rs`
    // seam), and wait for the walk — a flat page is a real worker-thread job.
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::SetFlat(FlatMode::Grouped));
    common::settle_until(&mut harness, "the flat page to load", |h| {
        shown(h).entries.entries.len() == 8
    });
    let headers_before = visual_rows(shown(&harness));
    assert!(
        headers_before.iter().any(|row| row.starts_with("[alpha:")),
        "the unfiltered grouped view carries its headers: {headers_before:?}"
    );

    open_filter(&mut harness);
    type_text(&mut harness, "b1");
    let tab = shown(&harness);
    assert_eq!(
        visual_rows(tab),
        ["[beta:2]", "beta/b1.txt"],
        "only `beta/b1.txt` answers, so only its group's header survives — the header count \
         stays the group's own (Go's number), not the survivor's"
    );
}

#[test]
fn escape_empties_the_text_then_closes_the_bar_and_keeps_the_selection() {
    let mut harness = pane_harness("filter-escape");
    // A cursor first, because the keystroke the bar does not take is the selection's.
    press_command(&mut harness, Command::MoveDown);
    let cursor = shown(&harness).sel.origin().map(str::to_string);
    assert!(cursor.is_some(), "the pane has a selection to lose");
    open_filter(&mut harness);
    type_text(&mut harness, "do");
    assert_eq!(
        order_names(shown(&harness)),
        ["dog.txt", "dove.txt"],
        "narrowed before the first rung"
    );

    let escape = Chord::key(Key::Escape);
    press(&mut harness, escape);
    let tab = shown(&harness);
    assert_eq!(tab.filter.text(), "", "rung one empties the text");
    assert!(tab.filter.is_open(), "\u{2026}and leaves the bar up");
    assert_eq!(order_names(tab).len(), TOP_ROWS, "and every row is back");
    assert_eq!(
        tab.sel.origin(),
        cursor.as_deref(),
        "the Escape went to the bar, not to `Command::SelectNone`"
    );

    // Rung two is pressed *into the same field*: it kept the keyboard on the way through rung
    // one, which is the only reason a second Escape closes anything rather than typing a letter.
    type_text(&mut harness, "ov");
    assert_eq!(
        shown(&harness).filter.text(),
        "ov",
        "the field still owns the keyboard"
    );
    press(&mut harness, escape);
    assert_eq!(
        shown(&harness).filter.text(),
        "",
        "rung two empties again\u{2026}"
    );
    press(&mut harness, escape);
    let tab = shown(&harness);
    assert!(
        !tab.filter.is_open(),
        "\u{2026}and with nothing in the box, the bar goes"
    );
    assert_eq!(order_names(tab).len(), TOP_ROWS);
}

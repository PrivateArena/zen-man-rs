//! The strip that has run out of room: the wheel that walks it, the list of what the viewport
//! cannot show, and the rule that none of it may move the file view below the bar.
//!
//! Two defects this suite exists for:
//!
//! * **the row ran over its own end.** [`craft_ui::tabs::fit`] is given a room and returns widths
//!   that sum to it, but the strip's walk adds a [`zenman_ui::Tokens::tab_gap`] to every item on its
//!   way out — so the last tab of a long row landed outside the strip, then outside the pane, and
//!   could not be clicked at all. The arithmetic guard is
//!   [`a_long_strip_keeps_every_tab_inside_the_window`].
//! * **the row moved the pane.** A tab *allocated* past the pane's edge widens the pane's own `Ui`
//!   (`Ui::put` grows the soft `max_rect`), and the pane lays its tab row, its navigation bar and
//!   its listing out in that one `Ui` — so a long strip shifted the whole file view. The guard is
//!   [`a_long_strip_does_not_move_the_file_view_below_it`], which says the user's own sentence: the
//!   listing is where it was, with three tabs or with twenty-one.
//!
//! What replaced the eviction: below the floor every tab keeps [`zenman_ui::Tokens::tab_min_width`]
//! and the strip **scrolls** ([`the_wheel_walks_the_row_of_tabs`]), the overflow popup lists what the
//! viewport cannot show ([`the_overflow_list_holds_what_the_viewport_cannot_show`]), and the shown
//! tab is brought back whenever the shell switches to one
//! ([`a_tab_the_shell_switched_to_is_scrolled_into_view`]) — but never over a scroll the user made,
//! which is [`a_scroll_of_the_users_own_is_not_fought_over`].

mod common;

use egui::{Event, MouseWheelSource, MouseWheelUnit, Pos2, Rect, TouchPhase, Vec2, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::path::FsPath;
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::state::Tab;

/// Narrow enough that [`TABS`] tabs are out of room at the floor width, and wide enough that three
/// of them are not.
const SHELL: Vec2 = vec2(1_200.0, 675.0);
/// Enough tabs that the strip has to scroll to hold them all.
const TABS: usize = 21;
/// Enough tabs that the strip has to *squeeze* to hold them all: every one still gets its floor
/// width, so the row has to fit, gaps included.
const SQUEEZE: usize = 15;
/// A point inside the tab row, which is the only place the strip takes the wheel from.
const ON_THE_BAR: Pos2 = pos2(400.0, 20.0);

/// The title of tab `ix` — unique, so one query names one tab, and long enough that the strip would
/// rather have [`zenman_ui::Tokens::tab_max_width`] for it than ellipsis.
fn title(ix: usize) -> String {
    format!("folder-with-a-long-name-{ix:02}")
}

/// A one-pane shell with `n` tabs, the *first* one shown: the row starts at its head, which is what
/// makes the tail something the wheel has to reach.
fn shell(n: usize) -> Harness<'static, ZenApp> {
    let session = common::session("tabstrip");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(zenman_ui::state::panes_for(LayoutMode::Single));
    for ix in 0..n {
        let id = app.model.next_tab_id();
        app.model
            .pane_mut(PaneSlot::Left)
            .tabs
            .push(Tab::new(id, FsPath::ROOT, title(ix)));
    }
    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .with_size(SHELL)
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
    harness.run();
    harness
}

/// Where tab `ix` is on screen, or `None` when the viewport cannot show it at all.
fn shown(harness: &Harness<'static, ZenApp>, ix: usize) -> Option<Rect> {
    harness.query_by_label(&title(ix)).map(|node| node.rect())
}

/// The right-hand column header of the listing: the thing the user says moves when it must not, and
/// the one painted node of the file view that is anchored to the pane's right edge.
fn modified(harness: &Harness<'static, ZenApp>) -> Rect {
    harness.get_by_label("Modified").rect()
}

/// One click of the wheel over the bar. `points` is the harness's own convention
/// (`tests/file_pane.rs`): positive rolls down, which is *toward the tail* of a tab strip.
fn wheel(harness: &mut Harness<'static, ZenApp>, at: Pos2, points: f32) {
    let input = harness.input_mut();
    input.events.push(Event::PointerMoved(at));
    input.events.push(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, -points),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::default(),
    });
    harness.run();
}

/// The strip's scroll, as the pane kept it.
fn scroll(harness: &Harness<'static, ZenApp>) -> f32 {
    harness.state().model.panes[&PaneSlot::Left].tabs_scroll
}

#[test]
fn a_long_strip_keeps_every_tab_inside_the_window() {
    // Three tabs is the row the strip holds easily, [`SQUEEZE`] the row it holds only by shrinking
    // every tab to its floor. Both hold *all* of their tabs: a tab the strip has room for is a tab
    // the user can see and click, which is what the row's own gaps are charged for.
    for n in [3, SQUEEZE] {
        let harness = shell(n);
        assert_eq!(
            scroll(&harness),
            0.0,
            "a row of {n} the strip can hold does not scroll"
        );
        assert!(
            harness
                .query_all_by_label_contains("more tabs")
                .next()
                .is_none(),
            "a row of {n} the strip can hold hides nothing in a popup"
        );
        for ix in 0..n {
            let rect = shown(&harness, ix)
                .unwrap_or_else(|| panic!("tab {ix} of a row of {n} is on no part of the screen"));
            assert!(
                rect.min.x >= 0.0 && rect.max.x <= SHELL.x,
                "tab {ix} of a row of {n} was painted at {rect:?}, outside the window"
            );
        }
        for node in harness.query_all_by_label("Close tab") {
            assert!(
                node.rect().max.x <= SHELL.x,
                "a tab's close box of a row of {n} was pushed out of the window: {:?}",
                node.rect()
            );
        }
        // …and the `+` is where the strip's own tail is, whatever the row's length: the plan's
        // Done-when for forty tabs, at twenty-one.
        assert!(
            harness
                .query_all_by_label("New tab")
                .any(|node| node.rect().max.x <= SHELL.x),
            "the new-tab button of a row of {n} is gone"
        );
    }
    // The row that scrolls is the row with a tail to reach: off the *viewport*, never off the window.
    let harness = shell(TABS);
    assert!(
        shown(&harness, 0).is_some(),
        "the head of the row is on screen"
    );
    assert!(
        shown(&harness, TABS - 1).is_none(),
        "the tail of a row the strip cannot hold is out of view"
    );
    for ix in 0..TABS {
        if let Some(rect) = shown(&harness, ix) {
            assert!(
                rect.min.x >= 0.0 && rect.max.x <= SHELL.x,
                "tab {ix} of a scrolling row was painted at {rect:?}, outside the window"
            );
        }
    }
}

#[test]
fn a_long_strip_does_not_move_the_file_view_below_it() {
    // The user's own sentence: the tab bar is not allowed to affect the file view's layout. Three
    // tabs is the control — a row the strip holds with room to spare.
    let want = modified(&shell(3));
    for n in [SQUEEZE, TABS] {
        let many = modified(&shell(n));
        assert_eq!(
            want,
            many,
            "{} more tabs moved the listing's own columns: {want:?} against {many:?}",
            n - 3
        );
    }
    let ribbon = shell(TABS);
    // …and the same for the row directly under the bar: its right-hand controls are placed from the
    // pane's edge, so a widened pane shows up as a control outside the window.
    for name in ["Select all", "Action history", "Places"] {
        for node in ribbon.query_all_by_label(name) {
            assert!(
                node.rect().max.x <= SHELL.x,
                "the ribbon's {name:?} control is off the window: {:?}",
                node.rect()
            );
        }
    }
}

#[test]
fn the_wheel_walks_the_row_of_tabs() {
    let mut harness = shell(TABS);
    let head = shown(&harness, 0).expect("the strip starts at its head");
    assert!(
        shown(&harness, TABS - 1).is_none(),
        "and ends short of its tail"
    );
    wheel(&mut harness, ON_THE_BAR, 18.0);
    assert!(
        shown(&harness, 0).is_none(),
        "one notch of the wheel walked the row off its head"
    );
    assert!(scroll(&harness) > 0.0, "and the pane kept the new offset");
    // Roll on to the end of the row: three notches is further than the row is long.
    for _ in 0..3 {
        wheel(&mut harness, ON_THE_BAR, 18.0);
    }
    let tail = shown(&harness, TABS - 1).expect("the tail came into view");
    wheel(&mut harness, ON_THE_BAR, 18.0);
    assert_eq!(
        shown(&harness, TABS - 1),
        Some(tail),
        "a notch past the end of the row does not push the row further"
    );
    // Back the other way, to the head.
    for _ in 0..6 {
        wheel(&mut harness, ON_THE_BAR, -18.0);
    }
    assert_eq!(
        shown(&harness, 0),
        Some(head),
        "rolling up walks the row back to where it started"
    );
}

#[test]
fn a_scroll_of_the_users_own_is_not_fought_over() {
    // The reveal that brings the shown tab back is asked for by a *change of tab*, not every frame:
    // otherwise the strip would slide back the moment the pointer moved.
    let mut harness = shell(TABS);
    wheel(&mut harness, ON_THE_BAR, 18.0);
    let at = scroll(&harness);
    assert!(at > 0.0);
    for _ in 0..6 {
        harness.run();
    }
    assert_eq!(scroll(&harness), at, "and the row stays where it was left");
    // A press that only moves the pointer must not move the row either.
    let input = harness.input_mut();
    input.events.push(Event::PointerMoved(pos2(500.0, 20.0)));
    harness.run();
    assert_eq!(
        scroll(&harness),
        at,
        "moving along the bar is not scrolling it"
    );
}

#[test]
fn a_tab_the_shell_switched_to_is_scrolled_into_view() {
    let mut harness = shell(TABS);
    assert!(shown(&harness, TABS - 1).is_none());
    harness.state_mut().model.pane_mut(PaneSlot::Left).active = TABS - 1;
    harness.run();
    let tail = shown(&harness, TABS - 1).expect("the shown tab is on screen, or it is unusable");
    assert!(
        tail.max.x <= SHELL.x && tail.min.x >= 0.0,
        "revealed inside the window: {tail:?}"
    );
    assert!(
        shown(&harness, 0).is_none(),
        "and the reveal moved the row, it did not merely hope"
    );
    // A click on a tab that is already visible must not walk the row back to the head.
    let at = scroll(&harness);
    press_at(&mut harness, tail.center());
    assert_eq!(
        scroll(&harness),
        at,
        "a visible tab is selected where it stands"
    );
}

#[test]
fn the_overflow_list_holds_what_the_viewport_cannot_show() {
    let mut harness = shell(TABS);
    let button = harness
        .query_all_by_label_contains("more tabs")
        .map(|node| node.rect())
        .next()
        .expect("a row the strip cannot show has a button that says so");
    assert!(
        button.max.x <= SHELL.x,
        "the button is inside the strip: {button:?}"
    );
    let hidden: Vec<usize> = (0..TABS)
        .filter(|ix| shown(&harness, *ix).is_none())
        .collect();
    press_at(&mut harness, button.center());
    harness.run();
    for ix in &hidden {
        assert!(
            harness
                .query_all_by_label(&title(*ix))
                .any(|node| node.rect().min.y > button.max.y),
            "tab {ix} is not in the popup"
        );
    }
    assert!(
        !hidden.is_empty(),
        "and the popup exists because something is out of view"
    );
    // Picking a row there switches to that tab — which the strip then reveals.
    let last = title(TABS - 1);
    let row = harness
        .query_all_by_label(&last)
        .find(|node| node.rect().min.y > button.max.y)
        .unwrap_or_else(|| panic!("the popup lost {last:?}"))
        .rect()
        .center();
    press_at(&mut harness, row);
    assert!(
        shown(&harness, TABS - 1).is_some(),
        "a tab picked from the popup is on screen afterwards"
    );
    assert_eq!(
        harness.state().model.panes[&PaneSlot::Left].active,
        TABS - 1,
        "and it is the tab the pane is showing"
    );
}

#[test]
fn the_wheel_of_a_strip_that_fits_is_the_listings() {
    // A bar with room to spare takes nothing: the wheel over it is still the pane's own scroll.
    let mut harness = shell(3);
    assert_eq!(scroll(&harness), 0.0, "a row that fits has nowhere to go");
    assert!(
        harness
            .query_all_by_label_contains("more tabs")
            .next()
            .is_none(),
        "and nothing to reach"
    );
    harness.state_mut().model.pane_mut(PaneSlot::Left).tabs[0]
        .scroll
        .y = 0.0;
    wheel(&mut harness, ON_THE_BAR, 18.0);
    assert_eq!(scroll(&harness), 0.0, "the strip did not move");
    assert_eq!(
        harness.state().model.panes[&PaneSlot::Left].tabs[0]
            .scroll
            .y,
        0.0,
        "and it did not eat the wheel the listing is owed"
    );
}

/// A press and a release at one point, on the primary button.
fn press_at(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    for pressed in [true, false] {
        harness.input_mut().events.push(Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    harness.run();
}

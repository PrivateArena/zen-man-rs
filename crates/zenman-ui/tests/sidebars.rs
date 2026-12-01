//! The three sidebars' three states, as the frame sees them (`crates/zenman-ui/src/sidebars.rs`).
//!
//! The feature walk:
//!
//! * the ribbon's button **cycles** off → docked → auto-hide → off, and the frame's layout answers the
//!   cycle: a docked bar holds its width, a hidden one holds nothing at all;
//! * a hidden bar lives in its docked rect and comes out when the pointer finds the hot edge left there
//!   — and only there, which is why the edge is 3 px wide and why the *width* is a `config.json` knob;
//! * two bars on one edge stack: the hidden one slides out from the boundary the docked one leaves, so a
//!   floating bar never covers a bar the user can already see;
//! * every header carries the same two buttons, so the state is readable and changeable from the bar
//!   itself and not only from the ribbon a floating bar is busy covering;
//! * the state, not the reveal, is what the store keeps — including for a file written when the answer
//!   was a bool, or before the drawer's sections could be folded at all.

mod common;

use egui::{Event, Pos2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_ui::app::ZenApp;
use zenman_ui::persist::ShellSettings;
use zenman_ui::sidebars::Sidebar;
use zenman_ui::state::{SectionFold, SidebarMode};

/// The shell harness every other suite uses: window-sized, dark, accessibility-checked.
fn harness() -> Harness<'static, ZenApp> {
    let session = common::session("sidebars");
    let app = ZenApp::new(session, vec!["test boot line".into()]);
    Harness::builder()
        .with_accessibility_check(true)
        .with_size(egui::vec2(1440.0, 900.0))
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
        )
}

/// The pointer, travelling: one `PointerMoved` per frame, and the frames the harness needs to settle
/// (the slide is an animation, and `run` runs until the animations are done).
fn hover(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    for _ in 0..3 {
        harness.input_mut().events.push(Event::PointerMoved(at));
        harness.run();
    }
}

/// Press and release at the centre of the first control of one name.
fn click(harness: &mut Harness<'static, ZenApp>, label: &str) {
    let at = harness
        .query_all_by_label(label)
        .map(|node| node.rect().center())
        .next()
        .unwrap_or_else(|| panic!("{label:?} is not in the widget tree"));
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

/// `true` when the bar's content is on screen at all — the question a hidden bar answers differently
/// from a docked one, and the one a user asks first.
fn shown(harness: &Harness<'static, ZenApp>, side: Sidebar) -> bool {
    let label = match side {
        // The places drawer's first section title (it has four, and they are all uppercase), the
        // actions drawer's `.sidebar-header`, and the log panel's Go title.
        Sidebar::Places => "PLACES",
        Sidebar::Actions => "Custom Actions",
        Sidebar::History => "Action History",
    };
    harness.query_all_by_label(label).count() > 0
}

fn mode(harness: &Harness<'static, ZenApp>, side: Sidebar) -> SidebarMode {
    harness.state().model.sidebar_mode(side)
}

fn set(harness: &mut Harness<'static, ZenApp>, side: Sidebar, to: SidebarMode) {
    harness.state_mut().model.set_sidebar_mode(side, to);
    harness.run();
}

/// Where the pane's address strip begins: the dock's left edge, which is the frame's answer to
/// "did the places bar take any room".
fn dock_left(harness: &Harness<'static, ZenApp>) -> f32 {
    harness
        .query_all_by_label("no directory")
        .map(|node| node.rect().min.x)
        .next()
        .unwrap_or_else(|| panic!("the pane's placeholder is not in the widget tree"))
}

#[test]
fn the_ribbon_button_cycles_off_docked_auto_hide_off() {
    let mut harness = harness();
    harness.run();
    assert_eq!(mode(&harness, Sidebar::Places), SidebarMode::Off);
    click(&mut harness, "places");
    assert_eq!(
        mode(&harness, Sidebar::Places),
        SidebarMode::On,
        "the first click docks the bar, which is all Go knew"
    );
    click(&mut harness, "places");
    assert_eq!(
        mode(&harness, Sidebar::Places),
        SidebarMode::AutoHide,
        "the second click hands the room back and puts the bar in the edge"
    );
    click(&mut harness, "places");
    assert_eq!(
        mode(&harness, Sidebar::Places),
        SidebarMode::Off,
        "the third click is the end of the cycle, not a fourth state"
    );
}

#[test]
fn a_docked_bar_holds_its_width_and_a_hidden_bar_holds_nothing() {
    let mut harness = harness();
    harness.run();
    let free = dock_left(&harness);
    set(&mut harness, Sidebar::Places, SidebarMode::On);
    let docked = dock_left(&harness);
    assert!(
        docked > free + harness.state().tokens.left_drawer_width - 1.0,
        "a docked bar must push the dock by its own width: {free} → {docked}"
    );
    set(&mut harness, Sidebar::Places, SidebarMode::AutoHide);
    assert!(
        (dock_left(&harness) - free).abs() < 1.0,
        "an auto-hidden bar still holds room, so it is not floating: {}",
        dock_left(&harness)
    );
    // The bar itself keeps its docked rect, which is where it will slide into — the whole point of the
    // marker being where the bar would have been.
    let slot = harness
        .state()
        .sidebars
        .slot(Sidebar::Places)
        .expect("an auto-hidden bar has a place in the frame");
    assert!(
        (slot.rect.width() - harness.state().tokens.left_drawer_width).abs() < 1.0,
        "the floating bar is as wide as the docked one: {}",
        slot.rect.width()
    );
    assert!(
        !shown(&harness, Sidebar::Places),
        "cycling to auto-hide hands the room back at once, pointer where it is"
    );
}

#[test]
fn the_hot_edge_is_the_outer_pixels_of_the_bar_s_own_rect() {
    let mut harness = harness();
    set(&mut harness, Sidebar::Places, SidebarMode::AutoHide);
    hover(&mut harness, Pos2::new(900.0, 400.0)); // park the pointer away from any edge
    let cfg = harness.state().sidebar_cfg;
    let slot = harness
        .state()
        .sidebars
        .slot(Sidebar::Places)
        .expect("the places bar is auto-hidden");
    let band = slot.band.expect("an auto-hidden bar leaves a hot edge");
    assert!(
        (band.width() - cfg.trigger_width).abs() < 0.01,
        "the edge is the configured width, not a guess: {}",
        band.width()
    );
    assert!(
        (band.min.x - slot.rect.min.x).abs() < 0.01,
        "the edge is at the boundary the bar hides behind"
    );
    assert!(
        band.height() > 500.0,
        "the edge spans the frame, so the bar is reachable anywhere along it: {}",
        band.height()
    );
}

#[test]
fn the_hot_edge_reveals_a_hidden_bar_and_leaving_tucks_it_back() {
    let mut harness = harness();
    set(&mut harness, Sidebar::Places, SidebarMode::AutoHide);
    hover(&mut harness, Pos2::new(900.0, 400.0));
    assert!(
        !shown(&harness, Sidebar::Places),
        "a hidden bar draws nothing while the pointer is in the dock"
    );
    hover(&mut harness, Pos2::new(1.0, 400.0));
    assert!(
        shown(&harness, Sidebar::Places),
        "3 px from the frame edge is where the bar lives"
    );
    // Inside the bar, reading it: the grace margin is what keeps it out while the pointer moves to a
    // row, an edge the pointer would otherwise cross on its way to a click.
    hover(&mut harness, Pos2::new(240.0, 400.0));
    assert!(
        shown(&harness, Sidebar::Places),
        "the bar hid while the pointer was still inside it"
    );
    hover(&mut harness, Pos2::new(900.0, 400.0));
    assert!(
        !shown(&harness, Sidebar::Places),
        "the bar outlived the pointer"
    );
}

#[test]
fn the_hot_edge_width_is_the_config_knob_it_claims_to_be() {
    let mut harness = harness();
    set(&mut harness, Sidebar::Places, SidebarMode::AutoHide);
    let default = harness.state().sidebar_cfg.trigger_width;
    hover(&mut harness, Pos2::new(20.0, 400.0));
    assert!(
        !shown(&harness, Sidebar::Places),
        "a 20 px hover reaches inside a {default} px edge, so it must not open"
    );
    harness.state_mut().sidebar_cfg.trigger_width = 24.0;
    hover(&mut harness, Pos2::new(900.0, 400.0));
    hover(&mut harness, Pos2::new(20.0, 400.0));
    assert!(
        shown(&harness, Sidebar::Places),
        "the same hover opens it once the knob is wider"
    );
}

#[test]
fn a_hidden_bar_stacks_inside_the_bars_that_hold_room() {
    let mut harness = harness();
    // The history log docked at the frame's right edge, the actions drawer auto-hidden: the drawer
    // slides out from the boundary the log leaves, never over it.
    set(&mut harness, Sidebar::History, SidebarMode::On);
    set(&mut harness, Sidebar::Actions, SidebarMode::AutoHide);
    hover(&mut harness, Pos2::new(400.0, 400.0));
    let tokens = harness.state().tokens;
    let log = harness
        .state()
        .sidebars
        .slot(Sidebar::History)
        .expect("the log is docked");
    let actions = harness
        .state()
        .sidebars
        .slot(Sidebar::Actions)
        .expect("the actions drawer is hidden");
    assert!(
        (log.rect.max.x - 1440.0).abs() < 1.0,
        "the docked log holds the frame's edge"
    );
    assert!(
        (actions.rect.max.x - (1440.0 - Sidebar::History.width(&tokens))).abs() < 1.0,
        "a hidden bar sits inside the docked one, not under it: {}",
        actions.rect.max.x
    );
    assert!(
        actions.rect.max.x <= log.rect.min.x + 1.0,
        "a floating bar must never cover a bar that is already on screen"
    );
    // Both hidden on one edge: the outer bar keeps the frame's own pixels, the inner one gets the seam
    // between them — which is what makes sliding the pointer along the edge peel them out one after
    // another.
    set(&mut harness, Sidebar::History, SidebarMode::AutoHide);
    hover(&mut harness, Pos2::new(400.0, 400.0));
    let log = harness
        .state()
        .sidebars
        .slot(Sidebar::History)
        .expect("both are hidden");
    let actions = harness
        .state()
        .sidebars
        .slot(Sidebar::Actions)
        .expect("both are hidden");
    let band = |slot: &zenman_ui::sidebars::Slot| {
        slot.band
            .unwrap_or_else(|| panic!("a hidden bar leaves a hot edge"))
    };
    assert!(
        (band(&log).max.x - 1440.0).abs() < 1.0,
        "the outer bar's edge is the frame's edge, like a browser's"
    );
    assert!(
        (band(&actions).max.x - log.rect.min.x).abs() < 1.0,
        "the inner bar's edge is the seam between the two bars"
    );
}

#[test]
fn every_header_carries_the_same_two_buttons() {
    for side in [Sidebar::Places, Sidebar::Actions, Sidebar::History] {
        let mut harness = harness();
        set(&mut harness, side, SidebarMode::On);
        assert!(shown(&harness, side), "{side:?} did not dock");
        let state = format!("{} state", side.key());
        let close = format!("close {}", side.key());
        click(&mut harness, &state);
        assert_eq!(
            mode(&harness, side),
            SidebarMode::AutoHide,
            "the header's lamp cycles the same cycle the ribbon's does"
        );
        click(&mut harness, &state);
        assert_eq!(
            mode(&harness, side),
            SidebarMode::Off,
            "and wraps, in the header as in the ribbon"
        );
        set(&mut harness, side, SidebarMode::On);
        click(&mut harness, &close);
        assert_eq!(
            mode(&harness, side),
            SidebarMode::Off,
            "the close button closes from any state, which is what Go's `×` did"
        );
    }
}

#[test]
fn a_floating_bar_is_drawn_where_the_docked_bar_was() {
    let mut harness = harness();
    harness.run();
    let free = dock_left(&harness);
    set(&mut harness, Sidebar::Places, SidebarMode::AutoHide);
    hover(&mut harness, Pos2::new(1.0, 400.0));
    assert!(
        shown(&harness, Sidebar::Places),
        "the bar is out, so its rows are on screen"
    );
    let head = harness
        .query_all_by_label("Zen-Man")
        .map(|node| node.rect())
        .next()
        .expect("the drawer's header");
    let slot = harness
        .state()
        .sidebars
        .slot(Sidebar::Places)
        .expect("the places bar is auto-hidden");
    assert!(
        slot.rect.contains(head.center()),
        "the floating bar's content is inside the rect it docks at: {:?} vs {:?}",
        head,
        slot.rect
    );
    // And it floats *over* the dock rather than pushing it: the pane's address strip has not moved.
    assert!(
        (dock_left(&harness) - free).abs() < 1.0,
        "the bar took room out of the dock while it was out: {free} → {}",
        dock_left(&harness)
    );
}

#[test]
fn the_store_keeps_the_state_a_file_written_before_auto_hide_still_loads() {
    // Go's world was a bool, and a user's `config.toml` still says `true`. Reading it must give the
    // docked bar it meant, never an auto-hidden one it never asked for.
    let legacy: ShellSettings =
        serde_json::from_str(r#"{"left_drawer": true, "right_drawer": false, "log_panel": true}"#)
            .expect("a file written before the auto-hide state");
    assert_eq!(legacy.left_drawer, SidebarMode::On);
    assert_eq!(legacy.right_drawer, SidebarMode::Off);
    assert_eq!(legacy.log_panel, SidebarMode::On);
    // The same argument covers the section fold, which arrived later still: no `leftSections` key is
    // not "fold everything", it is "this file never spoke of folds".
    assert_eq!(
        legacy.left_sections,
        SectionFold::default(),
        "and such a file opens every drawer section"
    );
    // The state's own name, and a partial file: everything else falls back to its default.
    let named: ShellSettings = serde_json::from_str(
        r#"{"left_drawer": "autoHide", "left_sections": {"quickLaunch": true}}"#,
    )
    .expect("the state's name, and one folded section");
    assert_eq!(named.left_drawer, SidebarMode::AutoHide);
    assert_eq!(named.log_panel, SidebarMode::Off);
    assert_eq!(
        named.left_sections,
        SectionFold {
            places: false,
            quick_launch: true,
            bookmarks: false,
            drives: false,
        },
        "and a fold block naming one section leaves the other three alone"
    );
    let text = serde_json::to_string(&named).expect("the state writes its own name");
    let again: ShellSettings = serde_json::from_str(&text).expect("the file it writes reads back");
    assert_eq!(again, named, "one round trip is enough");
}

//! The shell skeleton as `egui_kittest` sees it: the widget tree and the state machine, asserted
//! head-lessly (no rasteriser, no window — `Harness` renders nothing unless asked).
//!
//! This is the assertable half of "empty panes render, header + drawers + tab strip visible"
//! (plan §7 step 7); the pixel half is `tests/snapshots.rs`, and the human review of that PNG
//! against `docs/parity/` is step 15's (plan §7: references are never pixel-diffed).

mod common;

use std::path::Path;

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::state::{SidebarMode, Tab, panes_for, quad_slots};

/// One harness, sized like the real window, with the SVG loaders installed the way `apps/zenman`
/// installs them (so icon painting exercises the real registry path).
fn harness() -> Harness<'static, ZenApp> {
    let session = common::session("kittest");
    let app = ZenApp::new(session, vec!["test boot line".into()]);
    shell_harness(app)
}

/// The one harness shape every test uses: window-sized, SVG loaders installed (the icon registry
/// needs them exactly as `apps/zenman` installs them), dark theme applied.
///
/// The accessibility check is **on**: every control the chrome draws — the workspace button, the
/// address buttons, each icon in the navigation ribbon — publishes a name, because an icon with no
/// name is unreachable by keyboard, test or screen reader alike.
fn shell_harness(app: ZenApp) -> Harness<'static, ZenApp> {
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

/// A press-and-release at one point of the window: what a click on a pane body is, with no widget
/// to grab hold of.
fn press_at(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    harness.run();
}

/// Open one pane's parent menu and let the panel appear (`app_menu.rs`).
fn open_app_menu(harness: &mut Harness<'static, ZenApp>) {
    click_chrome(harness, "menu");
    harness.run();
}

/// The fixture directory as the shell's path type.
fn fixture_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

/// Click the first control of one name. Every pane carries its own navigation ribbon, so a window
/// verb exists once per pane in a grid — `get_by_label`'s "exactly one" is the wrong demand here.
fn click_chrome(harness: &mut Harness<'static, ZenApp>, label: &str) {
    let at = harness
        .query_all_by_label(label)
        .map(|node| node.rect().center())
        .next()
        .unwrap_or_else(|| panic!("{label:?} is not in the widget tree"));
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    harness.run();
}

#[test]
fn the_chrome_status_bar_and_pane_placeholder_are_in_the_tree() {
    let mut harness = harness();
    harness.run();
    // One button where Go had `Workspace:` + `New` + `Delete` (`panels/header.rs`).
    harness.get_by_label("workspace");
    // The boot line lost its header cell and gained the status bar's middle.
    harness.get_by_label("test boot line");
    // Step 7's placeholder status line is gone: the bar is the real one (`panels/status_bar.rs`),
    // so the assertions are its own words — the selection cell and the pane cell.
    harness.get_by_label_contains("selected");
    harness.get_by_label_contains("in the listing");
    // And step 7's "empty pane" placeholder is now the no-tab placeholder (step 8 fills a pane that
    // *has* a tab with the listing; this harness has none, which is the other half of the state).
    harness.get_by_label_contains("no tab");
}

#[test]
fn chrome_controls_reach_the_widget_tree_and_the_layout_button_reaches_the_state() {
    let mut harness = harness();
    harness.run();
    // The navigation bar's global group: every one of them an icon with an accessible name, the
    // chord living in the tooltip rather than the label (`nav_bar.rs`). There is no single-pane
    // button: Go's two layout buttons *are* the F3/F4 chords and toggle themselves off — and they
    // are no longer icons in the bar, but tiles behind the parent menu (`app_menu.rs`).
    for name in ["history", "places", "custom actions", "menu"] {
        harness.get_by_label(name);
    }
    assert_eq!(
        harness.query_all_by_label("4-pane").count(),
        0,
        "a tile of the parent menu was drawn before the menu was opened"
    );
    open_app_menu(&mut harness);
    // Plan **D7**: one chord table, two front ends. The button no longer prints its key, so the
    // tooltip is what has to agree with the keymap — and it is read out of `KeyMap::hint`.
    let hint = harness
        .state()
        .keys
        .hint_text(zenman_ui::keymap::Command::QuadLayout);
    assert_eq!(hint, "F4", "the test must know the real chord");
    harness.get_by_label("4-pane").hover();
    harness.run();
    assert!(
        harness
            .query_all_by_label_contains(&format!("4-pane ({hint})"))
            .count()
            > 0,
        "the menu's tooltip did not carry `KeyMap::hint`'s chord ({hint})"
    );
    // Clicking the quad tile must change the *state*, not just the picture.
    click_chrome(&mut harness, "4-pane");
    let app = harness.state();
    assert!(app.model.quad(), "the grid must follow the button");
    assert!(
        app.dock.layout.validate().is_ok(),
        "and the dock layout must stay valid"
    );
    assert_eq!(app.model.panes.len(), 4);
    // The same tile again is the off-state — plan F3's regression path, driven through the real
    // control that now owns it.
    click_chrome(&mut harness, "4-pane");
    assert!(
        !harness.state().model.quad() && harness.state().model.layout_mode_is_consistent(),
        "and 4-pane toggles itself back off"
    );
    assert_eq!(harness.state().model.panes.len(), 1);
    click_chrome(&mut harness, "2-pane");
    assert_eq!(harness.state().model.panes.len(), 2);
    click_chrome(&mut harness, "2-pane");
    assert!(
        !harness.state().model.quad() && harness.state().model.layout_mode_is_consistent(),
        "and 2-pane toggles too"
    );
    assert_eq!(harness.state().model.panes.len(), 1);
}

#[test]
fn the_zoom_row_steps_the_shell_and_the_level_reaches_the_config() {
    let mut harness = harness();
    harness.run();
    // The row is the parent menu's, and its three cells carry a name even where they show a glyph.
    for name in ["zoom out", "reset zoom", "zoom in"] {
        assert_eq!(
            harness.query_all_by_label(name).count(),
            0,
            "{name:?} belongs to the menu, and the menu is closed"
        );
    }
    open_app_menu(&mut harness);
    for name in ["zoom out", "reset zoom", "zoom in"] {
        assert!(
            harness.query_all_by_label(name).count() > 0,
            "{name:?} is not in the widget tree"
        );
    }
    assert_eq!(
        harness.state().zoom.percent(),
        100,
        "the config's own default level"
    );
    // One click is ten per cent, printed, and handed to egui (`zoom.rs`).
    click_chrome(&mut harness, "zoom in");
    assert_eq!(harness.state().zoom.percent(), 110);
    assert!(
        (harness.ctx.zoom_factor() - 1.1).abs() < 0.001,
        "the whole UI follows the row"
    );
    assert_eq!(harness.state().zoom.status().caption(), "110%");
    click_chrome(&mut harness, "zoom out");
    click_chrome(&mut harness, "zoom out");
    assert_eq!(harness.state().zoom.percent(), 90);
    assert!(
        (harness.ctx.zoom_factor() - 0.9).abs() < 0.001,
        "and the row can go back down past where it started"
    );
    // The level the row is at is the level the next boot starts at, through the shell's own flush —
    // the one `flush_session` calls on the way out, debounce ignored.
    harness
        .state_mut()
        .flush_zoom()
        .expect("the level is writable");
    assert_eq!(harness.state().session.config().zoom_percent, 90);
    // The middle cell is the reset, and it is inert at 100% — so it is reached for from 90%.
    click_chrome(&mut harness, "reset zoom");
    assert_eq!(harness.state().zoom.percent(), 100);
    assert!(
        (harness.ctx.zoom_factor() - 1.0).abs() < 0.001,
        "and the scale is the native one again"
    );
}

#[test]
fn the_parent_menu_survives_its_tiles_and_closes_only_when_it_is_told_to() {
    let mut harness = harness();
    harness.run();
    open_app_menu(&mut harness);
    assert!(
        menu_is_open(&harness),
        "the panel did not open behind the button"
    );

    // A tile is a switch, and the panel is what shows which way it is set: clicking one may not
    // cost the panel, or reading the second answer means opening the menu twice.
    click_chrome(&mut harness, "2-pane");
    assert_eq!(harness.state().model.panes.len(), 2, "the switch flipped");
    assert!(
        menu_is_open(&harness),
        "a click on a tile closed the panel it was clicked in"
    );
    click_chrome(&mut harness, "4-pane");
    assert_eq!(harness.state().model.panes.len(), 4);
    assert!(
        menu_is_open(&harness),
        "and the same for a second tile, in a bar that changed shape underneath"
    );

    // The header's `X` is the panel's own way out.
    click_chrome(&mut harness, "Close menu");
    assert!(
        !menu_is_open(&harness),
        "the close button left the panel on screen"
    );

    // A click anywhere else is the other way out.
    open_app_menu(&mut harness);
    press_at(&mut harness, egui::pos2(200.0, 600.0));
    assert!(
        !menu_is_open(&harness),
        "a click outside the panel left it on screen"
    );

    // And the parent button itself, which is how every other bar button behaves.
    open_app_menu(&mut harness);
    click_chrome(&mut harness, "menu");
    assert!(
        !menu_is_open(&harness),
        "the parent button did not close the panel it had opened"
    );
}

/// `true` while the parent menu's tiles are on screen: the panel exists in the a11y tree exactly
/// when it is open (`app_menu.rs`).
fn menu_is_open(harness: &Harness<'static, ZenApp>) -> bool {
    harness.query_all_by_label("4-pane").count() > 0
}

#[test]
fn drawers_toggle_from_their_ribbon_buttons() {
    let mut harness = harness();
    harness.run();
    assert_eq!(harness.state().model.left_drawer.mode, SidebarMode::Off);
    // The ribbon *cycles*: the first click docks (the chord, `H`/`Ctrl+B`, still just opens).
    click_chrome(&mut harness, "places");
    assert_eq!(
        harness.state().model.left_drawer.mode,
        SidebarMode::On,
        "the first cycle click docks the places drawer"
    );
    // Step 15b: the drawers hold their real content — Go's section titles (uppercase, per
    // `.sidebar-section-title`) and the history panel's Go title.
    harness.get_by_label("PLACES");
    click_chrome(&mut harness, "custom actions");
    assert_eq!(
        harness.state().model.right_drawer.mode,
        SidebarMode::On,
        "the first cycle click docks the custom-actions drawer"
    );
    // Go's right drawer is headed by its own `.sidebar-header h2`, not by a section title.
    harness.get_by_label("Custom Actions");
    click_chrome(&mut harness, "history");
    assert_eq!(
        harness.state().model.log_panel.mode,
        SidebarMode::On,
        "the first cycle click docks the history panel"
    );
    harness.get_by_label("Action History");
    // The left drawer's header is Go's `Zen-Man` (`index.html:21`) — the product name belongs to the
    // drawer and the window title, not to the global header.
    harness.get_by_label("Zen-Man");
}

#[test]
fn the_layout_button_opens_a_pane_that_is_already_live() {
    // The reported defect: the 2-pane button drew a second panel with no address bar, so nothing
    // (sidebar, ribbon, keys) could drive it. Go's `updateLayout` seeds it; this is that, through the
    // real control and a real click.
    let tag = "shell-live-pane";
    let dir = common::listing_tree(tag);
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&dir));
    let mut harness = shell_harness(app);
    harness.run();

    open_app_menu(&mut harness);
    click_chrome(&mut harness, "2-pane");
    let paths: Vec<Option<FsPath>> = quad_slots()
        .into_iter()
        .filter(|slot| harness.state().model.panes.contains_key(slot))
        .map(|slot| {
            harness
                .state()
                .model
                .panes
                .get(&slot)
                .and_then(|pane| pane.active_tab())
                .map(|tab| tab.path.clone())
        })
        .collect();
    assert_eq!(
        paths,
        vec![Some(fixture_path(&dir)); 2],
        "both panes of the split show a directory — neither is a dead panel"
    );

    // A press in the new pane's body focuses it (the whole pane is the click target, as in Go's
    // `setupPaneListeners`), which is what makes the drawer's rows land there.
    press_at(&mut harness, egui::pos2(1_100.0, 500.0));
    assert_eq!(
        harness.state().model.active_pane,
        PaneSlot::Right,
        "the new pane takes the focus on a click in its listing"
    );
}

#[test]
fn a_narrow_pane_folds_its_ribbon_before_it_starves_the_address_bar() {
    // The ribbon is capped by the address strip's floor, not by a button count: a pane too narrow
    // for the whole ribbon puts it behind one overflow button instead of eating the trail.
    let session = common::session("fold");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(quad_slots());
    // With tabs, because the point of the fold is that the chrome gives room back to the panes: a
    // workspace control that grew with its name used to push the whole strip out of a narrow leaf.
    for (ix, slot) in quad_slots().into_iter().enumerate() {
        let id = app.model.next_tab_id();
        app.model
            .pane_mut(slot)
            .tabs
            .push(Tab::new(id, FsPath::ROOT, format!("leaf {ix}")));
    }
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(egui::vec2(900.0, 480.0))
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
    // Four panes in a 900x480 window: every one of them below the fold.
    assert_eq!(
        harness.query_all_by_label("More controls").count(),
        4,
        "each pane's ribbon folded into its own overflow button"
    );
    assert_eq!(
        harness.query_all_by_label("4-pane").count(),
        0,
        "and not one of them kept a global button inline"
    );
    // The window's verbs are still one click away — that is the difference between folded and gone.
    click_chrome(&mut harness, "More controls");
    assert!(
        harness
            .query_all_by_label_contains("Action history")
            .count()
            > 0,
        "the overflow menu did not open its rows"
    );
    // And the tabs survived: one close button per pane, every one of them inside the window.
    for node in harness.query_all_by_label("Close tab") {
        assert!(
            node.rect().max.x <= 900.0 && node.rect().min.x >= 0.0,
            "a tab of the strip was pushed out of the window: {:?}",
            node.rect()
        );
    }
    assert_eq!(
        harness.query_all_by_label("Close tab").count(),
        4,
        "the workspace control ate a pane's whole tab strip"
    );
}

#[test]
fn the_grid_restructures_with_the_same_layout_entry_points_the_binary_will_use() {
    // State-level twin of the click test: every mode reachable, dock valid, panes consistent.
    let session = common::session("grid");
    let mut app = ZenApp::new(session, Vec::new());
    for slots in [
        panes_for(LayoutMode::Single),
        panes_for(LayoutMode::Split),
        quad_slots(),
    ] {
        app.set_layout(slots.clone());
        assert_eq!(app.model.panes.len(), slots.len());
        assert!(app.dock.layout.validate().is_ok());
        if slots.len() < 4 {
            assert!(app.model.layout_mode_is_consistent());
        }
    }
}

#[test]
fn a_tab_title_shows_in_the_pane() {
    let session = common::session("strip");
    let mut app = ZenApp::new(session, Vec::new());
    let id = app.model.next_tab_id();
    let tab = Tab::new(id, FsPath::ROOT, "downloads");
    app.model.pane_mut(PaneSlot::Left).tabs.push(tab);
    let mut harness = shell_harness(app);
    harness.run();
    // The pane header and the strip both name the tab; the placeholder is a real label.
    harness.get_by_label("downloads");
}

/// The rects of the strip's tabs, left to right. The word a tab shows is also the shown tab's
/// breadcrumb chip, so the label alone is not enough: the strip is the top-most thing in the window
/// that carries the word, and the two nodes up there are the two tabs.
fn strip_rects(harness: &Harness<'static, ZenApp>, word: &str) -> Vec<egui::Rect> {
    let rects: Vec<egui::Rect> = harness
        .query_all_by_label(word)
        .map(|node| node.rect())
        .collect();
    let top = rects
        .iter()
        .map(|rect| rect.min.y)
        .fold(f32::INFINITY, f32::min);
    let mut strip: Vec<egui::Rect> = rects
        .into_iter()
        .filter(|rect| (rect.min.y - top).abs() < 1.0)
        .collect();
    strip.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
    strip
}

/// Park the pointer on a tab and let egui's `tooltip_delay` pass. One move, then frames: a move every
/// frame is a pointer that is *still travelling*, which is exactly what the delay waits out
/// (`Tooltip::should_show_tooltip`). The harness steps a quarter second a frame, so four is plenty.
fn hold_pointer(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    common::move_to(harness, at);
    for _ in 0..4 {
        harness.run();
    }
}

/// The strip says the basename, so two tabs of one name are two copies of one word — and the hover is
/// the only thing that says which `bin` is which (`panels/tab_bar.rs`, Go's tab `title` attribute).
/// The whole store path is the hover text, the pointer gets it per tab, and the tab it is *not* on
/// keeps quiet.
#[test]
fn two_tabs_of_one_name_say_which_path_they_are() {
    let nested = common::nested_tree("strip-hover");
    for parent in ["alpha", "beta"] {
        std::fs::create_dir_all(nested.join(parent).join("bin"))
            .expect("a directory named `bin` under each parent");
    }
    let session = common::session("strip-hover");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    for parent in ["alpha", "beta"] {
        app.open_tab(
            PaneSlot::Left,
            fixture_path(&nested.join(parent).join("bin")),
        );
    }
    let mut harness = shell_harness(app);
    harness.run();
    let tabs = harness.state().model.panes[&PaneSlot::Left].tabs.clone();
    assert_eq!(
        tabs.iter()
            .map(|tab| tab.title.as_str())
            .collect::<Vec<_>>(),
        ["bin", "bin"],
        "fixture: two tabs the strip cannot tell apart by title alone"
    );
    let paths: Vec<String> = tabs.iter().map(|tab| tab.path.to_string()).collect();
    assert_ne!(paths[0], paths[1], "fixture: the two paths differ");

    let rects = strip_rects(&harness, "bin");
    assert_eq!(rects.len(), 2, "fixture: two `bin` tabs on the strip");

    for ix in 0..2 {
        hold_pointer(&mut harness, rects[ix].center());
        let here = harness
            .query_all_by_label(&paths[ix])
            .map(|node| node.rect())
            .collect::<Vec<_>>();
        // The tooltip is a popup *under* the tab, not the tab's own text: the strip is the top-most
        // thing that carries the word, so anything below its row is the hover and nothing else.
        assert!(
            here.iter().any(|rect| rect.min.y > rects[ix].max.y),
            "hovering the {ix} tab showed no {:?} tooltip ({here:?})",
            paths[ix]
        );
        assert!(
            harness
                .query_all_by_label(&paths[1 - ix])
                .map(|node| node.rect())
                .all(|rect| rect.min.y <= rects[ix].max.y),
            "{} is offered while the pointer sits on {} — the strip told the wrong tab which path it \
             is",
            paths[1 - ix],
            paths[ix]
        );
    }
}

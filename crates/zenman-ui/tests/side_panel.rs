//! Step 15b: the side panels (plan §5.8 `panels/side_panel.rs`; defects D8/D9/D10 of §9.2
//! step-15a).
//!
//! The panels are a *view* of `Session::places`, so the tests are the three things the drawers now
//! promise: a favourite that survives the settings file, a place that navigates the real pane seam,
//! an unreachable place that says so, and a history panel that speaks Go's language.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::ops::delete::DeleteReq;
use zenman_core::ops::mkdir::MkdirReq;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::services::places::PlaceKind;
use zenman_core::store::config::{LayoutMode, PaneSlot, ZenConfig};

use zenman_ui::app::ZenApp;
use zenman_ui::panels::action_log;
use zenman_ui::panels::side_panel::{self, SidePanelCommand};
use zenman_ui::persist::{Persisted, ShellSettings};
use zenman_ui::state::{DrawerSection, DrawerState, SectionFold, SidebarMode, panes_for};
use zenman_ui::theme::Tokens;

fn app(tag: &str, dir: &Path) -> ZenApp {
    common::remove_tree(
        &std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("zenman-ui-fixtures")
            .join(format!("zenman-ui-test-{tag}")),
    );
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, FsPath::from_abs(abs(dir)));
    app
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::from_path(path.display().to_string().as_str())
        .unwrap_or_else(|e| panic!("{}: {}", path.display(), e.user_message()))
}

fn shown_path(app: &ZenApp, slot: PaneSlot) -> Option<FsPath> {
    app.model
        .panes
        .get(&slot)
        .and_then(|pane| pane.active_tab())
        .map(|tab| tab.path.clone())
}

/// Wait for a job (the permanent delete) to land: core coalesces on a wall clock (plan §9.2 step 9).
fn settle(mut probe: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if probe() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the engine never answered within 4 s");
}

#[test]
fn a_favourite_round_trips_through_the_settings_file_and_a_reload() {
    let tag = "side-favourites";
    let dir = common::listing_tree(tag);
    let app = app(tag, &dir);
    let config = app.session.paths().config.clone();
    let before = app.session.favourites().len();
    let path = dir.display().to_string();

    let after = app
        .session
        .add_favourite(&path)
        .unwrap_or_else(|e| panic!("add: {}", e.user_message()));
    assert_eq!(after.len(), before + 1, "the list grew by one");
    assert!(
        after.iter().any(|b| b.path == path),
        "and holds the path we handed it: {after:?}"
    );

    // The write really is the settings file, not just the in-memory copy: `ZenConfig::load` is what
    // `Session::open` reads at boot, so a reload sees exactly this.
    let reloaded =
        ZenConfig::load(&config).unwrap_or_else(|e| panic!("reload: {}", e.user_message()));
    assert!(
        reloaded.bookmarks.iter().any(|b| b.path == path),
        "a reload sees the favourite: {:?}",
        reloaded.bookmarks
    );
    assert_eq!(
        reloaded.bookmarks,
        app.session.favourites(),
        "and agrees with the live session"
    );

    // Go deduplicates on add (`api/places.go:151-159`).
    let again = app
        .session
        .add_favourite(&format!("{path}/"))
        .unwrap_or_else(|e| panic!("add again: {}", e.user_message()));
    assert_eq!(
        again.len(),
        after.len(),
        "a trailing slash is not a second favourite"
    );

    let gone = app
        .session
        .remove_favourite(&path)
        .unwrap_or_else(|e| panic!("remove: {}", e.user_message()));
    assert_eq!(gone.len(), before, "the row is gone from the live list");
    let reloaded =
        ZenConfig::load(&config).unwrap_or_else(|e| panic!("reload: {}", e.user_message()));
    assert_eq!(reloaded.bookmarks, gone, "and from the file");
}

#[test]
fn a_relative_favourite_is_refused_rather_than_stored() {
    let tag = "side-relative";
    let dir = common::listing_tree(tag);
    let app = app(tag, &dir);
    let before = app.session.favourites().len();
    let answer = app.session.add_favourite("relative/way");
    assert!(answer.is_err(), "Go's path field is an absolute path");
    assert_eq!(
        app.session.favourites().len(),
        before,
        "and a refusal changed nothing"
    );
}

#[test]
fn a_place_row_navigates_the_active_pane_through_the_pane_seam() {
    let tag = "side-navigate";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let places = app.session.places();
    let home = places
        .user
        .iter()
        .find(|p| p.kind == PlaceKind::Home && p.exists)
        .unwrap_or_else(|| panic!("Home is a real place here: {:?}", places.user));
    let command = SidePanelCommand::navigate(&home.path).expect("Home is an absolute path");
    app.run_side_panel_command(command);
    assert_eq!(
        shown_path(&app, PaneSlot::Left),
        Some(FsPath::from_abs(abs(Path::new(&home.path)))),
        "the drawer drove the tab through `PaneCommand::Navigate`"
    );
    // …and the mounted drives navigate the same way.
    let disk = places
        .disks
        .first()
        .unwrap_or_else(|| panic!("there is always a root filesystem"));
    app.run_side_panel_command(
        SidePanelCommand::navigate(&disk.mount_point).expect("a mount point is absolute"),
    );
    assert_eq!(
        shown_path(&app, PaneSlot::Left),
        Some(FsPath::from_abs(abs(Path::new(&disk.mount_point)))),
        "a disk row navigates too"
    );
}

#[test]
fn a_place_row_opens_a_tab_in_a_pane_that_has_none() {
    let tag = "side-navigate-empty";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    // A second pane with no tab at all — the shape a fresh split used to arrive in.
    app.set_layout(panes_for(LayoutMode::Split));
    let ids: Vec<_> = app.model.panes[&PaneSlot::Right]
        .tabs
        .iter()
        .map(|tab| tab.id)
        .collect();
    app.model
        .panes
        .get_mut(&PaneSlot::Right)
        .expect("the split has a right pane")
        .close_tabs(&ids);
    assert!(app.model.panes[&PaneSlot::Right].tabs.is_empty());
    app.model.active_pane = PaneSlot::Right;

    let places = app.session.places();
    let disk = places
        .disks
        .first()
        .unwrap_or_else(|| panic!("there is always a root filesystem"));
    // Go's `navigateTo` bailed here (`navigation.js:55-58`) and the click was simply lost; the port
    // opens the tab the click asked for.
    app.run_side_panel_command(
        SidePanelCommand::navigate(&disk.mount_point).expect("a mount point is absolute"),
    );
    assert_eq!(
        shown_path(&app, PaneSlot::Right),
        Some(FsPath::from_abs(abs(Path::new(&disk.mount_point)))),
        "the drive row opened its directory in the empty pane"
    );
    assert_eq!(
        app.model.active_pane,
        PaneSlot::Right,
        "and stayed where the user had focused"
    );
}

#[test]
fn an_unreachable_place_is_a_typed_state_not_a_dead_row() {
    let tag = "side-missing";
    let dir = common::listing_tree(tag);
    let app = app(tag, &dir);
    let missing = dir.join("no-such-place");
    app.session
        .add_favourite(&missing.display().to_string())
        .unwrap_or_else(|e| panic!("add: {}", e.user_message()));
    let places = app.session.places();
    let row = places
        .favourites
        .iter()
        .find(|p| p.path == missing.display().to_string())
        .expect("the row is still listed");
    assert!(!row.exists, "it knows the place is not there");
    let note = side_panel::place_note(row).expect("and it says why");
    assert!(note.starts_with("unreachable"), "the wording: {note}");
    assert!(
        SidePanelCommand::navigate(&row.path).is_some(),
        "the row still answers — the pane shows core's own typed directory error"
    );
}

#[test]
fn a_drawer_row_is_ellipsised_to_the_panel_width_it_actually_has() {
    // The cut is pixel-measured now, so it needs a real font: an immediate-mode harness (no
    // renderer, no window), with the three cases collected during the frame and asserted after it.
    let tokens = Tokens::dark();
    let long = "/run/media/jang/VERY-LONG-VOLUME-NAME-that-will-not-fit-a-250px-panel";
    let width = tokens.left_drawer_width - (tokens.drawer_pad_x + tokens.drawer_row_pad_x) * 2.0;
    let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let sink = rows.clone();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(tokens.left_drawer_width, 200.0))
        .with_context_setup(|ctx| {
            zenman_ui::theme::fonts::install(ctx);
        })
        .build_ui(move |ui| {
            let mut sink = sink.borrow_mut();
            if !sink.is_empty() {
                return;
            }
            for (text, width) in [(long, width), (long, 1.0), ("Home", width)] {
                sink.push(side_panel::ellipsize_to_width(ui, text, width, &tokens));
            }
        });
    harness.run();
    let rows = rows.borrow();
    let (cut, tiny, whole) = (&rows[0], &rows[1], &rows[2]);
    assert!(cut.chars().count() < long.chars().count(), "{cut}");
    assert!(cut.ends_with('…'), "and it is marked as cut: {cut}");
    assert!(
        tiny.chars().count() <= 2,
        "a 1-point column still produces a row, not an overflow: {tiny}"
    );
    assert_eq!(whole, "Home", "a short label is untouched");
}

#[test]
fn the_history_panel_uses_gos_vocabulary_and_a_real_permanent_record() {
    let tag = "side-history";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    // The fixture tree persists between runs (`common`), so the row this test makes is cleared first.
    let _ = std::fs::remove_dir(dir.join("side-kept"));
    // A reversible record…
    app.session
        .mkdir(
            &MkdirReq::new(abs(&dir), "side-kept"),
            app.session.next_origin(),
        )
        .unwrap_or_else(|e| panic!("mkdir: {}", e.user_message()));
    // …and a genuine permanent one: `Session::delete` with the trash ladder skipped, which is the
    // only record core logs as not reversible.
    let victim = dir.join("side-victim.txt");
    let _ = std::fs::remove_file(&victim);
    std::fs::write(&victim, b"gone").expect("a file to delete");
    app.session
        .delete(
            &DeleteReq::permanent(vec![abs(&victim)]),
            app.session.next_origin(),
        )
        .unwrap_or_else(|e| panic!("delete: {}", e.user_message()));
    app.model.log_panel = DrawerState::shown(SidebarMode::On);
    settle(|| {
        app.log.mark_dirty();
        action_log::tick(&mut app);
        app.log.page.rows.iter().any(|r| !r.reversible)
    });
    let rows = &app.log.page.rows;
    let permanent = rows
        .iter()
        .find(|r| !r.reversible)
        .expect("the permanent delete is logged as irreversible");
    assert_eq!(
        action_log::trailing_marker(permanent),
        Some(action_log::PERMANENT),
        "and the row shows Go's `permanent` marker"
    );
    let undoable = rows
        .iter()
        .find(|r| r.can_revert)
        .expect("the mkdir can be undone");
    assert_eq!(
        action_log::trailing_marker(undoable),
        None,
        "that one shows Undo"
    );
    assert!(
        permanent.ago.ends_with(" ago"),
        "Go's relative time, not an RFC 3339 stamp: {:?}",
        permanent.ago
    );
    assert_eq!(action_log::TITLE, "Action History", "Go's title");
    assert!(
        action_log::DESCRIPTION.contains("Reversible actions"),
        "Go's description line"
    );
    assert_eq!(action_log::row_icon("mkdir"), "folder", "a per-type icon");
    assert_eq!(action_log::row_icon("delete"), "trash");
    assert_ne!(
        action_log::row_icon("mkdir"),
        action_log::row_icon("rename"),
        "and they differ by type"
    );
}
// --------------------------------------------------------------------------- the folder menu
//
// Go hangs one `contextmenu` handler on every `.sidebar-item` — places (`sidebar.js:32-37`), bookmarks
// (`:90-95`), mounts (`:129-134`) — and all three call `showFolderContextMenu`, whose item set is
// `Open in New Tab` ─ `Copy Path` `Copy Name` (`context-menu.js:146-160`). A right-click on a row is
// therefore about **the row's folder**, never about the pane's selection or its directory.

/// The whole shell, with the left drawer open.
fn drawer_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(egui::vec2(1200.0, 800.0))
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

/// The centre of a drawer row's a11y node, by label.
///
/// The label alone is not a key: a bookmark called `listing` shares its text with the tab title and the
/// breadcrumb chip of the same directory. The drawer's own band is what distinguishes it — everything
/// left of `Tokens::left_drawer_width` is the drawer, and a row of it is the only thing a click there can
/// reach.
fn row_at(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Pos2 {
    let width = Tokens::dark().left_drawer_width;
    let rects: Vec<_> = harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .filter(|rect| rect.max.x <= width)
        .collect();
    assert_eq!(
        rects.len(),
        1,
        "exactly one row of the drawer (x <= {width}) is called {label:?}"
    );
    rects[0].center()
}

fn is_open(harness: &Harness<'static, ZenApp>) -> bool {
    harness.state().menu.is_some()
}

/// Choose an open menu's row: press and release in **separate** frames, because one frame only records
/// the press — and the press is also what closes a menu whose item is chosen, so a single-frame
/// `Queryable::click` never reaches the row.
fn click_row(harness: &mut Harness<'static, ZenApp>, label: &str) {
    let at = harness.get_by_label(label).rect().center();
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        harness.run();
    }
}

fn right_click(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    harness.run();
    harness.run();
}

/// The labels of the open menu, in order — the same read `tests/menus.rs` uses, so an item that is
/// only ever painted and never routed cannot pass for one.
fn labels(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .menu_specs()
        .iter()
        .flatten()
        .map(|spec| spec.label.clone())
        .collect()
}

/// Every left-drawer row answers a right-click with the folder menu, for **its own** path — and a
/// right-click is not a navigation, so the pane behind it is untouched.
#[test]
fn right_clicking_a_drawer_row_opens_the_folder_menu_for_that_row() {
    let tag = "side-folder-menu";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let places = app.session.places();
    let home = places
        .user
        .iter()
        .find(|p| p.kind == PlaceKind::Home && p.exists)
        .expect("Home is a real place here");
    let disk = places.disks.first().expect("there is a root filesystem");
    app.session
        .add_favourite(&dir.display().to_string())
        .unwrap_or_else(|e| panic!("add: {}", e.user_message()));
    let favourites = app.session.places().favourites;
    let wanted: Vec<(&str, String, String)> = vec![
        ("place", home.label.clone(), home.path.clone()),
        (
            "bookmark",
            favourites[0].label.clone(),
            favourites[0].path.clone(),
        ),
        ("drive", disk.label.clone(), disk.mount_point.clone()),
    ];

    app.model.left_drawer.mode = SidebarMode::On;
    let listing = shown_path(&app, PaneSlot::Left).expect("the tab has a directory");
    let mut harness = drawer_harness(app);
    for (kind, label, path) in wanted {
        let at = row_at(&mut harness, &label);
        right_click(&mut harness, at);
        let open =
            harness.state().menu.clone().unwrap_or_else(|| {
                panic!("right-clicking the {kind} row {label:?} opened no menu")
            });
        assert_eq!(
            open.target,
            zenman_ui::menus::MenuTarget::Folder,
            "a {kind} row opens the folder menu"
        );
        assert_eq!(
            open.folder
                .and_then(|folder| folder.host_abs().map(|p| p.as_path().display().to_string())),
            Some(path.clone()),
            "and it is about {path:?}, the row's own path"
        );
        assert_eq!(
            shown_path(harness.state(), PaneSlot::Left),
            Some(listing.clone()),
            "a right-click never navigates ({label:?})"
        );
        // Escape is the shell's own way out of a menu (`app.js:276`).
        harness.input_mut().events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        harness.run();
        assert!(
            harness.state().menu.is_none(),
            "the menu of the row just tested is closed before the next one"
        );
    }
}

/// The menu a drawer row raises is the reference's, item for item and in its order, painted and not
/// merely routed. What the items *do* when chosen is the folder menu's own behaviour — asserted
/// end-to-end for the row's path by [`the_drawer_menu_opens_the_row_in_a_new_tab`] below, and its copy
/// half by `tests/menus.rs::the_folder_menu_copies_the_chip_and_not_the_selection`, which drives the
/// identical menu opened from a breadcrumb chip.
#[test]
fn the_drawer_menu_offers_the_folder_items_in_gos_order() {
    let tag = "side-folder-items";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let disk = app
        .session
        .places()
        .disks
        .first()
        .cloned()
        .expect("a root filesystem");
    app.model.left_drawer.mode = SidebarMode::On;
    let mut harness = drawer_harness(app);

    let at = row_at(&mut harness, &disk.label);
    right_click(&mut harness, at);
    assert_eq!(
        labels(&harness),
        vec![
            "Open in new tab".to_string(),
            // §11.2's addition to Go's list: the chip names a directory, so the size verb belongs
            // beside `Open in new tab`. Everything else is `context-menu.js:134-156`, item for item.
            "Folder size".to_string(),
            "Copy path".to_string(),
            "Copy name".to_string(),
        ],
        "Go's `Open in New Tab` ─ `Copy Path` `Copy Name`, plus the port's one size row"
    );
    for label in ["Open in new tab", "Folder size", "Copy path", "Copy name"] {
        assert_eq!(
            harness.query_all_by_label(label).count(),
            1,
            "{label} is drawn, not only routed"
        );
    }
}

/// `Open in new tab` on a row is Go's `open-path-in-new-tab` → `createTab(paneId, targetPath)`: a new
/// tab, listing **the row's** folder — the mouse all the way through, from the row's right-click to the
/// shell's folder dispatch.
#[test]
fn the_drawer_menu_opens_the_row_in_a_new_tab() {
    let tag = "side-folder-tab";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let disk = app
        .session
        .places()
        .disks
        .first()
        .cloned()
        .expect("a root filesystem");
    app.model.left_drawer.mode = SidebarMode::On;
    let mut harness = drawer_harness(app);
    let before = harness.state().model.panes[&PaneSlot::Left].tabs.len();

    let at = row_at(&mut harness, &disk.label);
    right_click(&mut harness, at);
    click_row(&mut harness, "Open in new tab");

    let pane = &harness.state().model.panes[&PaneSlot::Left];
    assert_eq!(pane.tabs.len(), before + 1, "one tab was added");
    assert_eq!(
        pane.active_tab().map(|tab| tab.path.to_string()),
        Some(disk.mount_point.clone()),
        "and it lists the folder of the row, not the pane's own directory"
    );
    assert!(!is_open(&harness), "a chosen item closes the menu");
}

// --------------------------------------------------------------------------- the section fold
//
// A left-drawer section header is also its fold control (`docs/quick-launch-plan.md` §2–§3): the
// panel's vertical estate is finite, so a long bookmark list must not cost the user the drives under
// it. The fold is *shell view state* — `config.toml` beside the drawer modes, never the Go-parity
// `config.json` — so what the tests below have to prove is that the header click folds, that one
// section's fold is not another's, and that a restart comes back with the same sections open.

/// The drawer's a11y nodes of one label, inside the drawer's own band — the same band [`row_at`]
/// resolves a row in. `row_at` cannot answer "is this row gone?", it panics on anything but exactly
/// one node; this is the count both halves of a fold test need.
fn drawer_nodes(harness: &Harness<'static, ZenApp>, label: &str) -> usize {
    let width = Tokens::dark().left_drawer_width;
    harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .filter(|rect| rect.max.x <= width)
        .count()
}

/// A section header's rect, addressed by the accessible name the section is known by.
fn header_rect(harness: &Harness<'static, ZenApp>, at: DrawerSection) -> egui::Rect {
    let label = at.title().to_uppercase();
    let rect = harness.get_by_label(&label).rect();
    assert!(
        rect.max.x <= Tokens::dark().left_drawer_width,
        "`{label}` is a header of the drawer, not a node of the panes behind it: {rect:?}",
    );
    rect
}

/// Favourite a folder that has a name of its own, so the bookmark row carries a label nothing else
/// in the frame says (a `listing` bookmark shares its text with the tab title and the breadcrumb).
fn favourite_named(app: &mut ZenApp, dir: &Path, name: &str) -> String {
    let target = dir.join(name);
    std::fs::create_dir_all(&target).expect("a folder to favourite");
    app.session
        .add_favourite(&target.display().to_string())
        .unwrap_or_else(|e| panic!("add: {}", e.user_message()));
    name.to_owned()
}

/// Park the pointer on a point, so a hover-revealed affordance (a tooltip) is in the tree to read
/// — the tooltip is still how Go's words reach a user, even now that each section's `+` also
/// carries its name in the a11y tree ([`add_button`]).
fn hover_at(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    for _ in 0..3 {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(at));
        harness.run();
    }
}

/// The centre of the `+` a section header carries, addressed by the accessible name the button
/// now carries — the same words as its hover text. The drawer has two `+` buttons, both drawn as
/// a bare `+`; `section()` gives each a `widget_info` name so a test or a screen reader can tell
/// them apart without aiming (`sidebars.rs`'s rule), which retires the header-band y filter this
/// helper used to need.
fn add_button(harness: &Harness<'static, ZenApp>, at: DrawerSection) -> egui::Pos2 {
    let name = match at {
        DrawerSection::QuickLaunch => "Add a Quick Launch app",
        DrawerSection::Bookmarks => "Add Current to Bookmarks",
        other => panic!("{} carries no `+`", other.title()),
    };
    harness.get_by_label(name).rect().center()
}

/// One real click (press frame, release frame) at a point — the [`click_row`] gesture for targets a
/// label cannot address.
fn click_at(harness: &mut Harness<'static, ZenApp>, at: egui::Pos2) {
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        harness.run();
    }
}

/// The four headers draw, in the drawer's order, with Quick Launch between Places and Bookmarks.
#[test]
fn the_four_section_headers_draw_in_the_drawers_order() {
    let tag = "fold-order";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    app.model.left_drawer.mode = SidebarMode::On;
    let harness = drawer_harness(app);
    let names: Vec<&str> = DrawerSection::ALL.iter().map(|s| s.title()).collect();
    assert_eq!(
        names,
        vec!["Places", "Quick Launch", "Bookmarks", "Mounted Drives"],
        "`DrawerSection::ALL` *is* the drawer's order, so the one assertion pins the whole list"
    );
    let mut drawn: Vec<(String, f32)> = Vec::new();
    for at in DrawerSection::ALL {
        let label = at.title().to_uppercase();
        // The name a screen reader (and `header_rect`) calls the section by must resolve to
        // exactly one node in the drawer's band — the title is *painted*, not `ui.label`ed, so
        // a second node of the same name would make `get_by_label` refuse the header outright.
        let width = Tokens::dark().left_drawer_width;
        let nodes = harness
            .query_all_by_label(&label)
            .map(|node| node.rect())
            .filter(|rect| rect.max.x <= width)
            .count();
        assert_eq!(
            nodes, 1,
            "`{label}` names exactly one node of the drawer's band"
        );
        drawn.push((label, header_rect(&harness, at).min.y));
    }
    for pair in drawn.windows(2) {
        assert!(
            pair[1].1 > pair[0].1,
            "{} draws below {}, not above it: {} vs {}",
            pair[1].0,
            pair[0].0,
            pair[1].1,
            pair[0].1
        );
        // The gap is strictly positive **and** the pair comes from `DrawerSection::ALL` in
        // order — the assertion only pins the drawer's order because the loop walks the
        // sections in the order the list itself claims to be the drawing order.
    }
    // An empty section still draws its header — and says it is empty (`empty_note`), which is the
    // only thing the Quick Launch band holds until the rows land.
    assert_eq!(
        drawer_nodes(&harness, "No quick launch"),
        1,
        "an expanded, empty Quick Launch says so in the same register as `No bookmarks`"
    );
}

/// The whole header line is the toggle: click it and the section's rows leave the accessibility tree,
/// click it again and they are back.
#[test]
fn clicking_a_section_header_folds_the_rows_and_clicking_again_restores_them() {
    let tag = "fold-click";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let bookmark = favourite_named(&mut app, &dir, "fold-click-mark");
    app.model.left_drawer.mode = SidebarMode::On;
    let mut harness = drawer_harness(app);
    assert_eq!(drawer_nodes(&harness, "Home"), 1, "Places starts open");
    assert_eq!(
        drawer_nodes(&harness, &bookmark),
        1,
        "and so does Bookmarks"
    );
    for folded in [true, false] {
        click_row(&mut harness, "PLACES");
        assert_eq!(
            harness.state().model.left_sections.places,
            folded,
            "the header click folded Places ({folded})"
        );
        assert_eq!(
            drawer_nodes(&harness, "Home"),
            usize::from(!folded),
            "and the row is {}",
            if folded { "gone" } else { "back" }
        );
        // The neighbour keeps its rows: the click was about one section.
        assert_eq!(
            drawer_nodes(&harness, &bookmark),
            1,
            "Bookmarks never moved"
        );
    }
    // The bookmarks section, whose header also carries the `+`: folding it hides the rows, and the
    // fold is still the header's, not the button's.
    click_row(&mut harness, "BOOKMARKS");
    assert!(
        harness.state().model.left_sections.bookmarks,
        "the bookmarks header folds too"
    );
    assert_eq!(drawer_nodes(&harness, &bookmark), 0, "its row is gone");
    // …and its `+` is still there: the header, and the button inside it, draw folded or not.
    let plus = add_button(&harness, DrawerSection::Bookmarks);
    click_row(&mut harness, "BOOKMARKS");
    assert_eq!(drawer_nodes(&harness, &bookmark), 1, "and unfolds");
    // …and its `+` is still there, and now answers by **name**: the button carries the same
    // words as its hover text, so it resolves without a pointer and without a band filter —
    // counted *before* the hover, because while the pointer is on the button its tooltip is a
    // second node of the same words.
    assert_eq!(
        harness
            .query_all_by_label("Add Current to Bookmarks")
            .count(),
        1,
        "the `+` says what it adds by name, not only under the pointer — Go's hover text is \
         still there (`hover_at` below) and now doubles as the accessible name"
    );
    hover_at(&mut harness, plus);
    // The `+` sits inside the header's rect but answers for itself: the later allocation is the one
    // the pointer belongs to, so favouriteing the pane never folds the section it lives in.
    click_at(&mut harness, plus);
    assert!(
        !harness.state().model.left_sections.bookmarks,
        "clicking the `+` did not fold Bookmarks"
    );
    assert!(
        harness
            .state()
            .session
            .favourites()
            .iter()
            .any(|mark| mark.path == dir.display().to_string()),
        "and it added the pane's own directory, which is what Go's button does"
    );
}

/// One section's fold is its own: folding Places leaves Bookmarks and the drives on screen, and the
/// stored state says exactly what was clicked.
#[test]
fn folding_one_section_leaves_its_neighbours_open() {
    let tag = "fold-neighbours";
    let dir = common::listing_tree(tag);
    let mut app = app(tag, &dir);
    let bookmark = favourite_named(&mut app, &dir, "fold-near-mark");
    let disk = app
        .session
        .places()
        .disks
        .first()
        .expect("there is a root filesystem")
        .label
        .clone();
    app.model.left_drawer.mode = SidebarMode::On;
    let mut harness = drawer_harness(app);

    click_row(&mut harness, "PLACES");
    assert_eq!(drawer_nodes(&harness, "Home"), 0, "Places folded");
    assert_eq!(drawer_nodes(&harness, &bookmark), 1, "Bookmarks did not");
    assert_eq!(
        drawer_nodes(&harness, &disk),
        1,
        "neither did Mounted Drives"
    );

    click_row(&mut harness, "BOOKMARKS");
    assert_eq!(drawer_nodes(&harness, &bookmark), 0, "Bookmarks folded");
    assert_eq!(drawer_nodes(&harness, "Home"), 0, "Places stayed folded");
    assert_eq!(
        drawer_nodes(&harness, &disk),
        1,
        "and the drives are still out"
    );
    assert_eq!(
        harness.state().model.left_sections,
        SectionFold {
            places: true,
            quick_launch: false,
            bookmarks: true,
            drives: false,
        },
        "the fold says exactly the two sections that were clicked"
    );
    // A folded section draws no empty note either — header, and nothing else.
    click_row(&mut harness, "QUICK LAUNCH");
    assert_eq!(
        drawer_nodes(&harness, "No quick launch"),
        0,
        "a folded Quick Launch draws neither its note nor anything else"
    );
}

/// The fold is view state, so it takes the same road as the drawer modes: the frame's snapshot, the
/// debounced autosave, `config.toml`, and `Persisted::restore` — with no new write call anywhere
/// (`docs/quick-launch-plan.md` §2).
#[test]
fn a_fold_reaches_the_settings_file_and_comes_back_as_it_was_left() {
    let tag = "fold-store";
    let dir = common::listing_tree(tag);
    let mut shell = app(tag, &dir);
    // The very command the header reports, answered by the shell (`run_side_panel_command`).
    shell.run_side_panel_command(SidePanelCommand::ToggleSection(DrawerSection::QuickLaunch));
    assert!(
        shell.model.left_sections.quick_launch,
        "the shell owns the answer"
    );
    let snap = shell.snapshot();
    assert_eq!(
        snap.left_sections, shell.model.left_sections,
        "and the frame's snapshot carries it"
    );
    // The existing autosave path, called exactly as the frame loop calls it.
    let mut persisted = Persisted::memory();
    persisted.autosave(&snap, Instant::now());
    let text = {
        let saved = persisted.settings.get();
        serde_json::to_string(saved).expect("the shell state serialises")
    };
    assert!(
        text.contains("\"quickLaunch\":true"),
        "the fold is in the state the store holds: {text}"
    );
    let from_file: ShellSettings =
        serde_json::from_str(&text).expect("what was written reads back");

    // …and a shell that starts from that file comes back with the same section folded.
    let mut reopened = Persisted::memory();
    reopened.settings.update(|s| *s = from_file);
    let mut next = app(tag, &dir);
    reopened.restore(&mut next, &|_| true);
    assert_eq!(
        next.model.left_sections,
        SectionFold {
            places: false,
            quick_launch: true,
            bookmarks: false,
            drives: false,
        },
        "the restore lands in the model the drawer reads"
    );

    // A file written before the field existed — the version that had no fold at all — folds nothing.
    let older: ShellSettings = serde_json::from_str(r#"{"left_drawer": "on", "log_panel": false}"#)
        .expect("a file from before the fold");
    assert_eq!(
        older.left_sections,
        SectionFold::default(),
        "no `leftSections` key, every section expanded"
    );
    let mut legacy = Persisted::memory();
    legacy.settings.update(|s| *s = older);
    let mut next = app(tag, &dir);
    legacy.restore(&mut next, &|_| true);
    for at in DrawerSection::ALL {
        assert!(
            !next.model.left_sections.is_folded(at),
            "{at} is open after a restore from the old file"
        );
    }
}

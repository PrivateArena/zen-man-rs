//! The drawer's grip, the row drag (§12) and the cross-list conversion (§13)
//! (`docs/quick-launch-plan.md`).
//!
//! Three lists answer to a grip — the left drawer's Bookmarks and Quick Launch, the right drawer's
//! Custom Actions — and the two the platform owns (Places, Mounted Drives) do not, because there is
//! nothing the user can put in front of `/home`. What this file owns, and `tests/quick_launch.rs`
//! does not: the *order*, and the pair of lists a dropped row can move between. Every assertion
//! lands on the engine's list (`Session::quick_launch()`, `favourites()`, `custom_actions()`) or on
//! the config re-read from disk, because a row that moves on screen but not in `config.json` is the
//! defect worth catching — and, for §13, in the *toast*, because a conversion the user cannot tell
//! from a reorder is a row that changed what it is in silence.
//!
//! The drags are driven with **real pointer events** through `common::drag` — the same helper the
//! file drags use — because the thing under test is the chain grip → `drag_started()` → shell state
//! → rects the frame drew → `MoveRow`/`ConvertRow`, and any link of it faked would hide the others.
//! The pure arithmetic of a drop (the splice, the `End`, the write order, the gone-row refusal) goes
//! through `run_side_panel_command` instead, the way `tests/tab_groups.rs` drives the strip's drag: a
//! target is a *command argument*, and a test that has to move a mouse to say "before row B" is
//! testing the mouse. What does *not* go through the command lane is the drop target itself: §13's
//! two states of paint are measured off the rendered frame with the button held down, because no
//! hand-built command can prove that the band on the screen is the band the hit-test answers.

mod common;

use std::path::{Path, PathBuf};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::path::AbsPath;
use zenman_core::store::config::{
    Bookmark, CustomAction, LayoutMode, PaneSlot, QuickLaunch, ZenConfig,
};

use zenman_ui::app::ZenApp;
use zenman_ui::panels::side_panel::SidePanelCommand;
use zenman_ui::state::{DrawerSection, DropSlot, RowKey, SidebarMode, panes_for};
use zenman_ui::theme::Tokens;

// --------------------------------------------------------------------------- the fixture

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// ```text
/// <dir>/bin/ql-xterm.sh   (the program a Quick Launch row names)
/// <dir>/alpha/            (two folders to bookmark)
/// <dir>/beta/
/// ```
fn tree(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    common::remove_tree(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("fixture directory");
    std::fs::create_dir_all(dir.join("alpha")).expect("fixture directory");
    std::fs::create_dir_all(dir.join("beta")).expect("fixture directory");
    let program = dir.join("bin").join("ql-xterm.sh");
    std::fs::write(&program, "#!/bin/sh\necho quick-launch\n").expect("fixture program");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("an exec bit");
    }
    dir
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::from_path(path.display().to_string().as_str())
        .unwrap_or_else(|e| panic!("{}: {}", path.display(), e))
}

/// A shell with **both** drawers docked and open over the fixture folder, so a test can grab a row
/// of either list without asking the frame to change shape.
fn app(tag: &str, dir: &Path) -> ZenApp {
    app_over(common::session(tag), dir)
}

/// …and the same shell over a session the caller built, which is how a test seeds the one shape the
/// engine has no writer for (a labelled bookmark — `common::session_with_config`).
fn app_over(session: zenman_core::session::Session, dir: &Path) -> ZenApp {
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(
        PaneSlot::Left,
        zenman_core::path::FsPath::from_abs(abs(dir)),
    );
    app.model.left_drawer.mode = SidebarMode::On;
    app.model.right_drawer.mode = SidebarMode::On;
    app
}

/// Seed one Quick Launch row through the engine's writer, which is the only thing that mints its id.
fn seed_quick(app: &mut ZenApp, name: &str, path: &str) {
    seed_quick_icon(app, name, path, "");
}

/// …and the same with the *stored* icon the row carries — the one field a bookmark has nowhere to
/// keep, which is why §13 says its name out loud when it drops one.
fn seed_quick_icon(app: &mut ZenApp, name: &str, path: &str, icon: &str) {
    app.session
        .add_quick_launch(QuickLaunch {
            id: String::new(),
            name: name.to_string(),
            path: path.to_string(),
            icon: icon.to_string(),
        })
        .unwrap_or_else(|e| panic!("seed {name}: {}", e.user_message()));
}

/// Seed one bookmark. The path is normalised by the engine, so the stored key is what
/// [`ZenApp::add_favourite_path`] decided, not what the test typed.
fn seed_bookmark(app: &mut ZenApp, path: &str) {
    app.session
        .add_favourite(path)
        .unwrap_or_else(|e| panic!("bookmark {path}: {}", e.user_message()));
}

/// Seed one custom action, addressed by the id the caller gave it (the engine mints one only when
/// the draft has none, and these tests want to know the id they are asserting on).
fn seed_action(app: &mut ZenApp, id: &str, name: &str) {
    app.session
        .action_create(CustomAction {
            id: id.to_string(),
            name: name.to_string(),
            icon: String::new(),
            command: "echo {file}".into(),
            role: "files".into(),
            patterns: String::new(),
            show_output: false,
        })
        .unwrap_or_else(|e| panic!("action {name}: {}", e.user_message()));
}

/// The stored Quick Launch names, in order.
fn quick_names(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .session
        .quick_launch()
        .into_iter()
        .map(|row| row.name)
        .collect()
}

/// The stored Quick Launch rows, ids and all — the conversion assertions read the *whole* row, since
/// the id the engine mints and the icon the row left behind are what they are about.
fn quick_rows(harness: &Harness<'static, ZenApp>) -> Vec<QuickLaunch> {
    harness.state().session.quick_launch()
}

/// The toast stack, oldest first — the words §13's refusals and its "icon was left behind" are.
fn toast_texts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|notice| notice.text.clone())
        .collect()
}

/// The stored bookmark paths, in order.
fn bookmark_paths(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .session
        .favourites()
        .into_iter()
        .map(|row| row.path)
        .collect()
}

/// The stored action names, in order.
fn action_names(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .session
        .custom_actions()
        .into_iter()
        .map(|row| row.name)
        .collect()
}

// --------------------------------------------------------------------------- the drawer harness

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

/// The one node of the drawer's band called exactly `label`.
fn row_rect(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Rect {
    let rects: Vec<_> = harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .filter(|rect| rect.max.x <= Tokens::dark().left_drawer_width)
        .collect();
    assert_eq!(
        rects.len(),
        1,
        "exactly one row of the left drawer is called {label:?}"
    );
    rects[0]
}

/// The grip's own rect — the node a screen reader (or a test) aims a drag from. It exists whether
/// or not the pointer is there, which is what makes it a starting point and *not* what makes it
/// visible: [`grip_is_painted`] is the half that reads the pixels.
fn grip_rect(harness: &Harness<'static, ZenApp>, label: &str) -> egui::Rect {
    harness.get_by_label(&format!("move {label}")).rect()
}

fn grip_nodes(harness: &Harness<'static, ZenApp>, label: &str) -> usize {
    harness
        .query_all_by_label(&format!("move {label}"))
        .map(|node| node.rect())
        .filter(|rect| rect.max.x <= Tokens::dark().left_drawer_width)
        .count()
}

/// The right drawer's rows live to the right of the left one, so they are found by the *other*
/// band — the two drawers are open at once in this fixture.
fn right_grip_nodes(harness: &Harness<'static, ZenApp>, label: &str) -> usize {
    let left = Tokens::dark().left_drawer_width;
    harness
        .query_all_by_label(&format!("move {label}"))
        .map(|node| node.rect())
        .filter(|rect| rect.min.x > left)
        .count()
}

fn right_row_rect(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Rect {
    let left = Tokens::dark().left_drawer_width;
    let rects: Vec<_> = harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .filter(|rect| rect.min.x > left)
        .collect();
    assert_eq!(
        rects.len(),
        1,
        "exactly one row of the right drawer is called {label:?}"
    );
    rects[0]
}

/// Drag a row's grip to `to`, and report nothing: the caller asserts on the list.
fn drag_grip(harness: &mut Harness<'static, ZenApp>, from_label: &str, to: egui::Pos2) {
    let from = grip_rect(harness, from_label).center();
    common::drag(harness, from, to, egui::Modifiers::default());
}

/// The point that means "the gap *below* this row": its lower half, which is [`DropSlot::After`] by
/// the half-the-rect rule.
fn below(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Pos2 {
    let rect = row_rect(harness, label);
    egui::pos2(rect.center().x, rect.max.y - 3.0)
}

/// …and the same for a row of the right drawer.
fn below_right(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Pos2 {
    let rect = right_row_rect(harness, label);
    egui::pos2(rect.center().x, rect.max.y - 3.0)
}

/// The point that means [`DropSlot::End`]: below the last row of the list, inside the drawer.
fn past_the_end(harness: &mut Harness<'static, ZenApp>, last: &str) -> egui::Pos2 {
    let rect = row_rect(harness, last);
    egui::pos2(rect.center().x, rect.max.y + 10.0)
}

/// Is the grip *painted* — the pixel half, which the a11y node cannot answer because the
/// interaction rect is allocated in every frame (the `edit` / `×` rule of `tests/quick_launch.rs`,
/// shared through `common::ink_in_at`).
///
/// The ground is the strip of the grip's own column between the glyph box and the icon box, which
/// nothing ever paints: the rect's top-left corner is *not* usable, because on a hovered row it is
/// outside the band's rounded corner and the probe would then count the hover fill as ink — 704
/// pixels of it, measured.
fn grip_is_painted(harness: &mut Harness<'static, ZenApp>, label: &str) -> Option<usize> {
    let rect = grip_rect(harness, label);
    let ground = egui::pos2(rect.max.x - 2.0, rect.center().y);
    common::render_or_skip(harness, "the row grip")
        .map(|image| common::ink_in_at(&image, rect, ground))
}

// ---------------------------------------------------------------------------- the grip itself

/// A draggable row's grip is *reserved* always and *revealed* on hover, in all three lists the user
/// owns. The a11y node is the reserved half (`move <name>`, so a drag has a start point a screen
/// reader can reach); the ink is the revealed half, and the only evidence that hover does anything.
#[test]
fn every_draggable_row_reserves_its_grip_and_reveals_it_on_hover() {
    let tag = "row-drag-grip";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_bookmark(&mut app, &dir.join("alpha").display().to_string());
    seed_action(&mut app, "a1", "Pack");
    let mut harness = drawer_harness(app);

    // Reserved: all three nodes exist with the pointer parked nowhere near them.
    assert_eq!(grip_nodes(&harness, "Quick A"), 1, "a quick row has a grip");
    assert_eq!(grip_nodes(&harness, "alpha"), 1, "a bookmark has a grip");
    assert_eq!(
        right_grip_nodes(&harness, "Pack"),
        1,
        "an action has a grip"
    );

    // …and painted nothing.
    let before = grip_is_painted(&mut harness, "Quick A");
    if let Some(ink) = before {
        assert!(
            ink <= common::GLYPH_INK_ABSENT_MAX,
            "the grip was painted before the pointer arrived: {ink} inked pixel(s)"
        );
    }

    let at = row_rect(&mut harness, "Quick A").center();
    common::hover_at(&mut harness, at);
    let after = grip_is_painted(&mut harness, "Quick A");
    if let (Some(before), Some(after)) = (before, after) {
        assert!(
            after >= common::GLYPH_INK_MIN,
            "the quick row's grip was not painted on hover: {after} inked pixel(s), {before} before it"
        );
    }

    // The bookmark row, the same proof in the section below: its grip is a reserved rect that
    // paints nothing until the pointer is on *its* line.
    let unhovered = grip_is_painted(&mut harness, "alpha");
    let at = row_rect(&mut harness, "alpha").center();
    common::hover_at(&mut harness, at);
    let hovered = grip_is_painted(&mut harness, "alpha");
    if let (Some(unhovered), Some(hovered)) = (unhovered, hovered) {
        assert!(
            unhovered <= common::GLYPH_INK_ABSENT_MAX,
            "the bookmark's grip painted {unhovered} pixel(s) with the pointer on another row"
        );
        assert!(
            hovered >= common::GLYPH_INK_MIN,
            "the bookmark's grip was not painted on hover: {hovered} inked pixel(s)"
        );
    }

    // The action row's grip is in the *right* drawer, whose band the left-drawer probe cannot
    // sample — the node is the reserved half, and the pointer-on-hover half is proven twice above.
    let at = right_row_rect(&mut harness, "Pack").center();
    common::hover_at(&mut harness, at);
    assert_eq!(
        right_grip_nodes(&harness, "Pack"),
        1,
        "the action row's `move` node survives the hover"
    );
    let ink = right_grip_ink(&mut harness, "Pack");
    if let Some(ink) = ink {
        assert!(
            ink >= common::GLYPH_INK_MIN,
            "the action row's grip was not painted on hover: {ink} inked pixel(s)"
        );
    }
}

/// The grip's ink in the right drawer, probed against its own column's background.
fn right_grip_ink(harness: &mut Harness<'static, ZenApp>, label: &str) -> Option<usize> {
    let left = Tokens::dark().left_drawer_width;
    let rect = harness
        .query_all_by_label(&format!("move {label}"))
        .map(|node| node.rect())
        .find(|rect| rect.min.x > left)
        .unwrap_or_else(|| panic!("no grip node for {label:?} in the right drawer"));
    let ground = egui::pos2(rect.max.x - 2.0, rect.center().y);
    common::render_or_skip(harness, "the action grip")
        .map(|image| common::ink_in_at(&image, rect, ground))
}

/// The two lists the platform owns have nothing to drag: no grip, and so no `move` node either —
/// a row a screen reader offers to move that the shell would refuse is worse than no offer.
#[test]
fn a_place_row_has_no_grip_and_no_move_node() {
    let tag = "row-drag-place";
    let dir = tree(tag);
    let app = app(tag, &dir);
    let mut harness = drawer_harness(app);

    // A real place row is drawn (Home is in every fixture), and it has no grip node.
    let home = row_rect(&mut harness, "Home");
    assert!(home.height() > 0.0, "Home is a row of the drawer");
    assert_eq!(
        grip_nodes(&harness, "Home"),
        0,
        "a place row publishes no `move` node"
    );
    // Its neighbour rows are the same story: the section is fixed, so none of them moves.
    for place in ["Root", "Downloads", "Documents", "Desktop"] {
        let nodes = harness.query_all_by_label(&format!("move {place}")).count();
        assert_eq!(nodes, 0, "the place {place:?} offers a grip");
    }
}

// ------------------------------------------------------------------------------ the drags

/// The end-to-end proof: grab `Quick A`'s grip, drop it on the gap below `Quick B`, and the
/// engine's list has swapped — then the same order comes back out of `config.json`.
#[test]
fn dragging_a_quick_row_onto_the_row_below_swaps_them_and_the_order_survives_a_reload() {
    let tag = "row-drag-quick";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    let config = app.session.paths().config.clone();
    let mut harness = drawer_harness(app);
    assert_eq!(quick_names(&harness), vec!["Quick A", "Quick B"]);

    let to = below(&mut harness, "Quick B");
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        quick_names(&harness),
        vec!["Quick B", "Quick A"],
        "the drop did not swap the two rows"
    );
    assert!(
        harness.state().row_drag.is_none(),
        "the shell still carries a row after the drop"
    );
    // The write is the file, not just the in-memory config: `ZenConfig::load` is what a later boot
    // reads, so this is the "survives a reopen" answer.
    let reloaded = ZenConfig::load(&config).expect("the config reloads");
    let names: Vec<String> = reloaded.quick_launch.into_iter().map(|r| r.name).collect();
    assert_eq!(names, vec!["Quick B", "Quick A"], "the order was not saved");
}

/// The same gesture on the bookmarks, verified against `favourites()` and against the config's
/// Go-parity `bookmarks` key — the list that has no id and is therefore addressed by its paths.
#[test]
fn dragging_a_bookmark_onto_the_row_below_swaps_the_bookmarks() {
    let tag = "row-drag-bookmark";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let config = app.session.paths().config.clone();
    let mut harness = drawer_harness(app);
    assert_eq!(bookmark_paths(&harness), vec![alpha.clone(), beta.clone()]);

    let to = below(&mut harness, "beta");
    drag_grip(&mut harness, "alpha", to);

    assert_eq!(
        bookmark_paths(&harness),
        vec![beta.clone(), alpha.clone()],
        "the drop did not swap the two bookmarks"
    );
    let reloaded = ZenConfig::load(&config).expect("the config reloads");
    let paths: Vec<String> = reloaded.bookmarks.into_iter().map(|b| b.path).collect();
    assert_eq!(paths, vec![beta, alpha], "the bookmark order was not saved");
}

/// …and on the right drawer's custom actions, which reorder by grip and nothing else (plan §13).
#[test]
fn dragging_an_action_onto_the_row_below_swaps_the_custom_actions() {
    let tag = "row-drag-action";
    let dir = tree(tag);
    let mut app = app(tag, &dir);
    seed_action(&mut app, "a1", "Pack");
    seed_action(&mut app, "a2", "Unpack");
    let mut harness = drawer_harness(app);
    assert_eq!(action_names(&harness), vec!["Pack", "Unpack"]);

    let grip = right_grip_center(&harness, "Pack");
    let to = below_right(&mut harness, "Unpack");
    common::drag(&mut harness, grip, to, egui::Modifiers::default());

    assert_eq!(
        action_names(&harness),
        vec!["Unpack", "Pack"],
        "the drop did not swap the two actions"
    );
}

/// The grip's rect in the *right* drawer, which the left-band helper would not find.
fn right_grip_center(harness: &Harness<'static, ZenApp>, label: &str) -> egui::Pos2 {
    let left = Tokens::dark().left_drawer_width;
    harness
        .query_all_by_label(&format!("move {label}"))
        .map(|node| node.rect())
        .find(|rect| rect.min.x > left)
        .unwrap_or_else(|| panic!("no grip node for {label:?} in the right drawer"))
        .center()
}

/// The +10 px of a drop that is obviously "past the last row". The whole contested band — the 20 px
/// a pointer used to have, and the 21-60 px it used to lose to the conversion — is the two tests
/// after this one.
#[test]
fn a_drop_past_the_last_row_moves_the_row_last() {
    let tag = "row-drag-end";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    seed_quick(&mut app, "Quick C", &program);
    let mut harness = drawer_harness(app);

    let to = past_the_end(&mut harness, "Quick C");
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        quick_names(&harness),
        vec!["Quick B", "Quick C", "Quick A"],
        "a drop below the tail did not move the row to the end"
    );
}

/// A release **25 px** under the tail of the Quick Launch list is still inside that list's reach,
/// and the row that answers is reordered — nothing is copied into BOOKMARKS, and nothing is said
/// about a move the user never asked for.
///
/// The boundary is re-derived from the rects the frame drew, not typed in: `section_band` starts the
/// conversion where the other section's *rows* start (its header's bottom edge), and
/// `RowSlots::end_reach` stops `End` on that same line. With the drawer's tokens the two are 5
/// (`drawer_row_gap`) + 15 (`drawer_section_top`) + 23 (`section_height`) = **43 px** apart, which is
/// inside the 60 px (`DROP_END_REACH` × 40) ceiling — so 25 px is `End` and 44 px is the conversion,
/// and the old geometry answered everything past 20 px as a conversion.
#[test]
fn a_drop_well_past_the_tail_still_ends_the_list_it_left() {
    let tag = "row-drag-end-band";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    seed_quick(&mut app, "Quick C", &program);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);

    let tail = row_rect(&mut harness, "Quick C");
    let header = section_header(&mut harness, "BOOKMARKS");
    let boundary = header.max.y - tail.max.y;
    assert_eq!(
        boundary, 43.0,
        "the reach under a list that has another section below it is 5 + 15 + 23 px, not the 60 px \
         the ceiling allows: {boundary}"
    );
    let reach = harness.state().tokens.row_height * 1.5;
    assert!(
        boundary < reach,
        "the test is only about the contested band if the ceiling reaches past it: {boundary} vs {reach}"
    );

    let to = egui::pos2(tail.center().x, tail.max.y + 25.0);
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        quick_names(&harness),
        vec!["Quick B", "Quick C", "Quick A"],
        "a release 25 px under the tail did not reach the end of its own list"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha, beta],
        "a release inside the tail's own reach converted a launcher into a bookmark"
    );
    let toasts = toast_texts(&harness);
    assert!(
        !toasts.iter().any(|text| text.contains("Bookmarks")),
        "a reorder announced itself as a conversion: {toasts:?}"
    );
}

/// …and one point past that line, which *is* the conversion: the first pixel of the other list's
/// band, where its rows begin, and the launcher becomes a bookmark (with the §13 sentence to say so).
#[test]
fn a_drop_one_point_past_the_end_limit_converts() {
    let tag = "row-drag-convert-band";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    seed_quick(&mut app, "Quick C", &program);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);

    let tail = row_rect(&mut harness, "Quick C");
    let header = section_header(&mut harness, "BOOKMARKS");
    let boundary = header.max.y - tail.max.y;
    // One point under the line `End` stops on — the first pixel the conversion owns.
    let to = egui::pos2(header.center().x, header.max.y + 1.0);
    assert!(
        to.y - tail.max.y > boundary,
        "the aim has to be past the reach, which is what the test above pins: {boundary}"
    );
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        quick_names(&harness),
        vec!["Quick B", "Quick C"],
        "a release inside the other list's band left the launcher in its own list"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha, beta, program],
        "a release inside the other list's band did not bookmark the launcher's path"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text == "moved to Bookmarks"),
        "the conversion did not say where the row went: {:?}",
        toast_texts(&harness)
    );
}

/// A release the row list does not answer is a cancelled drag: nothing is reordered, and the shell
/// lets go of the row (the frame that could not name a gap must not leave a muted row and a drop
/// bar on screen). The pointer comes up over the *pane*, which is not the drawer's column at all.
#[test]
fn a_release_outside_the_row_list_cancels_the_drag() {
    let tag = "row-drag-cancel";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    let mut harness = drawer_harness(app);

    let from = grip_rect(&harness, "Quick A").center();
    let wide = egui::pos2(Tokens::dark().left_drawer_width + 200.0, from.y);
    // Press and drag out of the drawer, but do not release yet: the shell must be carrying the row.
    common::push_button(&mut harness, from, true, egui::Modifiers::default());
    for t in [0.25_f32, 0.5, 0.75, 1.0] {
        common::move_to(&mut harness, from.lerp(wide, t));
    }
    assert!(
        harness.state().row_drag.is_some(),
        "the grip never started a drag at all"
    );

    common::push_button(&mut harness, wide, false, egui::Modifiers::default());
    common::settle(&mut harness);

    assert!(
        harness.state().row_drag.is_none(),
        "a release outside the drawer left the shell carrying a row"
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A", "Quick B"],
        "a cancelled drag reordered the list anyway"
    );
}

/// A click on the grip does not launch, navigate, or fold: the grip owns its corner of the row,
/// which is the deal the row body makes for keeping plain `Sense::click()`. Every one of those three
/// is asserted, because the first draft of this test asserted only "no drag started", which a grip
/// that launched the row would have passed.
#[test]
fn a_click_on_the_grip_answers_nothing() {
    let tag = "row-drag-click";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let (session, env) = common::session_with_launcher(tag);
    let mut app = app_over(session, &dir);
    seed_quick(&mut app, "Quick A", &program);
    let mut harness = drawer_harness(app);
    let shown_before = harness.state().model.panes[&PaneSlot::Left]
        .active_tab()
        .map(|tab| tab.path.clone());
    let fold_before = harness.state().model.left_sections;

    let at = grip_rect(&harness, "Quick A").center();
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        harness.run();
    }
    assert!(
        harness.state().row_drag.is_none(),
        "a press that never moved started a drag"
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A"],
        "the list changed shape from a click on the handle"
    );
    assert!(
        env.execs().is_empty(),
        "the grip ran the program its row was holding: {:?}",
        env.execs()
    );
    assert!(
        env.opened().is_empty(),
        "the grip handed the row's path to the desktop: {:?}",
        env.opened()
    );
    assert_eq!(
        harness.state().model.panes[&PaneSlot::Left]
            .active_tab()
            .map(|tab| tab.path.clone()),
        shown_before,
        "the grip moved the pane to the row's path"
    );
    assert_eq!(
        harness.state().model.left_sections,
        fold_before,
        "a press on a row folded or unfolded a section on the way past it"
    );
}

// --------------------------------------------------------------------- the drop, as arithmetic

/// The splice, without a mouse: `BeginRowDrag` then `MoveRow` through the shell's own seam, the way
/// `tests/tab_groups.rs:740` drives the strip's drag. This is where the before/after/end arithmetic
/// and the "a row that left the list" refusal belong.
#[test]
fn a_drop_applied_by_command_moves_the_row_it_named() {
    let tag = "row-drag-command";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    seed_quick(&mut app, "Quick C", &program);
    let mut harness = drawer_harness(app);
    let ids: Vec<String> = harness
        .state()
        .session
        .quick_launch()
        .into_iter()
        .map(|row| row.id)
        .collect();
    let key = |id: &str| RowKey::Quick(id.to_string());

    // `Before(B)` from A is "put it back": the list does not move, and nothing is written.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(key(&ids[0])));
    assert_eq!(
        harness.state().row_drag,
        Some(zenman_ui::app::RowDrag { key: key(&ids[0]) }),
        "BeginRowDrag left nothing in flight"
    );
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: key(&ids[0]),
            target: DropSlot::Before(key(&ids[0])),
        });
    assert!(
        harness.state().row_drag.is_none(),
        "the drop left the drag in flight, so the next one would move this row too"
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A", "Quick B", "Quick C"],
        "a row dropped beside itself moved anyway"
    );

    // C in front of A: the whole list is rewritten, in the order the gesture described.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(key(&ids[2])));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: key(&ids[2]),
            target: DropSlot::Before(key(&ids[0])),
        });
    assert_eq!(
        quick_names(&harness),
        vec!["Quick C", "Quick A", "Quick B"],
        "`Before` did not put the row in front of the neighbour it named"
    );

    // B to the end, by `End` — and the ids travel with their rows, which is what makes a second
    // drop addressed to the same id mean the same row.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(key(&ids[1])));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: key(&ids[1]),
            target: DropSlot::End,
        });
    assert_eq!(
        quick_names(&harness),
        vec!["Quick C", "Quick A", "Quick B"],
        "`End` did not move the row to the tail it was already at"
    );
    // And A behind the row it now sits in front of: `After(C)` from `[C, A, B]` is a real move,
    // and the neighbour's index is taken *after* the moved row was lifted out — which is the one
    // off-by-one this splice can get wrong.
    // A behind B — the row it now sits *in front of*, so the move is real and the neighbour's
    // index has to be taken after the moved row was lifted out (the one off-by-one this splice
    // can get wrong: `[C, A, B]` with A lifted is `[C, B]`, and B's index in *that* list is 1).
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(key(&ids[0])));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: key(&ids[0]),
            target: DropSlot::After(key(&ids[1])),
        });
    assert_eq!(
        quick_names(&harness),
        vec!["Quick C", "Quick B", "Quick A"],
        "`After` did not put the row behind the neighbour it named"
    );
    // …and the same command with the *neighbour* gone: the drop has no subject, so the list keeps
    // what it had instead of guessing a place for a row nobody is pointing at.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(key(&ids[1])));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: key(&ids[1]),
            target: DropSlot::Before(RowKey::Quick("e6f7c823c3f57bb9".into())),
        });
    assert_eq!(
        quick_names(&harness),
        vec!["Quick C", "Quick B", "Quick A"],
        "a drop onto an id that is not in the list rewrote the order"
    );
}

/// A row that has left the list cannot be dropped: the bar was drawn from a frame that still had
/// it, and inventing an order for a row the user is no longer holding is worse than doing nothing.
/// The gesture is played in the order the frame can produce it — grip down, row removed, release —
/// so the drop is addressed to a row that was in flight when it disappeared.
#[test]
fn a_drop_of_a_row_that_is_gone_writes_nothing() {
    let tag = "row-drag-gone";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    let mut harness = drawer_harness(app);
    let ids: Vec<String> = harness
        .state()
        .session
        .quick_launch()
        .into_iter()
        .map(|row| row.id)
        .collect();

    // The grip is picked up first, and *then* the row is taken out from under it: that is the race,
    // not a row that was never held. The drawer stays live under a held grip — the `×` of any row
    // answers a click at any time, and plan §12's release is read from the raw pointer, so the drop
    // can arrive for a row that no longer exists.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::BeginRowDrag(RowKey::Quick(
            ids[0].clone(),
        )));
    assert_eq!(
        harness.state().row_drag,
        Some(zenman_ui::app::RowDrag {
            key: RowKey::Quick(ids[0].clone())
        }),
        "the grip was never picked up, so this would not be testing a race"
    );
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::RemoveQuickLaunch(ids[0].clone()));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::MoveRow {
            moved: RowKey::Quick(ids[0].clone()),
            target: DropSlot::After(RowKey::Quick(ids[1].clone())),
        });

    assert_eq!(
        quick_names(&harness),
        vec!["Quick B"],
        "the drop of a removed row resurrected it or shuffled the survivor"
    );
}

/// A pointer that comes down on *another* list's row is not a gap in the dragged row's list, so the
/// §13 turned this into "the other *user* list converts, a fixed list does not", so the proof that
/// a pointer into a list nobody owns moves nothing now points at PLACES and MOUNTED DRIVES — the two
/// sections that draw no grip and record no band. Dropping a Quick Launch row on a *bookmark* is a
/// conversion and has its own tests below.
#[test]
fn a_drop_onto_a_fixed_list_moves_nothing() {
    let tag = "row-drag-cross";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_quick(&mut app, "Quick B", &program);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);
    assert_eq!(quick_names(&harness), vec!["Quick A", "Quick B"]);

    // PLACES: the section *above* the quick rows, so no reading of the pointer — not a gap, not a
    // band, not the end of a list — can make it a target.
    let home = row_rect(&mut harness, "Home").center();
    drag_grip(&mut harness, "Quick A", home);
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A", "Quick B"],
        "a quick row dropped on a place converted, reordered or vanished"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha.clone(), beta.clone()],
        "a quick row dropped on a place bookmarked something"
    );
    assert!(
        harness.state().row_drag.is_none(),
        "the refused drop left the shell carrying a row"
    );

    // MOUNTED DRIVES: the section *below* everything the user owns, and far enough below the quick
    // tail (the two bookmark rows stand between them) that what the frame refuses here is the fixed
    // list, not the `End` rule the next test above depends on.
    let drives = row_rect(&mut harness, "MOUNTED DRIVES").center();
    drag_grip(&mut harness, "Quick A", drives);
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A", "Quick B"],
        "a quick row dropped on the mount table reached the end of its own list, or joined a fixed one"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha, beta],
        "a quick row dropped on the mount table bookmarked something"
    );
}

/// The grip is a *handle*, not a second copy of the row's click: the row body still runs the
/// program, and the frame that started a drag did not also launch anything.
#[test]
fn a_drag_does_not_launch_the_row_it_moved() {
    let tag = "row-drag-no-launch";
    let dir = tree(tag);
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (session, env) = common::session_with_launcher(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(
        PaneSlot::Left,
        zenman_core::path::FsPath::from_abs(abs(&dir)),
    );
    app.model.left_drawer.mode = SidebarMode::On;
    seed_quick(&mut app, "Quick A", &path);
    seed_quick(&mut app, "Quick B", &path);
    let mut harness = drawer_harness(app);

    let to = below(&mut harness, "Quick B");
    drag_grip(&mut harness, "Quick A", to);

    assert!(
        env.execs().is_empty(),
        "the drag launched the program it was carrying: {:?}",
        env.execs()
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick B", "Quick A"],
        "and the drag that did not launch also did not move"
    );
}

// --------------------------------------------------------------- the cross-list conversion (§13)

/// The rect a section's header took — the top of the band that is *outlined*, and the line the
/// band that *answers* begins on. `section_band` in the panel draws the standing hint from the
/// header's top and hit-tests from its bottom, so this rect is where a reader of the geometry
/// starts: `header.max.y` is the first row of pixels a conversion may claim.
fn section_header(harness: &mut Harness<'static, ZenApp>, title: &str) -> egui::Rect {
    row_rect(harness, title)
}

/// A point that can only be answered by §13's conversion in a section the user cannot see any rows
/// of: the **folded** section's hit band, which is the 5 px between its header and the next thing in
/// the drawer (`hit_top`, in `section_band`). Two points under the header's bottom edge is the
/// middle of it. The header itself is deliberately *not* a conversion point — the fold owns those
/// pixels, and the list above needs them for its `End`.
fn folded_band(harness: &mut Harness<'static, ZenApp>, title: &str) -> egui::Pos2 {
    let header = section_header(harness, title);
    egui::pos2(header.center().x, header.max.y + 2.0)
}

/// §13's first direction, end to end: grab a bookmark's grip, let go inside QUICK LAUNCH, and the
/// row is a launcher — same path, a name to draw, and the bookmark gone.
///
/// The destination section is **folded** on purpose: a drop into a list the user cannot see is how
/// you tidy a row away, and the toast would be a lie if the row stayed hidden (§13 unfolds it, the
/// way the `+` and Save already do).
#[test]
fn dragging_a_bookmark_onto_quick_launch_makes_it_a_launcher() {
    let tag = "row-drag-convert-launch";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    app.model.left_sections.quick_launch = true;
    let config = app.session.paths().config.clone();
    let mut harness = drawer_harness(app);
    assert!(
        harness.state().model.left_sections.quick_launch,
        "the fixture starts with the destination folded away"
    );

    let to = folded_band(&mut harness, "QUICK LAUNCH");
    drag_grip(&mut harness, "beta", to);

    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha],
        "the bookmark did not leave the list"
    );
    let rows = quick_rows(&harness);
    assert_eq!(rows.len(), 1, "the launcher did not arrive");
    assert_eq!(
        rows[0].name, "beta",
        "the row is named for the folder it points at"
    );
    assert_eq!(rows[0].path, beta, "the path travelled unchanged");
    assert!(rows[0].icon.is_empty(), "a bookmark has no icon to carry");
    assert!(!rows[0].id.is_empty(), "the engine minted the row's id");
    assert!(
        !harness.state().model.left_sections.quick_launch,
        "the conversion left the destination folded, so the row it just made is invisible"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text == "moved to Quick Launch"),
        "the conversion did not name the destination: {:?}",
        toast_texts(&harness)
    );
    // The write is the file, not just the in-memory config: a bookmark removed and a launcher added
    // are two writes, and a half-written pair is the defect worth catching.
    let reloaded = ZenConfig::load(&config).expect("the config reloads");
    assert_eq!(reloaded.quick_launch.len(), 1, "the launcher was not saved");
    assert_eq!(
        reloaded.bookmarks.len(),
        1,
        "the bookmark was not removed for good"
    );
    assert!(
        harness.state().row_drag.is_none(),
        "the conversion left the shell carrying a row"
    );
}

/// §13's other direction: the launcher's path becomes a bookmark of its own. The row points at the
/// fixture *program*, which is the interesting case — a bookmark of a file is still a bookmark, and
/// the path the config gains has to be the launcher's, not a directory the shell invented.
#[test]
fn dragging_a_quick_row_onto_bookmarks_makes_it_a_bookmark() {
    let tag = "row-drag-convert-bookmark";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_bookmark(&mut app, &alpha);
    app.model.left_sections.bookmarks = true;
    let config = app.session.paths().config.clone();
    let mut harness = drawer_harness(app);
    assert!(
        harness.state().model.left_sections.bookmarks,
        "the fixture starts with the destination folded away"
    );

    let to = folded_band(&mut harness, "BOOKMARKS");
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha.clone(), program.clone()],
        "the bookmark the launcher became is not the launcher's own path"
    );
    assert!(quick_rows(&harness).is_empty(), "the launcher row stayed");
    assert!(
        !harness.state().model.left_sections.bookmarks,
        "the conversion left the destination folded, so the bookmark it just made is invisible"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text == "moved to Bookmarks"),
        "a row with no icon to lose was told about an icon it never had: {:?}",
        toast_texts(&harness)
    );
    let reloaded = ZenConfig::load(&config).expect("the config reloads");
    let paths: Vec<String> = reloaded.bookmarks.into_iter().map(|b| b.path).collect();
    assert_eq!(
        paths,
        vec![alpha.clone(), program.clone()],
        "the bookmark was not saved"
    );
    assert!(reloaded.quick_launch.is_empty(), "the row was not removed");
}

/// The one refusal §13 spells out: a path that is *already* a bookmark. `add_favourite` dedupes, so
/// the destination would gain nothing while the source's removal took the user's launcher away for
/// free — the whole conversion is refused instead, both lists exactly as they were.
#[test]
fn a_quick_row_of_an_already_bookmarked_path_refuses_and_stays() {
    let tag = "row-drag-convert-dupe";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let mut app = app(tag, &dir);
    seed_bookmark(&mut app, &alpha);
    seed_quick(&mut app, "Quick A", &alpha);
    let config = app.session.paths().config.clone();
    let mut harness = drawer_harness(app);

    // The *row* of the other list is the aim §13 means: the destination's header belongs to the
    // fold, and to the `End` rule of the list above it (`section_band`).
    let to = row_rect(&mut harness, "alpha").center();
    drag_grip(&mut harness, "Quick A", to);

    assert_eq!(
        quick_names(&harness),
        vec!["Quick A"],
        "the refused conversion removed the launcher anyway"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha],
        "the refused conversion wrote a second bookmark of the same path"
    );
    assert_eq!(
        toast_texts(&harness).last().map(String::as_str),
        Some("not moved — that path is already bookmarked"),
        "the refusal is the sentence the user needs, not a generic error"
    );
    assert!(
        harness.state().row_drag.is_none(),
        "the refused conversion left the shell carrying a row"
    );
    // The refusal wrote nothing, which for a config the writers save on every success is a claim
    // about the file: the launcher is still the only row that reaches this path.
    let reloaded = ZenConfig::load(&config).expect("the config reloads");
    assert_eq!(
        reloaded.quick_launch.len(),
        1,
        "the refusal saved a removal"
    );
    assert_eq!(reloaded.bookmarks.len(), 1, "the refusal saved a bookmark");
}

/// The grip is a handle for *one* list's reorder and for the pair's conversion, and nothing else: a
/// custom action dropped into the left drawer — which is on screen at the same time as the right one
/// in this fixture, and carries the same `row_drag` state — changes nothing. The left drawer draws
/// no target for it (`RowKey::section()` is `None` for an action), so the frame never emits the
/// command the shell would refuse. The second half of the test walks the same door from the other
/// side: a bookmark dropped on the *action* list, which records no bands at all.
#[test]
fn an_action_row_dropped_into_the_left_drawer_moves_nothing() {
    let tag = "row-drag-convert-action";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_bookmark(&mut app, &alpha);
    seed_action(&mut app, "a1", "Pack");
    let mut harness = drawer_harness(app);

    let grip = right_grip_center(&harness, "Pack");
    let to = row_rect(&mut harness, "Quick A").center();
    common::drag(&mut harness, grip, to, egui::Modifiers::default());

    assert_eq!(action_names(&harness), vec!["Pack"], "the action changed");
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A"],
        "an action dropped into the left drawer became a launcher"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha.clone()],
        "an action dropped into the left drawer bookmarked something"
    );
    assert!(
        harness.state().row_drag.is_none(),
        "the leak left the shell carrying a row"
    );

    // …and the same door from the other side: a bookmark dragged *into the right drawer*, over a
    // row of the action list, converts into nothing. The two drawers share one `row_drag` state and
    // can both be on screen, so the refusal has to hold in whichever drawer the release happens.
    let grip = grip_rect(&harness, "alpha").center();
    let to = right_row_rect(&mut harness, "Pack").center();
    common::drag(&mut harness, grip, to, egui::Modifiers::default());

    assert_eq!(
        action_names(&harness),
        vec!["Pack"],
        "a bookmark dropped on the custom-actions list joined it or reordered it"
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A"],
        "a bookmark dropped on the custom-actions list became a launcher"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha],
        "a bookmark dropped outside its own drawer left the list"
    );
}

/// The priority the hit-test is ordered by: a pointer over a row of the dragged row's *own* list is a
/// gap, whatever else the same pixel sits inside. Both user lists are on screen here, so the
/// conversion was reachable from the gesture — and a row of the bookmarks list is also, geometrically,
/// inside the bookmarks band the conversion would have used.
#[test]
fn a_drop_on_a_row_of_its_own_list_reorders_rather_than_converts() {
    let tag = "row-drag-convert-priority";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &program);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);

    let to = below(&mut harness, "beta");
    drag_grip(&mut harness, "alpha", to);

    assert_eq!(
        bookmark_paths(&harness),
        vec![beta, alpha],
        "the drop did not reorder the bookmarks it was pointed between"
    );
    assert_eq!(
        quick_names(&harness),
        vec!["Quick A"],
        "a reorder inside the bookmarks list converted a row into the other one"
    );
}

// ---------------------------------------------------------------- the conversion, as arithmetic

/// The two directions through the shell's own seam, where the *order of the writes* is what is being
/// pinned: destination first, source second, and the destination's name taken from the bookmark's
/// own label when it has one.
#[test]
fn a_conversion_applied_by_command_writes_the_destination_before_clearing_the_source() {
    let tag = "row-drag-convert-command";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);

    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Bookmark(beta.clone()),
            into: DrawerSection::QuickLaunch,
        });

    assert_eq!(
        quick_names(&harness),
        vec!["beta"],
        "ConvertRow did not append the launcher it was asked to make"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha.clone()],
        "ConvertRow left the bookmark of the row it copied"
    );
    assert_eq!(
        toast_texts(&harness).last().map(String::as_str),
        Some("moved to Quick Launch"),
        "the destination was not named"
    );
    // And the way back, which is the direction with something to lose: the row keeps its path and
    // the fold is undone on the way in, exactly like the drag's.
    let back = SidePanelCommand::ConvertRow {
        from: RowKey::Quick(quick_rows(&harness)[0].id.clone()),
        into: DrawerSection::Bookmarks,
    };
    harness.state_mut().run_side_panel_command(back);
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha, beta],
        "the row did not come back to the list it left"
    );
    assert!(
        quick_rows(&harness).is_empty(),
        "the launcher survived its own move"
    );
    assert_eq!(
        toast_texts(&harness).last().map(String::as_str),
        Some("moved to Bookmarks"),
        "a plain row gets the plain sentence"
    );
}

/// The one lossy direction says so. A stored icon is a glyph the user picked, `Bookmark` has no
/// field for it, and a conversion that quietly threw it away would teach the user that icons are
/// free. The row without one gets the plain wording, because a warning about a thing the row never
/// had is noise.
#[test]
fn a_conversion_out_of_quick_launch_says_what_it_left_behind() {
    let tag = "row-drag-convert-icon";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick_icon(&mut app, "With Icon", &alpha, "step13-never-there.svg");
    seed_quick(&mut app, "Plain", &beta);
    let mut harness = drawer_harness(app);
    let ids: Vec<String> = quick_rows(&harness).into_iter().map(|row| row.id).collect();

    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Quick(ids[0].clone()),
            into: DrawerSection::Bookmarks,
        });
    assert_eq!(
        toast_texts(&harness).last().map(String::as_str),
        Some("moved to Bookmarks — its icon was left behind"),
        "the row that lost its glyph did not hear about it"
    );

    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Quick(ids[1].clone()),
            into: DrawerSection::Bookmarks,
        });
    let toasts = toast_texts(&harness);
    assert_eq!(
        toasts.last().map(String::as_str),
        Some("moved to Bookmarks"),
        "a row with no icon was told about one it never had: {toasts:?}"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha, beta],
        "neither conversion bookmarked the path it was handed"
    );
    assert!(quick_rows(&harness).is_empty(), "a row stayed behind");
}

/// A row that left the list between the frame that drew the grip and the release that answered it
/// (the drawer is live under every gesture, and the `×` answers a click) is said, not guessed at:
/// the conversion has no subject, and nothing is written to either list — in **both** directions,
/// because `remove_favourite` answers `Ok` for a path it does not hold, so the disappearance of a
/// bookmark is invisible to the write that follows it.
#[test]
fn a_conversion_of_a_row_that_is_gone_says_so() {
    let tag = "row-drag-convert-gone";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    seed_quick(&mut app, "Quick A", &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);
    let id = quick_rows(&harness)[0].id.clone();
    let bookmark = bookmark_paths(&harness)[0].clone();
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::RemoveQuickLaunch(id.clone()));
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::RemoveFavourite(bookmark.clone()));

    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Quick(id.clone()),
            into: DrawerSection::Bookmarks,
        });
    assert!(
        bookmark_paths(&harness).is_empty(),
        "a conversion of a row that is gone bookmarked its path anyway"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text.contains("quick launch: no row")),
        "the refusal was swallowed: {:?}",
        toast_texts(&harness)
    );

    // The other way: the bookmark is gone, and no launcher may be minted for it — the engine would
    // answer the removal with `Ok`, so this is the only lane that can notice.
    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Bookmark(bookmark),
            into: DrawerSection::QuickLaunch,
        });
    assert!(
        quick_rows(&harness).is_empty(),
        "a conversion of a removed bookmark minted a launcher for it"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text.starts_with("bookmarks: no row")),
        "the second refusal was swallowed: {:?}",
        toast_texts(&harness)
    );
}

/// The name a bookmark's launcher inherits: the bookmark's own label when the user gave it one —
/// which only a hand-edited `config.json` or a future rename can do, so the fixture arrives through
/// the read door like any other edited config — and Go's derivation from the path when it has none.
#[test]
fn a_labelled_bookmark_keeps_its_label_and_an_unnamed_one_takes_the_folder_name() {
    let tag = "row-drag-convert-label";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let config = ZenConfig {
        bookmarks: vec![
            Bookmark {
                path: alpha.clone(),
                label: Some("Work".to_string()),
                added_at: None,
            },
            Bookmark {
                path: beta.clone(),
                label: None,
                added_at: None,
            },
        ],
        ..ZenConfig::default()
    };
    let session = common::session_with_config(tag, &config);
    let app = app_over(session, &dir);
    // The row the drawer draws is the labelled one, which is the whole point: the name the launcher
    // gets is the name the user has been reading on the row.
    let mut harness = drawer_harness(app);
    assert_eq!(
        bookmark_paths(&harness),
        vec![alpha.clone(), beta.clone()],
        "the seeded config reached the drawer"
    );
    // The label is what the row *shows*, which is the promise the conversion keeps.
    assert_eq!(
        harness.query_all_by_label("Work").count(),
        1,
        "the labelled bookmark is drawn under its label"
    );

    for path in [alpha.clone(), beta.clone()] {
        harness
            .state_mut()
            .run_side_panel_command(SidePanelCommand::ConvertRow {
                from: RowKey::Bookmark(path),
                into: DrawerSection::QuickLaunch,
            });
    }
    let rows = quick_rows(&harness);
    let named: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.name.clone(), row.path.clone()))
        .collect();
    assert_eq!(
        named,
        vec![("Work".to_string(), alpha), ("beta".to_string(), beta),],
        "a labelled bookmark lost its label, or an unlabelled one made one up"
    );
    assert!(
        bookmark_paths(&harness).is_empty(),
        "both conversions left their bookmarks behind"
    );
}

/// The one spelling `remove_favourite` cannot match, and the one place it matters. A bookmark the Go
/// migration (or a hand-edit) wrote as `/x/` is stored **un-normalised**, while the removal builds
/// its key by normalising what it was handed — `/x` is not `/x/`, so the retain matches nothing and
/// answers `Ok` anyway. `Ok` therefore cannot be the evidence that "the bookmark left": by the time
/// the removal runs, the launcher has been written, and a row the user is now looking at twice owes
/// them a sentence that says so.
#[test]
fn a_bookmark_the_engine_cannot_match_is_said_to_have_stayed() {
    let tag = "row-drag-convert-unnormalised";
    let dir = tree(tag);
    let alpha = dir.join("alpha").display().to_string();
    let stored = format!("{alpha}/");
    let config = ZenConfig {
        bookmarks: vec![Bookmark {
            path: stored.clone(),
            label: None,
            added_at: None,
        }],
        ..ZenConfig::default()
    };
    let session = common::session_with_config(tag, &config);
    let app = app_over(session, &dir);
    let mut harness = drawer_harness(app);
    assert_eq!(
        bookmark_paths(&harness),
        vec![stored.clone()],
        "the un-normalised spelling reached the drawer, which is the whole fixture"
    );

    harness
        .state_mut()
        .run_side_panel_command(SidePanelCommand::ConvertRow {
            from: RowKey::Bookmark(stored.clone()),
            into: DrawerSection::QuickLaunch,
        });

    let rows = quick_rows(&harness);
    assert_eq!(rows.len(), 1, "the launcher did not arrive: {rows:?}");
    assert_eq!(
        rows[0].path, stored,
        "the launcher is not the row the user was holding"
    );
    assert_eq!(
        bookmark_paths(&harness),
        vec![stored.clone()],
        "the bookmark the engine could not match went missing instead of being reported"
    );
    let toasts = toast_texts(&harness);
    assert!(
        toasts
            .iter()
            .any(|text| text.starts_with("moved to Quick Launch — but the bookmark stayed")),
        "the half-done pair was announced as a clean move: {toasts:?}"
    );
    assert!(
        !toasts.iter().any(|text| text == "moved to Quick Launch"),
        "the plain-success sentence was posted as well: {toasts:?}"
    );
}

// ------------------------------------------------------------------- the target, on the pixels

/// How many points of one scanline across a band are the theme's **opaque** accent (`strong`) and
/// how many are merely tinted with it (`tinted`).
///
/// One number separates the three states the drawer can be in, because the palette is cold grey:
/// the panel's blue leads its red by ~8 points, the hint's accent-at-30 % leads by ~52, and the
/// accent itself leads by ~154 — so 100 is "the aimed outline" and 20 is "some accent at all",
/// with nothing in the drawer in between to confuse the two.
fn outline_line(image: &image::RgbaImage, band: egui::Rect, y: f32) -> (usize, usize) {
    let mut strong = 0;
    let mut tinted = 0;
    // Four points in from each edge: the outline's rounded corners turn there, and a probe that
    // counted them would be measuring the radius rather than the line.
    for x in (band.min.x.ceil() as u32 + 4)..(band.max.x.floor() as u32 - 4) {
        let lead = blue_lead(image, x as f32, y);
        if lead > 100 {
            strong += 1;
        }
        if lead > 20 {
            tinted += 1;
        }
    }
    (strong, tinted)
}

/// How many pixels of a rect are the opaque accent. The reorder's drop bar is the only other thing
/// the left drawer paints in that colour, so a count of zero is the proof that no bar was drawn.
fn accent_pixels(image: &image::RgbaImage, rect: egui::Rect) -> usize {
    (rect.min.y.ceil() as u32..rect.max.y.floor() as u32)
        .flat_map(|y| (rect.min.x.ceil() as u32..rect.max.x.floor() as u32).map(move |x| (x, y)))
        .filter(|(x, y)| blue_lead(image, *x as f32, *y as f32) > 100)
        .count()
}

/// How far a pixel's blue channel leads its red one, in the units `outline_line`'s two thresholds
/// are written in.
fn blue_lead(image: &image::RgbaImage, x: f32, y: f32) -> i32 {
    let p = common::pixel(image, x + 0.5, y);
    i32::from(p[2]) - i32::from(p[0])
}

/// The affordance §13 owes the user before the drop: while a row that *can* change lists is in the
/// air, the list that would take it is outlined — tinted for the whole drag, and wearing the same
/// accent outline a file drop puts on its target once the pointer is over it.
///
/// The accessibility tree cannot answer any of this: the outline is paint, and paint is what the user
/// aims at. Nor can a test that only asserts the conversion — the whole point of the hint is the
/// frame *before* the release. So this holds the button down (the `26-row-drag` driver's trick:
/// `Harness::render()` paints the frame the last one produced and runs none of its own) and reads
/// the pixels of both states.
#[test]
fn the_candidate_section_is_outlined_while_the_row_is_in_the_air() {
    let tag = "row-drag-convert-target";
    let dir = tree(tag);
    let program = dir
        .join("bin")
        .join("ql-xterm.sh")
        .to_string_lossy()
        .into_owned();
    let alpha = dir.join("alpha").display().to_string();
    let beta = dir.join("beta").display().to_string();
    let mut app = app(tag, &dir);
    // A Quick Launch row that is *not* empty: the band has to be proven to reach past its last row,
    // which a section of nothing but a header cannot show.
    seed_quick(&mut app, "Quick A", &program);
    seed_bookmark(&mut app, &alpha);
    seed_bookmark(&mut app, &beta);
    let mut harness = drawer_harness(app);
    let gap = harness.state().tokens.drawer_row_gap;
    let header = section_header(&mut harness, "QUICK LAUNCH");
    let quick_row = row_rect(&mut harness, "Quick A");
    let bookmarks_header = section_header(&mut harness, "BOOKMARKS");
    let last_bookmark = row_rect(&mut harness, "beta");
    let grip = grip_rect(&harness, "beta").center();

    common::push_button(&mut harness, grip, true, egui::Modifiers::default());
    // Aimed at the other list's *row*, which is the pixel a conversion answers on: the outline is
    // measured on the header's top edge, which is where the *paint* rect starts and the hit rect
    // does not (`section_band`) — the aimed state has to be provable on the painted band.
    for t in [0.25_f32, 0.5, 0.75, 1.0] {
        common::move_to(&mut harness, grip.lerp(quick_row.center(), t));
    }
    assert!(
        harness.state().row_drag.is_some(),
        "the frame about to be painted is not carrying a row"
    );
    let Some(image) = common::render_or_skip(&mut harness, "the conversion target") else {
        return;
    };

    let top = outline_line(&image, header, header.min.y);
    // The stroke is painted *inside* the band, whose bottom is one row-gap under the last row.
    let bottom = outline_line(&image, header, quick_row.max.y + gap - 1.0);
    assert!(
        top.0 > 200,
        "the QUICK LAUNCH band was not outlined under the pointer: {} strong pixel(s) on its top edge",
        top.0
    );
    assert!(
        bottom.0 > 200,
        "the outline stopped at the header, so the target is a line and not the list: {} strong pixel(s) below its last row",
        bottom.0
    );
    assert_eq!(
        accent_pixels(
            &image,
            egui::Rect::from_min_max(bookmarks_header.min, last_bookmark.max)
        ),
        0,
        "the aimed conversion also drew the same-list gap bar, over the row being carried"
    );

    // Park the pointer back in the row's *own* band: the drop is a reorder or a cancel there, never
    // a conversion — and the candidate still says where the row could go, in the weaker of the two
    // outlines.
    common::move_to(&mut harness, bookmarks_header.center());
    let Some(image) = common::render_or_skip(&mut harness, "the conversion hint") else {
        return;
    };
    let hint = outline_line(&image, header, header.min.y);
    assert_eq!(
        hint.0, 0,
        "the hint wears the aimed outline too: {} strong pixel(s) with the pointer elsewhere",
        hint.0
    );
    assert!(
        hint.1 > 200,
        "the candidate stopped saying where the row could go: {} tinted pixel(s)",
        hint.1
    );
}

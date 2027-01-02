//! The symlink target feature: the `> /abs/target` text a link row paints, the click that copies it, and the right-button hold that reveals the target's folder.
//!
//! What this file owns that the pure cases in `panels/file_pane.rs` cannot: the **pointer** on a real frame.
//!
//! The span geometry is shared between the painter and the hit-test through `entry_row::link_target_span`, and this suite drives the very helpers the pane drives — off the harness's own context and tokens — so a click at the computed point is a click at the painted pixels.
//!
//! The hold is the folder-size suite's gesture (`FRAMES_TO_FIRE` steps of `kittest`'s 1/4 s clock, no test sleeps), now firing the reveal verb on link rows and the walk on plain directories; the priority rule (a symlink-to-dir is both `is_dir` and `is_symlink`) is the reason both halves are pinned here.
//!
//! The tree is the suite's own (the `tests/fixtures` tree belongs to the golden harness, and no UI test points at it): `listing/` holds a plain directory, a plain file, a link to a file in `elsewhere/`, a link to a directory in `elsewhere/`, and a **dangling** link — which still resolves, because the target is what the link says and not what it reaches.

#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};

use egui::{Event, Modifiers, PointerButton, Pos2, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::jobs::JobKind;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::panels::file_pane::PaneCommand;
use zenman_ui::state::{Tab, panes_for};

/// Frames to let the shell settle after an action that starts no job.
const SETTLE: usize = 6;

/// One frame of `kittest`'s clock (`HarnessBuilder::with_step_dt`'s default is 1/4 s), so the hold's 1.5 s is exactly this many steps — and no test sleeps for it.
const FRAMES_TO_FIRE: usize = 7;

// ------------------------------------------------------------------------------- the fixture

/// The scratch root of the suite: `<scratch>/zenman-symlink-<tag>`, rebuilt on every call.
fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-symlink-{tag}"))
}

/// The tree, and the `listing/` directory the tab opens on:
///
/// ```text
/// listing/
///   docs/readme.md        a plain directory
///   plain.txt             a plain file — not a link, so no target and no cache entry
///   link-to-file    -> <root>/elsewhere/target.txt
///   link-to-dir     -> <root>/elsewhere/inner
///   broken-link     -> <root>/nowhere      (dangling: still resolves)
/// elsewhere/
///   target.txt
///   inner/x.txt
/// ```
fn tree(tag: &str) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    let listing = root.join("listing");
    std::fs::create_dir_all(listing.join("docs")).expect("listing dirs");
    std::fs::create_dir_all(root.join("elsewhere/inner")).expect("elsewhere dirs");
    std::fs::write(listing.join("docs/readme.md"), "# readme\n").expect("fixture file");
    std::fs::write(listing.join("plain.txt"), "plain\n").expect("fixture file");
    std::fs::write(root.join("elsewhere/target.txt"), "target\n").expect("fixture file");
    std::fs::write(root.join("elsewhere/inner/x.txt"), "x\n").expect("fixture file");
    std::os::unix::fs::symlink(
        root.join("elsewhere/target.txt"),
        listing.join("link-to-file"),
    )
    .expect("symlink to a file");
    std::os::unix::fs::symlink(root.join("elsewhere/inner"), listing.join("link-to-dir"))
        .expect("symlink to a directory");
    std::os::unix::fs::symlink(root.join("nowhere"), listing.join("broken-link"))
        .expect("dangling symlink");
    listing
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

// ----------------------------------------------------------------------------------- the shell

fn build(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(Vec2::new(1200.0, 800.0))
        // The hold asks for the next repaint on purpose (the ring is an animation), and the walk is a live job: `run()`'s default budget is for settled frames, not for these.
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

/// A single-pane shell on the suite's tree, with the links already resolved (the settle frames run the logic pass's link-target resolve).
fn harness(tag: &str) -> Harness<'static, ZenApp> {
    let listing = tree(tag);
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(&listing));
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

/// The absolute path of the tab's row `name`.
fn row_abs(harness: &Harness<'static, ZenApp>, name: &str) -> AbsPath {
    let tab = shown(harness);
    tab.entries
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .and_then(|entry| tab.row_abs(entry))
        .unwrap_or_else(|| panic!("`{name}` is a row of the listing"))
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

fn notices(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|n| n.text.clone())
        .collect()
}

fn any_notice(harness: &Harness<'static, ZenApp>, needle: &str) -> bool {
    notices(harness).iter().any(|text| text.contains(needle))
}

/// What the shell put on the **text** clipboard this frame (`Context::copy_text` is an output command, and `Harness::output` is the last frame only — so this is read between the click and any further frame).
fn copied_text(harness: &Harness<'static, ZenApp>) -> Option<String> {
    harness
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

// ----------------------------------------------------------------------------------- the pointer

/// A primary click at `at`: move, press, release — one frame per event, so `output()` after the release is the frame that answered.
fn click(harness: &mut Harness<'static, ZenApp>, at: Pos2) {
    harness.input_mut().events.push(Event::PointerMoved(at));
    harness.input_mut().events.push(Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::default(),
    });
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::default(),
    });
    harness.step();
}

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

/// The point the `> {target}` text of the row `name` is painted at — computed with the very helpers the painter and the hit-test share (`list_name_rect` + `link_target_span`), off the harness's own context and the app's own tokens, so the click lands on the painted pixels.
fn target_click_pos(harness: &Harness<'static, ZenApp>, name: &str) -> Pos2 {
    let tokens = harness.state().tokens;
    let tab = shown(harness);
    let columns = zenman_ui::panels::file_pane::columns_of(tab.flat);
    let row = harness.get_by_label(name).rect();
    let name_rect = zenman_ui::widgets::entry_row::list_name_rect(row, &columns, &tokens);
    let entry = tab
        .entries
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("`{name}` is a row of the listing"));
    let path = tab.row_abs(entry).expect("a host row");
    let target = shown(harness)
        .link_targets
        .get(&path)
        .and_then(|target| target.clone())
        .unwrap_or_else(|| panic!("`{name}` has a resolved target"));
    let span = zenman_ui::widgets::entry_row::link_target_span(
        &harness.ctx,
        name_rect,
        name,
        &target.to_string_lossy(),
        tokens.font_size,
    )
    .expect("the target text is drawn");
    span.center()
}

// -------------------------------------------------------------------------------------- the tests

#[test]
fn a_symlinked_directory_sorts_with_folders_and_keeps_its_link_icon() {
    let harness = harness("sym-order-listing");
    let tab = shown(&harness);
    let names: Vec<&str> = tab
        .entries
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "docs",
            "link-to-dir",
            "broken-link",
            "link-to-file",
            "plain.txt"
        ],
        "a linked directory joins the folder group"
    );
    let link = tab
        .entries
        .entries
        .iter()
        .find(|entry| entry.name == "link-to-dir")
        .expect("linked directory row");
    assert!(link.is_dir);
    assert!(link.is_symlink);
    assert_eq!(zenman_ui::icons::icon_for(link), "link");
}

/// The resolve pass, the cache's absent/present rule, and the dangling link: a link whose target does not exist still answers, because the target is what the link says.
#[test]
fn the_resolve_pass_caches_every_link_and_a_dangling_link_still_resolves() {
    let harness = harness("sym-cache");
    let root = scratch("sym-cache");
    let tab = shown(&harness);
    assert_eq!(
        tab.link_targets.get(&row_abs(&harness, "link-to-file")),
        Some(&Some(
            AbsPath::try_from(root.join("elsewhere/target.txt").as_path()).expect("abs")
        ))
    );
    assert_eq!(
        tab.link_targets.get(&row_abs(&harness, "link-to-dir")),
        Some(&Some(
            AbsPath::try_from(root.join("elsewhere/inner").as_path()).expect("abs")
        ))
    );
    assert_eq!(
        tab.link_targets.get(&row_abs(&harness, "broken-link")),
        Some(&Some(
            AbsPath::try_from(root.join("nowhere").as_path()).expect("abs")
        )),
        "a dangling link resolves: the body is the answer"
    );
    assert!(
        !tab.link_targets
            .contains_key(&row_abs(&harness, "plain.txt")),
        "a plain file is never asked"
    );
}

/// UX 1+2: a click on the target text copies the absolute target, toasts, and leaves the selection alone — the click *replaces* the normal Select for that press.
#[test]
fn a_click_on_the_target_text_copies_the_absolute_target_and_selects_nothing() {
    let mut harness = harness("sym-copy");
    let root = scratch("sym-copy");
    let at = target_click_pos(&harness, "link-to-file");
    click(&mut harness, at);
    assert_eq!(
        copied_text(&harness),
        Some(
            root.join("elsewhere/target.txt")
                .to_string_lossy()
                .into_owned()
        ),
        "the clipboard carries the absolute target"
    );
    assert!(
        !shown(&harness).sel.contains("link-to-file"),
        "the target click is not a select"
    );
    assert!(
        any_notice(
            &harness,
            "copied the target of link-to-file to the system clipboard"
        ),
        "the copy is said out loud: {:?}",
        notices(&harness)
    );
}

/// UX 2's other half: a click on the name (or anywhere else on the row) behaves exactly as today — a normal select, and no copy.
#[test]
fn a_click_on_the_name_selects_the_row_and_copies_nothing() {
    let mut harness = harness("sym-name");
    let tokens = harness.state().tokens;
    let tab = shown(&harness);
    let columns = zenman_ui::panels::file_pane::columns_of(tab.flat);
    let row = harness.get_by_label("link-to-file").rect();
    let name_rect = zenman_ui::widgets::entry_row::list_name_rect(row, &columns, &tokens);
    // A point on the name itself: just right of the icon box's edge, well left of the target span.
    let at = Pos2::new(name_rect.min.x + 4.0, row.center().y);
    click(&mut harness, at);
    assert!(
        shown(&harness).sel.contains("link-to-file"),
        "the name click selects as always"
    );
    assert_eq!(copied_text(&harness), None, "…and copies nothing");
}

/// UX 3: the right-button hold on a symlink reveals the target's containing folder in the current tab with the target row selected — and starts no walk, even though the hold's other half is the folder-size gesture.
#[test]
fn a_right_hold_on_a_symlink_reveals_the_target_s_folder() {
    let mut harness = harness("sym-reveal-file");
    let at = hold_row(&mut harness, "link-to-file", FRAMES_TO_FIRE);
    release(&mut harness, at);
    common::settle_until(&mut harness, "the target's folder", |h| {
        shown(h).sel.contains("target.txt")
    });
    let tab = shown(&harness);
    assert!(
        tab.path.to_string().ends_with("/elsewhere"),
        "the tab went to the target's parent, not the link's: {}",
        tab.path
    );
    assert_eq!(tab.selected_names(), vec!["target.txt".to_string()]);
    assert_eq!(walks(&harness), 0, "the reveal is not a walk");
    assert!(
        harness.state().menu.is_none(),
        "the fired hold owes no menu on its release"
    );
}

/// UX 3's regression half: a **plain** directory keeps the folder-size hold — the link verb wins only on link rows.
#[test]
fn a_right_hold_on_a_plain_directory_still_measures_its_size() {
    let mut harness = harness("sym-dir");
    let at = hold_row(&mut harness, "docs", FRAMES_TO_FIRE);
    assert_eq!(
        walks(&harness),
        1,
        "the plain directory still starts the folder-size walk"
    );
    release(&mut harness, at);
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.path.to_string().ends_with("/listing"),
        "the tab did not navigate: {}",
        tab.path
    );
    assert!(
        harness.state().menu.is_none(),
        "and the fired hold owes no menu on its release"
    );
}

/// UX 3's priority rule: a symlink-to-dir row is both `is_dir` and `is_symlink` — the hold reveals the target's folder and does **not** measure the directory it points at.
#[test]
fn a_right_hold_on_a_symlink_to_dir_reveals_instead_of_measuring() {
    let mut harness = harness("sym-reveal-dir");
    let at = hold_row(&mut harness, "link-to-dir", FRAMES_TO_FIRE);
    release(&mut harness, at);
    common::settle_until(&mut harness, "the link-to-dir target's folder", |h| {
        shown(h).sel.contains("inner")
    });
    let tab = shown(&harness);
    assert!(
        tab.path.to_string().ends_with("/elsewhere"),
        "the tab went to the target's parent: {}",
        tab.path
    );
    assert_eq!(tab.selected_names(), vec!["inner".to_string()]);
    assert_eq!(
        walks(&harness),
        0,
        "the link hold revealed, it did not walk the directory"
    );
}

/// UX 5: a row whose target could not be read (here: a command aimed at a row that is not a link at all, so the synchronous resolve's `read_link` fails) toasts the failure and copies nothing.
#[test]
fn a_copy_command_on_a_row_whose_target_cannot_be_read_toasts_a_warning() {
    let mut harness = harness("sym-notlink");
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::CopyLinkTarget {
            key: "plain.txt".to_string(),
        },
    );
    assert!(
        any_notice(&harness, "cannot read the link target of plain.txt"),
        "the failed read is said out loud: {:?}",
        notices(&harness)
    );
    assert_eq!(copied_text(&harness), None, "…and nothing is copied");
}

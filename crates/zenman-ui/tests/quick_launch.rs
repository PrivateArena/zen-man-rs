//! The Quick Launch **rows** and their verbs (`docs/quick-launch-plan.md` §3's row half, §4):
//! the drawer row, its hover-revealed `edit` + `×`, the `+` that opens the card, and the click
//! that runs the program.
//!
//! What this file owns, and `tests/quick_launch_editor.rs` does not: everything is driven
//! **through the drawer** — the header's `+`, the row body, the `edit <name>` node — and the
//! assertions land on the two things only the row half has: the a11y tree the panel publishes
//! (name, `edit`, `remove`, and the folder menu that must *not* appear) and the engine's answer
//! (`Session::quick_launch()` after the card saves, the recorder's [`ExecRequest`] after the row
//! launches). The card's own field/picker behaviour is that file's; this one only ever fills a
//! draft and presses Save.
//!
//! The harness is the `tests/side_panel.rs` drawer harness (same frame loop, same band-filtered
//! label lookups, same two-frame clicks); the launch assertions are the `tests/menus.rs` ones
//! against `common::NoDesktopEnv`'s recorder.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::error::CoreError;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::session::{Session, SessionPaths};
use zenman_core::store::config::{LayoutMode, PaneSlot, QuickLaunch, ZenConfig};

use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::Dialog;
use zenman_ui::state::{DrawerSection, SidebarMode, panes_for};
use zenman_ui::theme::Tokens;
use zenman_ui::widgets::toast;

// --------------------------------------------------------------------------- the fixture

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

/// ```text
/// <dir>/bin/ql-xterm.sh      (shebang script, exec bit set)
/// <dir>/bin/ql-still.desktop (a `.desktop` file, not executable)
/// <dir>/listing/             (a directory a row can point at)
/// ```
///
/// The exec bit is the point: `run_quick_launch` goes through `Session::launch`, whose
/// `classify` refuses anything without one, and the harness's recorder must see a *spawn
/// request*, not a fallback. The `.sh` + shebang shape is what a real Quick Launch program is.
/// `ql-still.desktop` is the mirror image — the shape `classify` refuses and the desktop
/// opener exists for — and `listing/` is the directory whose click must navigate, not launch.
fn tree(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    common::remove_tree(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("fixture directory");
    std::fs::create_dir_all(dir.join("listing")).expect("fixture directory");
    let program = dir.join("bin").join("ql-xterm.sh");
    std::fs::write(&program, "#!/bin/sh\necho quick-launch\n").expect("fixture program");
    std::fs::write(
        dir.join("bin").join("ql-still.desktop"),
        "[Desktop Entry]\nType=Application\nName=Still\nExec=/bin/true\n",
    )
    .expect("fixture desktop entry");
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

/// A shell on the fixture folder, left drawer docked, over the recording env — and the recorder,
/// so the launch tests can name what the shell asked the platform to run.
fn app(tag: &str, dir: &Path) -> (ZenApp, Arc<common::NoDesktopEnv>) {
    let (session, env) = common::session_with_launcher(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, FsPath::from_abs(abs(dir)));
    app.model.left_drawer.mode = SidebarMode::On;
    (app, env)
}

/// A session whose *desktop* refuses every open (everything else is the recording env's answer).
/// `common::NoDesktopEnv::open_with` always answers `Ok` — that is what the host did before the
/// fake existed — so the refusal lane of `run_quick_launch` (launch refused, fallback refused)
/// needs an env that can say no.
fn refusing_session(tag: &str) -> Session {
    struct RefusingDesktop(Arc<dyn zenman_core::platform::Env>);
    impl zenman_core::platform::Env for RefusingDesktop {
        fn os(&self) -> zenman_core::platform::Os {
            self.0.os()
        }
        fn caps(&self) -> zenman_core::platform::PlatformCaps {
            self.0.caps()
        }
        fn open_with(
            &self,
            _path: &AbsPath,
        ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
            zenman_core::platform::ready(Err(CoreError::Shell {
                cmd: "xdg-open".into(),
                code: Some(3),
                stderr: "Error: No method available for opening the file".into(),
            }))
        }
        fn copy_paths(
            &self,
            items: &[zenman_core::platform::CopyItem],
        ) -> zenman_core::platform::PlatformFuture<
            '_,
            Result<zenman_core::platform::CopyReport, CoreError>,
        > {
            self.0.copy_paths(items)
        }
        fn paste_link(
            &self,
            items: &[zenman_core::platform::LinkItem],
        ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
            self.0.paste_link(items)
        }
        fn supports_symlink(&self) -> Result<bool, CoreError> {
            self.0.supports_symlink()
        }
        fn supports_sandbox(&self) -> Result<bool, CoreError> {
            self.0.supports_sandbox()
        }
        fn chmod(
            &self,
            targets: &[AbsPath],
            mode: zenman_core::mode::ModeBits,
        ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
            self.0.chmod(targets, mode)
        }
        fn can_trash(&self, path: &AbsPath) -> bool {
            self.0.can_trash(path)
        }
        fn trash(&self, path: &AbsPath) -> Result<bool, CoreError> {
            self.0.trash(path)
        }
        fn create_shortcut(
            &self,
            shortcut: &zenman_core::platform::Shortcut,
        ) -> Result<(), CoreError> {
            self.0.create_shortcut(shortcut)
        }
        fn disk_space(
            &self,
            path: &AbsPath,
        ) -> Result<zenman_core::platform::DiskSpace, CoreError> {
            self.0.disk_space(path)
        }
        fn mount_entries(&self) -> Result<zenman_core::platform::MountTable, CoreError> {
            self.0.mount_entries()
        }
        fn exec_program(
            &self,
            req: zenman_core::platform::ExecRequest,
        ) -> zenman_core::platform::PlatformFuture<
            '_,
            Result<zenman_core::platform::ExecOutput, CoreError>,
        > {
            self.0.exec_program(req)
        }
        fn has_program(&self, name: &str) -> Result<bool, CoreError> {
            self.0.has_program(name)
        }
        fn is_writable(&self, path: &AbsPath) -> Result<bool, CoreError> {
            self.0.is_writable(path)
        }
    }
    let dir = scratch(tag).join("data");
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let paths = SessionPaths::new(
        dir.join("config.json"),
        dir.join("action.log"),
        None,
        dir.join("probe"),
    )
    .with_db_open(1, std::time::Duration::from_millis(1));
    let env = RefusingDesktop(zenman_core::platform::default_env());
    let (session, _notes) = Session::open(
        paths,
        ZenConfig::default(),
        Arc::new(env),
        ZenConfig::default().limits(),
    )
    .expect("a session opens over a fresh directory");
    session
}

/// Seed one stored row — the state the drawer draws from, written through the engine's writer.
///
/// The row arrives with **no id**, exactly as the card hands a draft over, and
/// `Session::add_quick_launch` mints it (plan §9); the answer is the id the engine stored, which is
/// what a later write has to be addressed with.
fn seed(app: &mut ZenApp, name: &str, path: &str) -> String {
    app.session
        .add_quick_launch(QuickLaunch {
            id: String::new(),
            name: name.to_string(),
            path: path.to_string(),
            icon: String::new(),
        })
        .unwrap_or_else(|e| panic!("seed {name}: {}", e.user_message()))
}

/// A [`QuickLaunch`] entry, the way the config stores one — for asserting on the stored list
/// and for handing the shell's seam the row (or draft) a card would have carried. Its id is
/// empty, so compare through [`without_ids`]: the engine mints a fresh one per row, and no
/// assertion here may depend on which.
fn ql(name: &str, path: &str) -> QuickLaunch {
    QuickLaunch {
        id: String::new(),
        name: name.to_string(),
        path: path.to_string(),
        icon: String::new(),
    }
}

/// The stored rows with their ids blanked, for the assertions that are about the *content* the
/// card wrote and not about the number `Session::add_quick_launch` gave it.
fn without_ids(rows: &[QuickLaunch]) -> Vec<QuickLaunch> {
    rows.iter()
        .map(|row| QuickLaunch {
            id: String::new(),
            ..row.clone()
        })
        .collect()
}

/// The recording launcher's twin for the *after-spawn* failure lane: it forwards to
/// [`common::NoDesktopEnv`] — so the desktop hand-over stays recorded and never real — but
/// `exec_program` is answered with a **non-zero exit** instead of the shared fake's zero.
/// That is the exact shape a `setsid`-less host produces for a program that ran and then
/// failed: the request is the program itself, `exec_program` waits for it, and its exit code
/// lands in `LaunchReport::failed`. A fallback that fires for that failure would start a
/// second instance, and this env is what proves the fallback does not.
struct NonZeroExecEnv {
    inner: Arc<common::NoDesktopEnv>,
    execs: Arc<Mutex<Vec<zenman_core::platform::ExecRequest>>>,
}

impl NonZeroExecEnv {
    /// The requests this recorder saw — the shared fake's `execs` is not fed, because its
    /// `exec_program` answers the zero this env exists to refuse.
    fn execs(&self) -> Vec<zenman_core::platform::ExecRequest> {
        self.execs.lock().expect("not poisoned").clone()
    }
}

impl zenman_core::platform::Env for NonZeroExecEnv {
    fn os(&self) -> zenman_core::platform::Os {
        self.inner.os()
    }
    fn caps(&self) -> zenman_core::platform::PlatformCaps {
        self.inner.caps()
    }
    fn open_with(
        &self,
        path: &AbsPath,
    ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
        // Recorded by the shared fake: if the shell ever hands a *ran-and-failed* program to
        // the desktop opener, `opened()` names it and the double-run test says so.
        self.inner.open_with(path)
    }
    fn copy_paths(
        &self,
        items: &[zenman_core::platform::CopyItem],
    ) -> zenman_core::platform::PlatformFuture<
        '_,
        Result<zenman_core::platform::CopyReport, CoreError>,
    > {
        self.inner.copy_paths(items)
    }
    fn paste_link(
        &self,
        items: &[zenman_core::platform::LinkItem],
    ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
        self.inner.paste_link(items)
    }
    fn supports_symlink(&self) -> Result<bool, CoreError> {
        self.inner.supports_symlink()
    }
    fn supports_sandbox(&self) -> Result<bool, CoreError> {
        self.inner.supports_sandbox()
    }
    fn chmod(
        &self,
        targets: &[AbsPath],
        mode: zenman_core::mode::ModeBits,
    ) -> zenman_core::platform::PlatformFuture<'_, Result<(), CoreError>> {
        self.inner.chmod(targets, mode)
    }
    fn can_trash(&self, path: &AbsPath) -> bool {
        self.inner.can_trash(path)
    }
    fn trash(&self, path: &AbsPath) -> Result<bool, CoreError> {
        self.inner.trash(path)
    }
    fn create_shortcut(&self, shortcut: &zenman_core::platform::Shortcut) -> Result<(), CoreError> {
        self.inner.create_shortcut(shortcut)
    }
    fn disk_space(&self, path: &AbsPath) -> Result<zenman_core::platform::DiskSpace, CoreError> {
        self.inner.disk_space(path)
    }
    fn mount_entries(&self) -> Result<zenman_core::platform::MountTable, CoreError> {
        self.inner.mount_entries()
    }
    fn exec_program(
        &self,
        req: zenman_core::platform::ExecRequest,
    ) -> zenman_core::platform::PlatformFuture<
        '_,
        Result<zenman_core::platform::ExecOutput, CoreError>,
    > {
        self.execs.lock().expect("not poisoned").push(req);
        // The program ran and *then* failed — a `Shell` with an exit code, which is what
        // `launch` files under `failed` for a non-zero child (`ops/launch.rs`).
        zenman_core::platform::ready(Ok(zenman_core::platform::ExecOutput {
            code: Some(3),
            stdout: String::new(),
            stderr: "it went badly wrong".into(),
            truncated: false,
        }))
    }
    fn has_program(&self, name: &str) -> Result<bool, CoreError> {
        self.inner.has_program(name)
    }
    fn is_writable(&self, path: &AbsPath) -> Result<bool, CoreError> {
        self.inner.is_writable(path)
    }
}

/// A session over the non-zero-exit env, with the recorders kept for the assertions.
fn non_zero_session(tag: &str) -> (Session, Arc<common::NoDesktopEnv>, Arc<NonZeroExecEnv>) {
    let dir = scratch(tag).join("data");
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let paths = SessionPaths::new(
        dir.join("config.json"),
        dir.join("action.log"),
        None,
        dir.join("probe"),
    )
    .with_db_open(1, std::time::Duration::from_millis(1));
    let inner = Arc::new(common::NoDesktopEnv::new());
    let env = Arc::new(NonZeroExecEnv {
        inner: Arc::clone(&inner),
        execs: Arc::new(Mutex::new(Vec::new())),
    });
    let (session, _notes) = Session::open(
        paths,
        ZenConfig::default(),
        Arc::clone(&env) as Arc<dyn zenman_core::platform::Env>,
        ZenConfig::default().limits(),
    )
    .expect("a session opens over a fresh directory");
    (session, inner, env)
}

// --------------------------------------------------------------------------- the drawer harness
//
// The `tests/side_panel.rs` shapes, kept in this file because integration tests are separate
// crates and cannot import each other's helpers.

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

/// The drawer's a11y nodes of one label, inside the drawer's own band.
fn drawer_nodes(harness: &Harness<'static, ZenApp>, label: &str) -> usize {
    let width = Tokens::dark().left_drawer_width;
    harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .filter(|rect| rect.max.x <= width)
        .count()
}

/// The row's rect — the one node labelled exactly `label` inside the drawer's band.
fn row_rect(harness: &mut Harness<'static, ZenApp>, label: &str) -> egui::Rect {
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
    rects[0]
}

/// One real click (press frame, release frame) at a point. No `PointerMoved` is pushed: a
/// moved+press pair in one frame measured does not reach the row's `clicked()` (the press is
/// answered by the frame's *pre-move* hover state), and the `tests/side_panel.rs` `click_row`
/// that works for every row of this drawer sends buttons only — so this does too.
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

/// Hover the row's body and return the two hover-revealed nodes' centres — `edit <name>` first,
/// `remove <name>` second. Their *presence* is half of what the row half owes.
fn hover_row(harness: &mut Harness<'static, ZenApp>, name: &str) -> (egui::Pos2, egui::Pos2) {
    let at = row_rect(harness, name).center();
    common::hover_at(harness, at);
    let edit = harness
        .get_by_label(&format!("edit {name}"))
        .rect()
        .center();
    let remove = harness
        .get_by_label(&format!("remove {name}"))
        .rect()
        .center();
    (edit, remove)
}

/// The centre of the `+` a section header carries, addressed by the accessible name the button
/// now carries — the same words as its hover text (`section()` gives each `+` one, because two
/// buttons drawn as `+` must be tellable apart without aiming at them; `sidebars.rs`'s rule).
/// Resolving by name is what the header-band y filter used to stand in for, and the count is
/// read *before* any hover: while the pointer is on the button its tooltip is a second node of
/// the same words.
fn add_button(harness: &Harness<'static, ZenApp>, at: DrawerSection) -> egui::Pos2 {
    let name = match at {
        DrawerSection::QuickLaunch => "Add a Quick Launch app",
        DrawerSection::Bookmarks => "Add Current to Bookmarks",
        other => panic!("{} carries no `+`", other.title()),
    };
    harness.get_by_label(name).rect().center()
}

/// Fill the open card's draft the way `tests/quick_launch_editor.rs` does — the test's stand-in
/// for keystrokes — and press its Save button.
fn save_card(harness: &mut Harness<'static, ZenApp>, name: &str, path: &str) {
    match harness.state_mut().dialogs.active_mut() {
        Some(Dialog::QuickLaunchEditor(card)) => {
            card.draft.name = name.to_string();
            card.draft.path = path.to_string();
        }
        other => panic!("no Quick Launch card is open, only {other:?}"),
    }
    harness.run();
    let at = harness.get_by_label("Save").rect().center();
    click_at(harness, at);
}

fn stored(harness: &Harness<'static, ZenApp>) -> Vec<QuickLaunch> {
    harness.state().session.quick_launch()
}

fn error_toasts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .filter(|n| n.level == toast::Level::Error)
        .map(|n| n.text.clone())
        .collect()
}

// ------------------------------------------------------------------------------- the row itself

/// A seeded entry draws its row and its default glyph, and the hover reveals **both** glyph
/// slots — proven the only way that means anything: the a11y nodes for `edit <name>` and
/// `remove <name>` exist every frame (their interaction rects are always there, like the
/// favourite's `×`), so *painting* is what the pointer must change. The two slots are sampled
/// as pixels **before** the hover (nothing there) and **after** it (a glyph in each) — where a
/// rasteriser exists, the `snapshots.rs` rule.
#[test]
fn a_seeded_row_draws_and_reveals_edit_and_remove_on_hover() {
    let dir = tree("ql-row-draws");
    let (mut app, _env) = app("ql-row-draws", &dir);
    seed(&mut app, "Quick Xterm", "/usr/bin/xterm");
    let mut harness = drawer_harness(app);

    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        1,
        "the stored entry is a row of the drawer"
    );
    let edit_rect = harness.get_by_label("edit Quick Xterm").rect();
    let remove_rect = harness.get_by_label("remove Quick Xterm").rect();

    // The slots' order, fixed so a future swap fails here: `remove` sits at the row's content
    // right edge — the *same* rect a bookmark's `×` gets (both are the first stop of
    // `RowColumns::plan`'s right-to-left walk), so the delete glyphs line up across sections —
    // and `edit` is entirely to its left, so the row reads `name ✎ ×`.
    let row = row_rect(&mut harness, "Quick Xterm");
    let tokens = Tokens::dark();
    let content_right = row.max.x - (tokens.drawer_pad_x + tokens.drawer_row_pad_x);
    assert!(
        (remove_rect.max.x - content_right).abs() <= 1.0,
        "the `×` slot must end at the row's content right edge ({content_right}) like a bookmark's, got {}",
        remove_rect.max.x
    );
    assert!(
        edit_rect.max.x < remove_rect.min.x,
        "`edit` must sit fully left of `remove` (`name ✎ ×`): edit {edit_rect:?}, remove {remove_rect:?}"
    );

    // No pointer yet: the two slots are hit targets, but they paint nothing.
    if let Some(image) = common::render_or_skip(&mut harness, "quick launch row") {
        let edit_ink = common::ink_in(&image, edit_rect);
        let remove_ink = common::ink_in(&image, remove_rect);
        assert!(
            edit_ink <= common::GLYPH_INK_ABSENT_MAX && remove_ink <= common::GLYPH_INK_ABSENT_MAX,
            "a glyph was painted before the pointer arrived — `edit` held {edit_ink} inked \
             pixel(s), `remove` {remove_ink}"
        );
    }

    hover_row(&mut harness, "Quick Xterm");
    assert_eq!(
        drawer_nodes(&harness, "edit Quick Xterm"),
        1,
        "`edit <name>` is in the tree while the pointer is there, next to the existing…"
    );
    assert_eq!(
        drawer_nodes(&harness, "remove Quick Xterm"),
        1,
        "…`remove <name>`"
    );

    if let Some(image) = common::render_or_skip(&mut harness, "quick launch row") {
        // The hover-revealed glyphs, sampled in their own slots this time — the pixel proof the
        // a11y nodes above cannot give: that both are *drawn* only now.
        let edit_ink = common::ink_in(&image, edit_rect);
        let remove_ink = common::ink_in(&image, remove_rect);
        assert!(
            edit_ink >= common::GLYPH_INK_MIN,
            "the `edit` glyph was not painted on hover: {edit_ink} pixel(s) at {edit_rect:?}"
        );
        assert!(
            remove_ink >= common::GLYPH_INK_MIN,
            "the `×` was not painted on hover: {remove_ink} pixel(s) at {remove_rect:?}"
        );

        // The row's own glyph: the *terminal* default is painted in the row's icon box.
        let row = row_rect(&mut harness, "Quick Xterm");
        let tokens = Tokens::dark();
        let edge = tokens.drawer_pad_x + tokens.drawer_row_pad_x;
        let box_min = row.min.x + edge;
        let centre = row.center().y;
        let side = tokens.drawer_icon_size;
        // The corner of the icon box (the panel's own ground) versus the glyph's pixels.
        let ground = common::pixel(&image, box_min + 0.5, centre - side / 2.0 - 0.5);
        let mut ink = 0usize;
        for dy in 0..side as u32 {
            for dx in 0..side as u32 {
                let p = common::pixel(
                    &image,
                    box_min + dx as f32 + 1.0,
                    centre - side / 2.0 + dy as f32 + 1.0,
                );
                if (p[0] as i32 - ground[0] as i32).abs() > 12
                    || (p[1] as i32 - ground[1] as i32).abs() > 12
                    || (p[2] as i32 - ground[2] as i32).abs() > 12
                {
                    ink += 1;
                }
            }
        }
        assert!(
            ink >= 8,
            "the row's icon box holds {ink} pixel(s) that differ from the panel's ground — the \
             glyph was not painted at ({box_min}, {centre})"
        );
    }
}

// --------------------------------------------------------------------------------- running it

/// Clicking the row's body runs the program: one recorded [`ExecRequest`], the script as the last
/// thing the launcher runs, detached, `cwd` = the program's folder — and the desktop opener is
/// never touched (the `tests/menus.rs` `Execute` assertions, at the drawer's own entry point).
#[test]
fn clicking_the_row_runs_the_program() {
    let dir = tree("ql-row-runs");
    let program = dir.join("bin").join("ql-xterm.sh");
    let want = program.to_string_lossy().into_owned();
    let (mut app, env) = app("ql-row-runs", &dir);
    seed(&mut app, "Quick Xterm", &want);
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Quick Xterm").center();
    click_at(&mut harness, at);

    let execs = env.execs();
    assert_eq!(execs.len(), 1, "one row, one request: {execs:?}");
    let request = &execs[0];
    assert!(
        request.detached,
        "design §4.3: an attached launch parks the pane until the app exits"
    );
    assert!(
        request.args.last().is_some_and(|arg| arg == &want) || request.program == want,
        "the script is not the thing the launcher runs: {request:?}"
    );
    assert_eq!(
        request.cwd.as_ref().map(|cwd| cwd.to_string_lossy()),
        program.parent().map(|p| p.to_string_lossy().into_owned()),
        "design §4.2: the cwd is the program's own folder"
    );
    assert!(
        env.opened().is_empty(),
        "a run was handed to the desktop launcher: {:?}",
        env.opened()
    );
}

/// A row that points at a **directory** navigates the active pane there — the `navigated` arm
/// `run_open` already acts on and `run_quick_launch` used to drop. The launcher refuses the
/// directory (`classify`: not a file), the desktop opener *reports* it instead of opening it,
/// and only the shell knows which pane asked; nothing spawns, nothing toasts, and the pane
/// shows the folder.
#[test]
fn a_row_pointing_at_a_directory_navigates_the_pane_there() {
    let dir = tree("ql-row-dir");
    let listing = dir.join("listing");
    let path = listing.to_string_lossy().into_owned();
    let (mut app, env) = app("ql-row-dir", &dir);
    seed(&mut app, "My Folder", &path);
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "My Folder").center();
    click_at(&mut harness, at);

    assert_eq!(
        shown_dir_of(&harness),
        Some(FsPath::from_abs(abs(&listing))),
        "the row's directory did not become the pane's shown path"
    );
    assert!(
        env.execs().is_empty(),
        "a directory was handed to the launcher: {:?}",
        env.execs()
    );
    assert!(
        env.opened().is_empty(),
        "a directory was handed to the desktop opener: {:?}",
        env.opened()
    );
    assert!(
        error_toasts(&harness).is_empty(),
        "the navigation was silent in the wrong way: {:?}",
        error_toasts(&harness)
    );
}

/// A program that **ran and then exited non-zero** runs once. On a host without `setsid` the
/// launch request is the program itself and `exec_program` waits for it, so its non-zero exit
/// arrives in `LaunchReport::failed` exactly like a pre-spawn refusal did — and the old
/// unconditional fallback handed the same path to the desktop opener: a second instance. The
/// fallback now answers only `CoreError::Unsupported` (what `classify` refuses *before*
/// spawning), so this env — the recording launcher, but answering non-zero — must see one
/// [`ExecRequest`], an empty `opened()`, and the failure toasted in `run_launch`'s words.
#[test]
fn a_program_that_exits_non_zero_after_running_is_not_handed_to_the_opener() {
    let dir = tree("ql-row-nonzero");
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (session, opened, execs) = non_zero_session("ql-row-nonzero");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, FsPath::from_abs(abs(&dir)));
    app.model.left_drawer.mode = SidebarMode::On;
    seed(&mut app, "Quick Xterm", &path);
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Quick Xterm").center();
    click_at(&mut harness, at);

    let requests = execs.execs();
    assert_eq!(
        requests.len(),
        1,
        "the row ran its program more or less than once: {requests:?}"
    );
    assert!(
        opened.opened().is_empty(),
        "a program that ran was handed to the desktop opener — the double-run: {:?}",
        opened.opened()
    );
    let toasts = error_toasts(&harness);
    assert!(
        toasts
            .iter()
            .any(|t| t.starts_with(&format!("quick launch {path}: "))),
        "the non-zero exit was silent or in other words: {toasts:?}"
    );
}

/// The pre-spawn refusal still falls back: a `.desktop` file is what `launch::classify` refuses
/// for lacking an exec bit *and* a runnable shape, and it is exactly what the desktop opener
/// exists to start — so the row must reach `open_with`, spawn nothing itself, and toast nothing.
#[test]
fn a_desktop_entry_reaches_the_desktop_opener() {
    let dir = tree("ql-row-desktop");
    let entry = dir.join("bin").join("ql-still.desktop");
    let path = entry.to_string_lossy().into_owned();
    let (mut app, env) = app("ql-row-desktop", &dir);
    seed(&mut app, "Still", &path);
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Still").center();
    click_at(&mut harness, at);

    assert!(
        env.execs().is_empty(),
        "a `.desktop` file was handed to the launcher: {:?}",
        env.execs()
    );
    assert_eq!(
        env.opened(),
        vec![path.clone()],
        "the fallback did not reach the desktop opener"
    );
    assert!(
        error_toasts(&harness).is_empty(),
        "the opener took the row and it still toasted: {:?}",
        error_toasts(&harness)
    );
}

/// A row whose path is not absolute is refused in so many words and spawns nothing — no silent
/// resolution, no launch, no desktop hand-over, no panic.
#[test]
fn a_relative_path_is_refused_and_nothing_runs() {
    let dir = tree("ql-row-relative");
    let (mut app, env) = app("ql-row-relative", &dir);
    seed(&mut app, "Quick Xterm", "bin/ql-xterm.sh");
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Quick Xterm").center();
    click_at(&mut harness, at);

    let toasts = error_toasts(&harness);
    assert!(
        toasts
            .iter()
            .any(|t| t == "quick launch: Invalid path: bin/ql-xterm.sh"),
        "the refusal was silent or in other words: {toasts:?}"
    );
    assert!(
        env.execs().is_empty(),
        "a refused row still spawned: {:?}",
        env.execs()
    );
    assert!(
        env.opened().is_empty(),
        "a refused row still opened: {:?}",
        env.opened()
    );
}

/// The other refusal a row can meet is a *name* this `PATH` does not carry, and that answer is not
/// about a path: `CoreError::NotFound`'s Display is Go's "Path not found: firefox", which invites
/// the user to go and look at a file the row never named. The bare-name case is said in program
/// words; the absolute case above keeps the engine's.
///
/// The answer is host-independent because the test env does not override `Env::which` — the trait's
/// own default answers `Ok(None)` (`platform::Env::which`'s doc says why a `which` miss and a
/// "this platform cannot say" are one actionable answer here), so this is not a test that passes or
/// fails depending on what the developer has installed.
#[test]
fn a_program_name_that_is_not_on_path_is_said_as_a_program() {
    let dir = tree("ql-row-bare-name");
    let (mut app, env) = app("ql-row-bare-name", &dir);
    seed(&mut app, "Quick Firefox", "firefox");
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Quick Firefox").center();
    click_at(&mut harness, at);

    let toasts = error_toasts(&harness);
    assert!(
        toasts
            .iter()
            .any(|t| t == "quick launch: no program named firefox on PATH"),
        "the missing program was reported as a missing path: {toasts:?}"
    );
    assert!(
        !toasts.iter().any(|t| t.contains("Path not found")),
        "the generic words are still on the screen for a row that named no path: {toasts:?}"
    );
    assert!(
        env.execs().is_empty(),
        "a name nothing resolved still spawned: {:?}",
        env.execs()
    );
    assert!(
        env.opened().is_empty(),
        "a name nothing resolved still reached the desktop: {:?}",
        env.opened()
    );
}

/// A nonexistent absolute path: the launcher refuses it *and* the desktop fallback refuses it —
/// the one env that can say no is the one that proves the toast (`refusing_session`'s docs say
/// why `common::NoDesktopEnv` cannot). The row survives; the failure is said, never panicked.
#[test]
fn a_path_both_verbs_refuse_toasts_and_does_not_panic() {
    let dir = tree("ql-row-gone");
    let missing = dir.join("bin").join("no-such-program");
    let path = missing.to_string_lossy().into_owned();
    let session = refusing_session("ql-row-gone");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, FsPath::from_abs(abs(&dir)));
    app.model.left_drawer.mode = SidebarMode::On;
    seed(&mut app, "Quick Ghost", &path);
    let mut harness = drawer_harness(app);

    let at = row_rect(&mut harness, "Quick Ghost").center();
    click_at(&mut harness, at);

    let toasts = error_toasts(&harness);
    let refusal = toasts
        .iter()
        .find(|t| t.starts_with(&format!("quick launch {path}: ")))
        .unwrap_or_else(|| panic!("the double refusal was silent: {toasts:?}"));
    assert!(
        !refusal.ends_with(": "),
        "the toast carries no reason: {refusal}"
    );
    assert_eq!(
        drawer_nodes(&harness, "Quick Ghost"),
        1,
        "the refusal cost the row its place in the drawer"
    );
}

/// An id the drawer never drew is a caller bug — or, honestly, a row that left the list between
/// the frame that drew it and the click that answered it: said as an error toast, never a panic
/// (`Session::remove_quick_launch`'s unknown-id rule, the UI side).
#[test]
fn an_unknown_id_is_said_not_panicked() {
    let dir = tree("ql-row-range");
    let (mut app, _env) = app("ql-row-range", &dir);
    app.run_quick_launch("e6f7c823c3f57bb9");
    let toasts: Vec<String> = app
        .notices
        .queued()
        .iter()
        .filter(|n| n.level == toast::Level::Error)
        .map(|n| n.text.clone())
        .collect();
    assert!(
        toasts
            .iter()
            .any(|t| t == "quick launch: no row e6f7c823c3f57bb9"),
        "the refusal was silent or in other words: {toasts:?}"
    );
}

// --------------------------------------------------------------------- the `+`, the `edit`, the `×`

/// The QUICK LAUNCH `+` opens the card, and a Save through the card appends the row the drawer
/// then draws — end to end through the panel, not through `save_quick_launch` (which
/// `tests/quick_launch_editor.rs` already owns).
#[test]
fn the_header_plus_opens_the_card_and_a_save_draws_a_new_row() {
    let dir = tree("ql-row-plus");
    let (app, _env) = app("ql-row-plus", &dir);
    let mut harness = drawer_harness(app);
    assert_eq!(
        drawer_nodes(&harness, "No quick launch"),
        1,
        "an empty section says so until the first row"
    );

    let plus = add_button(&harness, DrawerSection::QuickLaunch);
    click_at(&mut harness, plus);
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::QuickLaunchEditor(_))
        ),
        "the `+` opened something other than the Quick Launch card: {:?}",
        harness.state().dialogs.active()
    );

    let program = dir.join("bin").join("ql-xterm.sh");
    save_card(&mut harness, "Quick Xterm", &program.to_string_lossy());
    let rows = stored(&harness);
    assert_eq!(rows.len(), 1, "the card's Save appended: {rows:?}");
    assert_eq!(rows[0].name, "Quick Xterm");
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        1,
        "and the drawer draws the row the card just made"
    );
    assert_eq!(
        drawer_nodes(&harness, "No quick launch"),
        0,
        "the empty note left with the emptiness"
    );
}

/// `edit <name>` re-opens the card seeded with that entry, and a Save replaces the row **in
/// place**: the name changes in the drawer and the list length does not.
#[test]
fn edit_reopens_the_card_seeded_and_saving_replaces_the_row_in_place() {
    let dir = tree("ql-row-edit");
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (mut app, _env) = app("ql-row-edit", &dir);
    seed(&mut app, "Quick Xterm", &path);
    let mut harness = drawer_harness(app);

    let (edit, _remove) = hover_row(&mut harness, "Quick Xterm");
    click_at(&mut harness, edit);
    let row_id = stored(&harness)[0].id.clone();
    match harness.state().dialogs.active() {
        Some(Dialog::QuickLaunchEditor(card)) => {
            assert_eq!(
                card.id.as_deref(),
                Some(row_id.as_str()),
                "the card lost the row's id"
            );
            assert_eq!(card.draft.name, "Quick Xterm", "the card was not seeded");
            assert_eq!(card.draft.path, path);
        }
        other => panic!("`edit` opened something other than the card: {other:?}"),
    }

    save_card(&mut harness, "Renamed Terminal", &path);
    let rows = stored(&harness);
    assert_eq!(
        rows.len(),
        1,
        "the edit appended instead of replacing: {rows:?}"
    );
    assert_eq!(rows[0].name, "Renamed Terminal");
    assert_eq!(
        drawer_nodes(&harness, "Renamed Terminal"),
        1,
        "the drawer still draws the old name"
    );
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        0,
        "the old name is gone"
    );
}

/// The row id the open card carries, read straight from the shell's dialog slot — `None` inside
/// `None` for a card on a new row, which is what the engine has not given an id to yet.
fn editor_id(harness: &Harness<'static, ZenApp>) -> Option<Option<String>> {
    match harness.state().dialogs.active() {
        Some(Dialog::QuickLaunchEditor(card)) => Some(card.id.clone()),
        other => panic!("no Quick Launch card is open, only {other:?}"),
    }
}

/// The id of the stored row with this name, which is what a card opened on it must carry.
fn id_of(harness: &Harness<'static, ZenApp>, name: &str) -> String {
    stored(harness)
        .iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("no stored row is called {name:?}: {:?}", stored(harness)))
        .id
        .clone()
}

/// The duplicate-id hole, told from the drawer. A row copied in a text editor brings its id along
/// with its name and path, and while two rows share one id they are *one* row to every `find` in the
/// engine — the second row's click ran the first row's program, its `×` deleted the first row, and
/// its `edit` overwrote it. The config arrives here through the file, because the file is what
/// `ZenConfig::load` reads and the load is what mints (plan §9); seeding a session with a config
/// object would skip the very door under test.
#[test]
fn two_rows_copied_with_one_id_run_their_own_programs() {
    let tag = "ql-dup-id";
    let dir = tree(tag);
    let first = dir.join("bin").join("ql-xterm.sh");
    let second = dir.join("bin").join("ql-second.sh");
    std::fs::write(&second, "#!/bin/sh\necho second\n").expect("fixture program");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o755))
            .expect("an exec bit");
    }
    let copied = "e6f7c823c3f57bb9";
    let json = format!(
        r#"{{"schemaVersion":1,"quickLaunch":[
             {{"id":"{copied}","name":"First","path":"{}","icon":""}},
             {{"id":"{copied}","name":"Second","path":"{}","icon":""}}]}}"#,
        first.display(),
        second.display()
    );
    let (session, env) = common::session_from_config_file(tag, &json);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, FsPath::from_abs(abs(&dir)));
    app.model.left_drawer.mode = SidebarMode::On;
    let mut harness = drawer_harness(app);
    let rows = harness.state().session.quick_launch();
    assert_eq!(
        rows.len(),
        2,
        "both rows of the copied pair are in the config"
    );
    assert_ne!(
        rows[0].id,
        rows[1].id,
        "the read door left the copy sharing the first row's id: {:?}",
        rows.iter().map(|r| &r.id).collect::<Vec<_>>()
    );

    let at = row_rect(&mut harness, "Second").center();
    click_at(&mut harness, at);

    let execs = env.execs();
    assert_eq!(
        execs.len(),
        1,
        "the click launched nothing, or twice: {execs:?}"
    );
    // The same reading `a_click_on_the_row_runs_it_detached` uses: a detached launch is a `setsid`
    // wrapper with the program inside its arguments, and the program is the fact under test.
    let want = second.display().to_string();
    assert!(
        execs[0].args.contains(&want) || execs[0].program == want,
        "the second row ran something else: {:?}",
        execs[0]
    );
}

/// The BLOCKER's exact repro, against an id-addressed card: rows `[A, B]`, the card opens on A,
/// and — while it is open, because the backdrop takes no clicks and the drawer answers them
/// anyway — A's `×` is pressed. The row the card was editing no longer exists, so the card closes
/// and says so, and the list is `[B]` with B untouched. Then the write the stale card would have
/// made is attempted through the shell's seam directly, with A's id: the engine refuses it —
/// `update_quick_launch` has no row to write — with no byte changed. There is no "row that slid
/// into index 0" any more, and that is the point of the id: the only row this card can ever reach
/// is the one it was opened on.
#[test]
fn removing_the_edited_row_closes_the_card_and_the_stale_write_is_refused() {
    let dir = tree("ql-row-stale-remove");
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (mut app, _env) = app("ql-row-stale-remove", &dir);
    let a = seed(&mut app, "Quick A", &path);
    let b = seed(&mut app, "Quick B", &path);
    assert!(
        !a.is_empty() && !b.is_empty() && a != b,
        "the engine minted one id per seeded row, and the two answer to different rows: {a:?} / {b:?}"
    );
    let mut harness = drawer_harness(app);

    let (edit, _remove) = hover_row(&mut harness, "Quick A");
    click_at(&mut harness, edit);
    let id_a = id_of(&harness, "Quick A");
    assert_eq!(
        editor_id(&harness),
        Some(Some(id_a.clone())),
        "the card opened on A, the row the `edit` was drawn on"
    );

    // The drawer's `×` on A — live under the open card, which is the whole point.
    let remove_a = harness.get_by_label("remove Quick A").rect().center();
    click_at(&mut harness, remove_a);
    assert!(
        !matches!(
            harness.state().dialogs.active(),
            Some(Dialog::QuickLaunchEditor(_))
        ),
        "the card survived the removal of the row it was editing"
    );
    assert!(
        harness
            .state()
            .notices
            .queued()
            .iter()
            .any(|n| n.text == "quick launch: the row being edited was removed"),
        "the card closed silently: {:?}",
        harness
            .state()
            .notices
            .queued()
            .iter()
            .map(|n| n.text.clone())
            .collect::<Vec<_>>()
    );
    let rows = stored(&harness);
    assert_eq!(
        without_ids(&rows),
        vec![ql("Quick B", &path)],
        "removing A left something other than an untouched B"
    );

    // And the door the close did not have to shut: the write the stale card would have made,
    // attempted through the shell's seam with the id it was holding. It must refuse — there is no
    // row with that id — and change no byte: in particular it must not create "Renamed A" again
    // and it must not touch B.
    let draft = ql("Renamed A", &path);
    let refused = harness.state_mut().save_quick_launch(Some(&id_a), draft);
    assert!(refused.is_none(), "the write of a removed id went through");
    assert_eq!(
        without_ids(&stored(&harness)),
        vec![ql("Quick B", &path)],
        "the refused write still touched the list"
    );
    let toasts = error_toasts(&harness);
    assert!(
        toasts
            .iter()
            .any(|t| t.starts_with("quick launch: ") && t.contains(&id_a)),
        "the refusal was silent, in the wrong voice, or did not name the id: {toasts:?}"
    );
}

/// `edit B`, then `×` on **A** — a row above the edited one, and the case the index-retarget
/// scaffolding existed for. The card keeps its subject with nothing to re-aim: B is still B, one
/// place up, and its id did not move. So the card stays open, its `id` is unchanged, and the Save
/// writes **the same row** the card was opened on — the list stays one row long, and it is B's
/// new name.
#[test]
fn removing_another_row_leaves_the_card_alone_and_its_save_writes_the_same_id() {
    let dir = tree("ql-row-shift");
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (mut app, _env) = app("ql-row-shift", &dir);
    seed(&mut app, "Quick A", &path);
    seed(&mut app, "Quick B", &path);
    let mut harness = drawer_harness(app);

    let (edit, _remove) = hover_row(&mut harness, "Quick B");
    click_at(&mut harness, edit);
    let id_b = id_of(&harness, "Quick B");
    assert_eq!(
        editor_id(&harness),
        Some(Some(id_b.clone())),
        "the card opened on B, the row the `edit` was drawn on"
    );

    let remove_a = harness.get_by_label("remove Quick A").rect().center();
    click_at(&mut harness, remove_a);
    assert_eq!(
        editor_id(&harness),
        Some(Some(id_b.clone())),
        "the card followed B's id, which is the one thing that did not change"
    );
    assert_eq!(without_ids(&stored(&harness)), vec![ql("Quick B", &path)]);

    save_card(&mut harness, "Renamed B", &path);
    let rows = stored(&harness);
    assert_eq!(
        without_ids(&rows),
        vec![ql("Renamed B", &path)],
        "the card wrote something other than the row it was opened on"
    );
    assert_eq!(
        rows[0].id, id_b,
        "the write cost the row the id the card is holding"
    );
    assert!(
        matches!(
            harness.state().dialogs.active(),
            Some(Dialog::QuickLaunchEditor(_))
        ),
        "the card closed even though its row survived"
    );
}

/// `remove <name>` deletes the row: the engine list empties, the row leaves the drawer, and the
/// toast speaks the favourites' voice for the count that is left.
#[test]
fn remove_deletes_the_row() {
    let dir = tree("ql-row-remove");
    let (mut app, _env) = app("ql-row-remove", &dir);
    seed(&mut app, "Quick Xterm", "/usr/bin/xterm");
    let mut harness = drawer_harness(app);

    let (_edit, remove) = hover_row(&mut harness, "Quick Xterm");
    click_at(&mut harness, remove);

    assert!(stored(&harness).is_empty(), "the row survived its `×`");
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        0,
        "and the drawer stopped drawing it"
    );
    assert!(
        harness
            .state()
            .notices
            .queued()
            .iter()
            .any(|n| n.text == "quick launch removed — 0 row(s)"),
        "the toast is not in the favourites' voice: {:?}",
        harness
            .state()
            .notices
            .queued()
            .iter()
            .map(|n| n.text.clone())
            .collect::<Vec<_>>()
    );
}

/// A folded QUICK LAUNCH section draws its rows nowhere (the general fold case is stage 3's;
/// this pins only that *quick* rows obey it).
#[test]
fn a_folded_section_draws_no_rows() {
    let dir = tree("ql-row-folded");
    let (mut app, _env) = app("ql-row-folded", &dir);
    seed(&mut app, "Quick Xterm", "/usr/bin/xterm");
    let mut harness = drawer_harness(app);
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        1,
        "unfolded to start"
    );

    let header = harness.get_by_label("QUICK LAUNCH").rect().center();
    click_at(&mut harness, header);
    assert!(
        harness.state().model.left_sections.quick_launch,
        "the header click folded Quick Launch"
    );
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        0,
        "the folded section draws its rows nowhere"
    );
}

/// Saving into a folded section used to report “saved (N total)” and draw nothing — the row was
/// in the config, invisible under a header the toast never mentioned. Both doors now unfold:
/// the section's `+` (the shell knows which section it is opening a card for) and a successful
/// Save (a row the user just wrote is a row they want to see). Folded, added through the `+`,
/// saved — the row must be drawn with no second click anywhere.
#[test]
fn saving_unfolds_the_section_so_the_new_row_is_visible() {
    let dir = tree("ql-row-fold-save");
    let (mut app, _env) = app("ql-row-fold-save", &dir);
    // Folded before the frame exists — the same answer the header's click gives (the click
    // itself is `a_folded_section_draws_no_rows`'s subject); what is under test here is what
    // the card's two doors do to it.
    app.model.left_sections.quick_launch = true;
    let mut harness = drawer_harness(app);
    assert_eq!(
        drawer_nodes(&harness, "No quick launch"),
        0,
        "the folded section does not even draw its empty note"
    );

    // The `+` of a folded section still answers — the header is drawn either way — and pressing
    // it unfolds before the card is even opened.
    let plus = add_button(&harness, DrawerSection::QuickLaunch);
    click_at(&mut harness, plus);
    assert!(
        !harness.state().model.left_sections.quick_launch,
        "the `+` opened its card without unfolding the section it lives in"
    );

    let program = dir.join("bin").join("ql-xterm.sh");
    save_card(&mut harness, "Quick Xterm", &program.to_string_lossy());
    // Folded again behind the scenes? No — and even a fold that arrived between the `+` and the
    // Save is undone by the Save itself; that is the second door, and the one that matters for
    // a card opened from elsewhere.
    assert!(
        !harness.state().model.left_sections.quick_launch,
        "the Save left the section folded — the toast promised a row the drawer hides"
    );
    assert_eq!(
        drawer_nodes(&harness, "Quick Xterm"),
        1,
        "the saved row is drawn without a second click"
    );
}

/// A quick row's path is a program, not a directory: the right-click folder menu must NOT appear
/// — and, like every right-click, the row neither runs nor navigates.
#[test]
fn right_clicking_a_quick_row_opens_no_folder_menu() {
    let dir = tree("ql-row-right");
    let program = dir.join("bin").join("ql-xterm.sh");
    let path = program.to_string_lossy().into_owned();
    let (mut app, env) = app("ql-row-right", &dir);
    seed(&mut app, "Quick Xterm", &path);
    let mut harness = drawer_harness(app);
    let shown = shown_dir_of(&harness);

    let at = row_rect(&mut harness, "Quick Xterm").center();
    right_click(&mut harness, at);
    assert!(
        harness.state().menu.is_none(),
        "a quick row opened the folder menu its path has no folder to belong to"
    );
    assert!(
        env.execs().is_empty(),
        "a right-click ran the program: {:?}",
        env.execs()
    );
    assert_eq!(
        shown_dir_of(&harness),
        shown,
        "a right-click never navigates"
    );
}

/// The pane's own directory — the thing a right-click must leave exactly where it was.
fn shown_dir_of(harness: &Harness<'static, ZenApp>) -> Option<FsPath> {
    harness
        .state()
        .model
        .panes
        .get(&PaneSlot::Left)
        .and_then(|pane| pane.active_tab())
        .map(|tab| tab.path.clone())
}

// ------------------------------------------------------------------------------- pixel plumbing

// The pointer-drag and the pixel probes (`common::drag`, `common::ink_in`, `common::render_or_skip`)
// are shared with `tests/row_drag.rs` and `tests/drag_drop.rs`, so the "is the glyph painted" rule
// means the same thing in every suite.

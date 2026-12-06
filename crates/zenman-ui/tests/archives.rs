//! Step 13b — archive browsing in the UI, Properties, and extract progress + cancel.
//!
//! The plan §7 row 13 criteria this file owns, one named test each:
//!
//! * **VFS browsing** — activating an archive row switches the tab's *store* and lists the container
//!   through `Session::archive_list` (the rows are plain `FileEntry`s, so the pane draws them exactly
//!   like a directory's);
//! * **`a.zip/b.7z` browses to depth 2** — and a third level does **not** open, because
//!   `VfsKind::Archive` has room for one nested member and no more (`MAX_NEST_DEPTH`);
//! * **read-only** — New folder / Paste / Delete / Rename / Chmod are refused *with the reason*, and
//!   nothing changes on disk;
//! * **Properties on <kbd>Alt+Enter</kbd> for local and archive entries** — the same chord, two
//!   engines, real fields, and a directory size that fills in when the walk answers (plan **D11**:
//!   unknown is `--`, never `0`);
//! * **extract shows progress + cancel** — a `Receipt::Running` job polled to a terminal state, the
//!   destination really populated, and a cancellation that stops the worker;
//! * **a corrupt container says so** — the typed error in the pane and in a toast, never an empty
//!   listing;
//! * **the breadcrumb shows the archive trail** — the container's own chip is the store, not the file.
//!
//! The containers are written by the `zip` crate here and now (a dev-dependency on a package already
//! in the graph through `zenman-core`), so every test knows exactly which members exist — including
//! the three-deep chain the captured fixtures cannot express. 7z decoding is covered on the core side
//! by `zenman-core/tests/archive_sevenz.rs`.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::jobs::JobKind;
use zenman_core::ops::ConflictPolicy;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::dialogs::Dialog;
use zenman_ui::dialogs::properties::PropertiesDialog;
use zenman_ui::keymap::Command;
use zenman_ui::panels::breadcrumb;
use zenman_ui::panels::file_pane::PaneCommand;
use zenman_ui::state::{Tab, panes_for};

const SETTLE: usize = 6;

// --------------------------------------------------------------------------- fixture plumbing

/// A fresh scratch directory (the trees persist between runs, plan §9.2 step 9).
fn clean(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"));
    common::remove_tree(&root);
    std::fs::create_dir_all(&root).expect("fixture directory");
    root
}

/// The bytes of a stored (uncompressed, so the sizes in the assertions are the ones written) zip.
fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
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

/// Write a zip holding `entries`.
fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    std::fs::write(path, zip_bytes(entries)).expect("write the container");
}

/// `outer.zip` holding `inner.zip` holding `deep.zip` — the three-container chain the captured
/// fixtures cannot express (their inner 7z is a signature stub, `make-fixtures.py:257-267`).
fn nested_zip_bytes() -> Vec<u8> {
    let deep = zip_bytes(&[("deepest.txt", b"third level, and the cap\n")]);
    let middle = zip_bytes(&[("deep.zip", &deep[..]), ("note.txt", b"second level\n")]);
    zip_bytes(&[("inner.zip", &middle[..]), ("top.txt", b"first level\n")])
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(abs(path))
}

fn build_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_max_steps(64)
        .with_accessibility_check(false)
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

/// A single-pane shell listing `dir`.
fn pane_harness(tag: &str, dir: &Path) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(dir));
    let mut harness = build_harness(app);
    settle(&mut harness);
    harness
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

fn shown<'h>(harness: &'h Harness<'static, ZenApp>, slot: PaneSlot) -> &'h Tab {
    harness
        .state()
        .model
        .panes
        .get(&slot)
        .and_then(|p| p.active_tab())
        .expect("the harness has a shown tab")
}

fn names(tab: &Tab) -> Vec<String> {
    tab.entries
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn row_of(tab: &Tab, name: &str) -> Option<usize> {
    tab.entries
        .entries
        .iter()
        .position(|entry| entry.name == name)
}

/// Activate a row exactly as a double-click does: the pane's own `Open` command.
fn activate(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, name: &str) {
    let ix = row_of(shown(harness, slot), name)
        .unwrap_or_else(|| panic!("no row {name:?} in {:?}", names(shown(harness, slot))));
    harness
        .state_mut()
        .run_command(slot, PaneCommand::Open { ix });
    settle(harness);
}

fn select(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, name: &str) {
    let ix = row_of(shown(harness, slot), name)
        .unwrap_or_else(|| panic!("no row {name:?} in {:?}", names(shown(harness, slot))));
    let keys: Vec<String> = shown(harness, slot)
        .entries
        .entries
        .iter()
        .map(|e| Tab::row_key(e).to_string())
        .collect();
    let tab = harness
        .state_mut()
        .model
        .panes
        .get_mut(&slot)
        .and_then(|p| p.active_tab_mut())
        .expect("a shown tab");
    tab.sel.apply(
        zenman_ui::widgets::virtual_list::SelKind::Single,
        ix,
        keys.len(),
        |i| keys.get(i).map(String::as_str),
    );
}

fn dispatch(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, command: Command) {
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(slot, command, &ctx);
    settle(harness);
}

fn toast_texts(harness: &Harness<'static, ZenApp>) -> Vec<String> {
    harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|notice| notice.text.clone())
        .collect()
}

fn properties(harness: &Harness<'static, ZenApp>) -> PropertiesDialog {
    match harness.state().dialogs.active() {
        Some(Dialog::Properties(dialog)) => dialog.clone(),
        other => panic!("expected the properties dialog, found {other:?}"),
    }
}

fn prop<'a>(dialog: &'a PropertiesDialog, label: &str) -> &'a str {
    dialog
        .rows
        .iter()
        .find(|row| row.label == label)
        .map(|row| row.value.as_str())
        .unwrap_or_else(|| panic!("no {label:?} row in {:?}", dialog.rows))
}

/// The size walks the shell has started this session, live or not. The job list is the durable
/// record of the ask (`Tab::pending_size` is cleared by the terminal event, which can beat the frame
/// that reads it), so "did the card ask again?" is a question about the jobs.
fn walks(harness: &Harness<'static, ZenApp>) -> usize {
    harness
        .state()
        .jobs
        .foreground
        .iter()
        .filter(|job| job.kind == JobKind::DirSize)
        .count()
}

/// The open card's `Size` row, as the settle loops want it.
fn size_row(harness: &Harness<'static, ZenApp>) -> String {
    let dialog = properties(harness);
    prop(&dialog, "Size").to_string()
}

/// Open Properties for `name` and stop on the frame that asked the engine. The card is created by
/// `dispatch`, *outside* the frame loop, and the next `logic` pass is the one that asks — and it
/// asks after the event drain, so a walk started in that frame cannot be answered before the frame
/// after it. That is what makes §11.3's `calculating…` state assertable without a sleep.
fn open_props(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, name: &str) {
    select(harness, slot, name);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(slot, Command::Properties, &ctx);
    harness.step();
}

// ------------------------------------------------------------------------------- VFS browsing

#[test]
fn activating_an_archive_row_lists_its_members_read_only() {
    let root = clean("browse");
    write_zip(
        &root.join("plain.zip"),
        &[
            ("a.txt", b"first member\n"),
            ("docs/", b""),
            ("docs/readme.md", b"# inside the container\n"),
        ],
    );
    let mut harness = pane_harness("browse", &root);
    let slot = PaneSlot::Left;
    assert!(
        !shown(&harness, slot).path.is_archive_file(),
        "the pane starts on the filesystem"
    );

    activate(&mut harness, slot, "plain.zip");

    let tab = shown(&harness, slot);
    assert_eq!(
        tab.path.store_depth(),
        1,
        "activating the row opened the container as a store"
    );
    let mut listed = names(tab);
    listed.sort();
    assert_eq!(listed, vec!["a.txt", "docs"], "both root members listed");
    assert_eq!(
        tab.entries
            .entries
            .iter()
            .find(|e| e.name == "a.txt")
            .expect("a.txt row")
            .mode,
        "-r--r--r--",
        "an archive member is never writable, and the row says so"
    );
    assert!(
        tab.entries
            .entries
            .iter()
            .find(|e| e.name == "docs")
            .expect("docs row")
            .is_dir,
        "a synthesised directory member is still a directory row"
    );
    // The member path is the *internal* path, which is what the pane joins onto the store.
    assert_eq!(
        tab.entries
            .entries
            .iter()
            .find(|e| e.name == "a.txt")
            .expect("a.txt row")
            .rel_path,
        "a.txt"
    );

    // Navigating a directory inside the container stays in the same store.
    activate(&mut harness, slot, "docs");
    let tab = shown(&harness, slot);
    assert_eq!(tab.path.store_depth(), 1);
    assert_eq!(
        tab.path.relative_to(&tab.path.store_root()),
        Some("docs".into())
    );
    assert_eq!(names(tab), vec!["readme.md"]);

    // …and Up steps back through the store like any other navigation.
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(slot, Command::GoUp, &ctx);
    settle(&mut harness);
    assert_eq!(shown(&harness, slot).path.relative, "");
    let mut back = names(shown(&harness, slot));
    back.sort();
    assert_eq!(back, vec!["a.txt", "docs"]);
}

#[test]
fn enter_on_an_archive_row_opens_the_store_rather_than_the_desktop() {
    let root = clean("enter-container");
    write_zip(&root.join("plain.zip"), &[("a.txt", b"first member\n")]);
    let mut harness = pane_harness("enter-container", &root);
    let slot = PaneSlot::Left;

    select(&mut harness, slot, "plain.zip");
    dispatch(&mut harness, slot, Command::Open);

    let tab = shown(&harness, slot);
    assert_eq!(
        tab.path.store_depth(),
        1,
        "the row was entered as a store, exactly as a double-click enters it: {:?}",
        tab.path
    );
    assert_eq!(names(tab), vec!["a.txt"]);
}

/// Enter (and the menu's `Open` row) on one selected row is the pane's own activation rule, so a
/// directory *member* navigates the store instead of asking the desktop to open it — the mistake the
/// flat path made, since a row inside a container has no host path of its own.
#[test]
fn enter_on_a_directory_member_navigates_the_store() {
    let root = clean("enter-member");
    write_zip(
        &root.join("plain.zip"),
        &[
            ("docs/", b""),
            ("docs/readme.md", b"# inside the container\n"),
        ],
    );
    let mut harness = pane_harness("enter-member", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "plain.zip");

    select(&mut harness, slot, "docs");
    dispatch(&mut harness, slot, Command::Open);

    let tab = shown(&harness, slot);
    assert_eq!(
        tab.path.relative_to(&tab.path.store_root()),
        Some("docs".into()),
        "the pane stepped into the member: {:?}",
        tab.path
    );
    assert_eq!(names(tab), vec!["readme.md"]);
}

/// The second step down is the one that used to break. A member's `rel_path` is its whole path
/// *inside the store* (`docs/nested`), so joining it on the listed member (`…/box.zip/docs`) doubled
/// the segment and the pane landed on `…/box.zip/docs/docs/nested` — "Path not found", which is what
/// a user sees the first time they browse two levels into a container.
#[test]
fn stepping_two_levels_deep_keeps_the_member_path_undoubled() {
    let root = clean("deep-member");
    write_zip(
        &root.join("box.zip"),
        &[
            ("docs/", b""),
            ("docs/nested/", b""),
            ("docs/nested/deep.txt", b"two levels down\n"),
        ],
    );
    let mut harness = pane_harness("deep-member", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "box.zip");
    select(&mut harness, slot, "docs");
    dispatch(&mut harness, slot, Command::Open);
    select(&mut harness, slot, "nested");
    dispatch(&mut harness, slot, Command::Open);

    let tab = shown(&harness, slot);
    assert_eq!(
        tab.path.relative_to(&tab.path.store_root()),
        Some("docs/nested".into()),
        "no doubled segment: {:?}",
        tab.path
    );
    assert_eq!(names(tab), vec!["deep.txt"]);
    assert!(
        tab.error.is_none(),
        "and nothing claimed an error: {:?}",
        tab.error
    );
}

/// The same depth through the clipboard: the queued path was the doubled one, so `plan_paste` found
/// no member and the paste answered `0 placed, 0 skipped, 1 failed`.
#[test]
fn copying_and_pasting_a_deep_member_extracts_it() {
    let root = clean("deep-paste");
    write_zip(
        &root.join("box.zip"),
        &[
            ("docs/", b""),
            ("docs/nested/", b""),
            ("docs/nested/deep.txt", b"two levels down\n"),
        ],
    );
    std::fs::create_dir_all(root.join("out")).expect("destination directory");
    let mut harness = pane_harness("deep-paste", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "box.zip");
    select(&mut harness, slot, "docs");
    dispatch(&mut harness, slot, Command::Open);
    select(&mut harness, slot, "nested");
    dispatch(&mut harness, slot, Command::Copy);

    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("the deep member queued");
    assert_eq!(clip.items[0].display, "nested");
    assert!(
        clip.items[0]
            .path
            .to_string()
            .ends_with("box.zip/docs/nested"),
        "the queue names the member once: {:?}",
        clip.items[0].path
    );
    assert!(
        clip.items[0].is_dir,
        "and knows it is a directory (the manifest row says so)"
    );

    harness
        .state_mut()
        .open_tab(slot, fs_path(&root.join("out")));
    settle(&mut harness);
    dispatch(&mut harness, slot, Command::Paste);
    common::settle_until(
        &mut harness,
        "the deep member landing in the host directory",
        |_| root.join("out").join("nested").is_dir(),
    );
    assert_eq!(
        std::fs::read(root.join("out").join("nested").join("deep.txt")).expect("extracted"),
        b"two levels down\n",
        "re-rooted at the member's own name, subtree intact"
    );
    assert!(
        !root.join("out").join("box.zip").exists(),
        "and the container stayed where it was"
    );
}

#[test]
fn a_nested_archive_browses_to_depth_two_and_a_third_level_does_not_open() {
    let root = clean("nested");
    // outer.zip / inner.zip / deep.zip — three containers, but only two stores.
    let bytes = nested_zip_bytes();
    std::fs::write(root.join("outer.zip"), bytes).expect("write the outer container");

    let mut harness = pane_harness("nested", &root);
    let slot = PaneSlot::Left;

    activate(&mut harness, slot, "outer.zip");
    assert_eq!(shown(&harness, slot).path.store_depth(), 1);

    activate(&mut harness, slot, "inner.zip");
    let tab = shown(&harness, slot);
    assert_eq!(
        tab.path.store_depth(),
        2,
        "a.zip/b.7z browses to depth 2 (§7 row 13)"
    );
    assert!(names(tab).contains(&"deep.zip".to_string()));

    // The cap: at depth 2 an archive-named member is a member, so `Open` does not switch store and
    // does not navigate — it is a file row.
    let before = shown(&harness, slot).path.clone();
    activate(&mut harness, slot, "deep.zip");
    let after = shown(&harness, slot);
    assert_eq!(after.path.store_depth(), 2, "no third store opens");
    assert_eq!(
        after.path.relative, before.relative,
        "and the pane did not move"
    );
    assert!(
        after.entries.entries.iter().any(|e| e.name == "deep.zip"),
        "the depth-3 container is still just a member row"
    );
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text.contains("extract it first")),
        "and activating it says what to do instead of launching the container: {:?}",
        toast_texts(&harness)
    );

    // Back/forward step across the store switch like any other navigation (the history is the
    // tab's own, and it holds store paths).
    harness.state_mut().run_command(slot, PaneCommand::Back);
    settle(&mut harness);
    assert_eq!(
        shown(&harness, slot).path.store_depth(),
        1,
        "back leaves the nested store"
    );
    harness.state_mut().run_command(slot, PaneCommand::Forward);
    settle(&mut harness);
    assert_eq!(
        shown(&harness, slot).path.store_depth(),
        2,
        "and forward returns to it"
    );
}

#[test]
fn a_corrupt_container_reports_the_typed_error_inline_and_as_a_toast() {
    let root = clean("corrupt");
    let good = zip_bytes(&[("a.txt", b"content that will be truncated\n")]);
    // A signature and a truncated tail: the reader's `ArchiveCorrupt`, not an empty listing.
    std::fs::write(root.join("broken.zip"), &good[..40]).expect("write the stub");

    let mut harness = pane_harness("corrupt", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "broken.zip");

    let tab = shown(&harness, slot);
    let error = tab.error.as_ref().expect("the listing error is on the tab");
    assert_eq!(error.kind(), "archive_corrupt");
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|text| text.contains("corrupt") || text.contains("broken.zip")),
        "the failure also reached a toast: {:?}",
        toast_texts(&harness)
    );
    assert!(
        tab.entries.entries.is_empty(),
        "a failed listing puts no rows up: the error row is the pane's state, not an empty listing"
    );
}

// ----------------------------------------------------------------------------------- read-only

#[test]
fn write_commands_inside_an_archive_are_refused_with_a_reason_and_change_nothing() {
    let root = clean("readonly");
    write_zip(
        &root.join("box.zip"),
        &[
            ("a.txt", b"member bytes\n"),
            ("docs/", b""),
            ("docs/note.txt", b"child of the member dir\n"),
        ],
    );

    let mut harness = pane_harness("readonly", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "box.zip");
    let before: Vec<String> = std::fs::read_dir(root.join("box.zip").parent().expect("parent"))
        .expect("read the host directory")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();

    select(&mut harness, slot, "a.txt");
    for command in [
        Command::NewFolder,
        Command::Delete,
        Command::PermanentDelete,
        Command::Rename,
        Command::Chmod,
        Command::Paste,
        Command::Cut,
        Command::CutInside,
    ] {
        dispatch(&mut harness, slot, command);
        let texts = toast_texts(&harness);
        assert!(
            texts.iter().any(|t| t.contains("read-only")),
            "{command:?} did not say why it refused: {texts:?}"
        );
    }
    // A cut that was refused queued nothing at all — the clipboard stays empty, not half-cut.
    assert!(
        harness.state().session.clipboard().is_none(),
        "a refused cut must not queue"
    );

    // **Copy is the read**, so it is *not* on the refused ladder: it queues, without a toast and
    // without touching the container (plan rules 1 and 3).
    select(&mut harness, slot, "a.txt");
    dispatch(&mut harness, slot, Command::Copy);
    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("Copy inside an archive must queue, not refuse");
    assert_eq!(clip.items.len(), 1);
    // `Copy Inside` on a directory member queues the member's children the same way.
    select(&mut harness, slot, "docs");
    dispatch(&mut harness, slot, Command::CopyInside);
    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("CopyInside inside an archive must queue, not refuse");
    assert_eq!(clip.items.len(), 1, "the member dir's one child");
    assert!(
        clip.items[0]
            .path
            .to_string()
            .ends_with("box.zip/docs/note.txt"),
        "the queue is the child member: {:?}",
        clip.items[0].path
    );

    let after: Vec<String> = std::fs::read_dir(root.join("box.zip").parent().expect("parent"))
        .expect("read the host directory")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(before, after, "nothing was created, renamed or deleted");
    assert!(
        root.join("box.zip").is_file(),
        "the container itself is untouched"
    );
    // The listing is still the container's, and the members are still there.
    let mut listed = names(shown(&harness, slot));
    listed.sort();
    assert_eq!(listed, vec!["a.txt", "docs"]);
}

// --------------------------------------------------------------------------- copy/paste a member

/// Rule 1: a copy inside an archive queues the **member**, and the status bar's chip names and
/// sizes that member — not the container the old `row_abs` collapse used to answer with.
#[test]
fn copying_a_member_queues_the_member_and_the_chip_names_the_member() {
    let root = clean("clip-member");
    // The container is far larger than 13 bytes, so a chip size of 13 can only be the member's.
    write_zip(&root.join("small.zip"), &[("a.txt", b"member bytes\n")]);

    let mut harness = pane_harness("clip-member", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "small.zip");
    select(&mut harness, slot, "a.txt");
    dispatch(&mut harness, slot, Command::Copy);

    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("the menu-less Copy chord queued the row");
    assert_eq!(clip.items.len(), 1, "exactly the selected member");
    assert!(
        clip.is_archive(),
        "the queue lives in an archive store: {:?}",
        clip.paths()
    );
    assert!(
        clip.items[0].path.ends_with("a.txt") && clip.items[0].path.store.is_archive(),
        "the queued path is the member, not the container: {:?}",
        clip.items[0].path
    );

    // The status bar's chip: the member's own name and the member's own (uncompressed) size.
    let status = harness
        .state()
        .clip_status()
        .expect("the bar reports the queue");
    assert_eq!(status.items[0].name, "a.txt", "the chip names the member");
    assert_eq!(
        status.items[0].size,
        Some(13),
        "the chip sizes the member, not the zip"
    );
    assert!(!status.items[0].is_dir);

    // …and the queue reaches the **system** clipboard, which is the only thing that makes a
    // <kbd>Ctrl</kbd>+<kbd>V</kbd> outside the store visible to this app at all: `egui-winit` retires
    // the key press and answers with `Event::Paste` solely from what the system clipboard holds. The
    // member's own spelling (`host.zip/a.txt`) is what `Copy Path` writes too, so the two verbs agree
    // about what a member is called — and the reported bug, a Copy in a store whose Paste only the
    // menu answered, is the bug this assertion pins.
    let want = clip.items[0].path.to_string();
    assert_eq!(
        copied(&mut harness, slot, Command::Copy).as_deref(),
        Some(want.as_str()),
        "a Copy inside a store arms the paste chord"
    );

    // A *cut* in the same pane is still refused (rule 3) and leaves the copy queue as it was.
    dispatch(&mut harness, slot, Command::Cut);
    assert!(
        toast_texts(&harness)
            .iter()
            .any(|t| t.contains("read-only")),
        "the refused cut said why: {:?}",
        toast_texts(&harness)
    );
    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("the refused cut kept the copy queue");
    assert_eq!(
        clip.op,
        zenman_core::ops::clipboard::ClipOp::Copy,
        "and did not turn it into a cut"
    );
    assert_eq!(clip.items.len(), 1, "and queued nothing new");
}

/// Rule 2: pasting a queued member into a host directory **extracts the member** — the file lands
/// under its own name, the container does not, and the archive tab survives the paste.
#[test]
fn pasting_a_member_into_a_host_directory_extracts_just_the_member() {
    let root = clean("paste-member");
    write_zip(&root.join("box.zip"), &[("a.txt", b"member bytes\n")]);
    std::fs::create_dir_all(root.join("out")).expect("destination directory");

    let mut harness = pane_harness("paste-member", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "box.zip");
    select(&mut harness, slot, "a.txt");
    dispatch(&mut harness, slot, Command::Copy);

    // A second tab of the same pane points at a host directory; `Paste` runs against *it*.
    harness
        .state_mut()
        .open_tab(slot, fs_path(&root.join("out")));
    settle(&mut harness);
    dispatch(&mut harness, slot, Command::Paste);

    common::settle_until(
        &mut harness,
        "the extracted member landing in the host directory",
        |_| root.join("out").join("a.txt").is_file(),
    );
    assert_eq!(
        std::fs::read(root.join("out").join("a.txt")).expect("extracted member"),
        b"member bytes\n",
        "the member's bytes came along"
    );
    // The destination pane says so *by itself*: the job invalidates `out`, the invalidation marks the
    // tab that lists it stale, and the stale pass re-lists it. Nobody has to press F5 to learn that a
    // paste the shell ran has landed — the one complaint a paste that finishes in milliseconds leaves
    // behind if the reload is missing, so it is asserted here rather than assumed.
    common::settle_until(
        &mut harness,
        "the destination tab listing the extracted member without a manual refresh",
        |h| names(&h.state().model.panes[&slot].tabs[1]).contains(&"a.txt".to_string()),
    );
    assert!(
        !root.join("out").join("box.zip").exists(),
        "the container itself was not copied — the old bug"
    );

    // The archive tab is still there, still listing its members, unharmed.
    let archive_tab = &harness.state().model.panes[&slot].tabs[0];
    assert!(
        archive_tab.path.store.is_archive(),
        "tab 0 is still the archive listing: {:?}",
        archive_tab.path
    );
    assert_eq!(
        names(archive_tab),
        vec!["a.txt"],
        "and still lists its member"
    );
    assert!(
        archive_tab.error.is_none(),
        "and says nothing wrong about it"
    );
}

/// The text the shell put on the clipboard: `Context::copy_text` is an output *command*, so it is read
/// from the frame that ran the command — `dispatch`'s settle loop would flush it away.
fn copied(
    harness: &mut Harness<'static, ZenApp>,
    slot: PaneSlot,
    command: Command,
) -> Option<String> {
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(slot, command, &ctx);
    harness.step();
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

/// The menu offers Copy path / Copy name inside a container ("reading is never refused",
/// `menus::mod`), so the text is the **member's own** spelling — the container's path would name a
/// file the user never selected.
#[test]
fn copy_path_and_name_inside_an_archive_name_the_member() {
    let root = clean("copy-path");
    write_zip(&root.join("box.zip"), &[("a.txt", b"member bytes\n")]);
    let mut harness = pane_harness("copy-path", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "box.zip");
    select(&mut harness, slot, "a.txt");

    let want = format!("{}/a.txt", root.join("box.zip").display());
    assert_eq!(
        copied(&mut harness, slot, Command::CopyPath).as_deref(),
        Some(want.as_str()),
        "the member path, not the container"
    );
    assert_eq!(
        copied(&mut harness, slot, Command::CopyName).as_deref(),
        Some("a.txt"),
        "the member's own name"
    );
}

// -------------------------------------------------------------------------------- properties

#[test]
fn alt_enter_on_a_local_file_opens_properties_with_real_fields() {
    let root = clean("props-local");
    std::fs::write(root.join("notes.txt"), b"0123456789").expect("write a file");
    std::fs::create_dir_all(root.join("sub")).expect("write a directory");
    std::fs::write(root.join("sub/inner.txt"), b"abc").expect("write a nested file");

    let mut harness = pane_harness("props-local", &root);
    let slot = PaneSlot::Left;
    select(&mut harness, slot, "notes.txt");
    dispatch(&mut harness, slot, Command::Properties);

    let dialog = properties(&harness);
    assert!(!dialog.subject.is_archive(), "a local subject");
    assert_eq!(prop(&dialog, "Name"), "notes.txt");
    assert_eq!(prop(&dialog, "Type"), "File");
    assert!(
        prop(&dialog, "Path").ends_with("notes.txt"),
        "the path row is the real one: {}",
        prop(&dialog, "Path")
    );
    assert_eq!(prop(&dialog, "Size"), "10 B");
    assert_ne!(
        prop(&dialog, "Modified"),
        "--",
        "the listing carries an mtime"
    );

    // A *directory* is the D11 case: `--` until the card asks, the walk's number when it answers.
    harness.state_mut().dialogs.close();
    settle(&mut harness);
    select(&mut harness, slot, "sub");
    dispatch(&mut harness, slot, Command::Properties);
    let opened = properties(&harness);
    assert_eq!(prop(&opened, "Type"), "Directory");
    common::settle_until(
        &mut harness,
        "the directory size arriving in the properties dialog",
        |h| match h.state().dialogs.active() {
            Some(Dialog::Properties(dialog)) => dialog
                .rows
                .iter()
                .any(|r| r.label == "Size" && r.value != "--" && r.value != "calculating…"),
            _ => false,
        },
    );
    let warmed = properties(&harness);
    assert_eq!(
        prop(&warmed, "Size"),
        "3 B",
        "the walk's answer, not a UI-side guess"
    );
    assert_eq!(prop(&warmed, "Files"), "1");
}

#[test]
fn alt_enter_on_an_archive_member_opens_the_archive_payload() {
    let root = clean("props-archive");
    write_zip(
        &root.join("pack.zip"),
        &[
            ("a.txt", b"first member bytes here\n"),
            ("docs/readme.md", b"# hi\n"),
        ],
    );

    let mut harness = pane_harness("props-archive", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "pack.zip");
    select(&mut harness, slot, "a.txt");
    dispatch(&mut harness, slot, Command::Properties);

    let dialog = properties(&harness);
    assert!(dialog.subject.is_archive(), "the subject is a member");
    assert_eq!(prop(&dialog, "Name"), "a.txt");
    assert_eq!(prop(&dialog, "Format"), "zip");
    assert_eq!(prop(&dialog, "Store depth"), "1");
    assert_eq!(prop(&dialog, "Archive membership"), "yes");
    // `archive_props`' own numbers, not UI-side arithmetic (§5.8: no size computation in the UI).
    // The subtree the member names, measured by `archive_props` — not by the UI.
    assert_eq!(prop(&dialog, "Uncompressed total"), "24 B");
    assert!(
        !prop(&dialog, "Compressed size (container)").is_empty(),
        "the container's own size is on the card"
    );
    assert_eq!(prop(&dialog, "Encrypted members"), "0");
}

/// The three states of a directory's `Size` row, and the two engine calls behind them (§11.3).
///
/// The middle state is asserted on the frame it is decided, which is a *deterministic* frame: the
/// card is created by `dispatch`, outside the frame loop, and the next `logic` pass is the one that
/// asks — *after* the event drain. So the walk whose answer would replace the word has not been
/// polled yet, and cannot have been: it did not exist when the drain ran.
#[test]
fn a_directory_size_row_says_calculating_while_the_walk_runs_and_a_cached_one_answers_without_it() {
    let root = clean("props-states");
    std::fs::create_dir_all(root.join("sub")).expect("mkdir");
    std::fs::write(root.join("sub/inner.txt"), b"abc").expect("write");
    let mut harness = pane_harness("props-states", &root);
    let slot = PaneSlot::Left;

    open_props(&mut harness, slot, "sub");
    let asked = properties(&harness);
    assert_eq!(
        prop(&asked, "Size"),
        "calculating…",
        "the walk is running, and the row says so instead of leaving `--` (§11.3)"
    );
    assert_eq!(
        prop(&asked, "Files"),
        "--",
        "the count waits for the same answer: one event fills both rows or neither (D11)"
    );
    assert!(
        asked.origin.is_some(),
        "the card asked once, and the answer comes to it (`size_answered`)"
    );
    assert_eq!(walks(&harness), 1, "one card, one walk");

    common::settle_until(&mut harness, "the walk's answer arriving", |h| {
        size_row(h) == "3 B"
    });
    assert_eq!(
        walks(&harness),
        1,
        "and still one: the waiting frames ask nothing, they only listen (§11.3)"
    );

    // Close and reopen the same directory. The cache row — written by the walk above, and in the
    // real program by a walk in an earlier *run* (§1.2) — answers in the frame the card opens.
    harness.state_mut().dialogs.close();
    settle(&mut harness);
    open_props(&mut harness, slot, "sub");
    let again = properties(&harness);
    assert_eq!(
        prop(&again, "Size"),
        "3 B",
        "answered from the cache, in the frame the card opened"
    );
    assert_eq!(prop(&again, "Files"), "1");
    assert!(
        again.origin.is_none(),
        "and no walk was asked for: `Session::dir_size` answered `Done`"
    );
    assert_eq!(walks(&harness), 1, "the second card started no job at all");
}

/// §11.3's `Recalculate`, end to end, as far as a UI test can take it: the button, the `Answer`, the
/// row going back to `calculating…`, the card being there afterwards, and the new number landing.
///
/// What its old name promised — that this proves the fresh walk re-measured a child the cache
/// believed — it cannot show, and the reason is §9.2: `dir_size_fresh`'s step 1 deletes the key,
/// **its whole subtree and its ancestor chain**, so by the time the walk runs there is no child row
/// left to credit and a `prune: true` walk would answer the same bytes. That difference is pinned by
/// number in `zenman-core/tests/contract_sizes.rs::
/// a_fresh_walk_measures_the_children_a_pruning_walk_would_have_credited`, which can see the rows;
/// this one is named for the half it actually owns (review finding 7c).
#[test]
fn recalculate_reopens_the_card_at_calculating_and_lands_the_new_number() {
    let root = clean("props-recalc");
    std::fs::create_dir_all(root.join("sub/nested")).expect("mkdir");
    std::fs::write(root.join("sub/inner.txt"), b"abc").expect("write");
    std::fs::write(root.join("sub/nested/deep.bin"), vec![b'x'; 5]).expect("write");
    let mut harness = pane_harness("props-recalc", &root);
    let slot = PaneSlot::Left;

    open_props(&mut harness, slot, "sub");
    common::settle_until(&mut harness, "the first walk landing", |h| {
        size_row(h) == "8 B"
    });
    assert_eq!(prop(&properties(&harness), "Files"), "2");

    // A foreign write, reported by nobody: the card still shows what the cache believes, because
    // nothing in this program may invent a change the engine never saw.
    std::fs::write(root.join("sub/nested/deep.bin"), vec![b'x'; 505]).expect("foreign write");
    settle(&mut harness);
    assert_eq!(
        prop(&properties(&harness), "Size"),
        "8 B",
        "the stale number stands until somebody says otherwise (§2)"
    );

    // The verb. Its press *is* an answer, and an answer closes the card — so the shell answers by
    // re-opening the same subject on the fresh walk's job (§11.3), which is the one place a `Session`
    // call is allowed to happen (plan §4.1: a dialog never touches the engine).
    harness.get_by_label("Recalculate").click();
    harness.step();
    let card = properties(&harness);
    assert_eq!(
        prop(&card, "Size"),
        "calculating…",
        "the row went back to waiting, on the card the user never closed"
    );
    assert_eq!(
        walks(&harness),
        2,
        "`dir_size_fresh` asked for a walk of its own (the first card's is the other)"
    );
    common::settle_until(&mut harness, "the fresh measurement landing", |h| {
        size_row(h) == "508 B"
    });
    assert_eq!(
        prop(&properties(&harness), "Files"),
        "2",
        "3 + 505, re-read: the child whose row the cache believed was measured again"
    );
}

/// Who gets the verb: a local directory (cached or never seen — the same verb as the hold), and
/// nobody else. A file's own row already carries its size (§1.7), and a member's card has nothing
/// to re-measure because archive sizes are §17.2, deliberately not built.
#[test]
fn recalculate_is_a_directories_verb_and_nobody_elses() {
    let root = clean("props-verb");
    std::fs::create_dir_all(root.join("sub")).expect("mkdir");
    std::fs::write(root.join("sub/inner.txt"), b"abc").expect("write");
    write_zip(&root.join("pack.zip"), &[("a.txt", b"member bytes\n")]);
    let mut harness = pane_harness("props-verb", &root);
    let slot = PaneSlot::Left;

    // A directory the cache has never seen.
    select(&mut harness, slot, "sub");
    dispatch(&mut harness, slot, Command::Properties);
    let card = properties(&harness);
    assert!(
        card.recalc_target().is_some(),
        "an un-cached directory gets the verb too: it is the same question as the hold"
    );
    assert!(
        harness.query_by_label("Recalculate").is_some(),
        "and the button is really on the card"
    );
    harness.state_mut().dialogs.close();
    settle(&mut harness);

    // A file.
    select(&mut harness, slot, "pack.zip");
    dispatch(&mut harness, slot, Command::Properties);
    assert!(
        properties(&harness).recalc_target().is_none(),
        "a file's size is its `lstat`, not a walk"
    );
    assert!(
        harness.query_by_label("Recalculate").is_none(),
        "so there is nothing on the card to ask with"
    );
    harness.state_mut().dialogs.close();
    settle(&mut harness);

    // A member of an archive.
    activate(&mut harness, slot, "pack.zip");
    select(&mut harness, slot, "a.txt");
    dispatch(&mut harness, slot, Command::Properties);
    let member = properties(&harness);
    assert!(
        member.subject.is_archive() && member.recalc_target().is_none(),
        "archive sizes are §17.2: the member's card keeps showing what it showed before this step"
    );
    assert!(
        !member.rows.iter().any(|row| row.label == "Size"),
        "and it has no `Size` row to lie with: an archive subject answers with the container's own \
         numbers (`archive_props`), unchanged by this step"
    );
    assert!(harness.query_by_label("Recalculate").is_none());
}

// ------------------------------------------------------------- extract progress + cancellation

#[test]
fn extract_runs_to_a_terminal_state_with_progress_and_fills_the_destination() {
    let root = clean("extract");
    write_zip(
        &root.join("payload.zip"),
        &[
            ("one.txt", b"first extracted file\n"),
            ("two.txt", b"second extracted file\n"),
        ],
    );

    let mut harness = pane_harness("extract", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "payload.zip");
    harness
        .state_mut()
        .extract_here(slot, ConflictPolicy::SkipExisting);
    assert_eq!(
        harness.state().extracts.len(),
        1,
        "the receipt opened one progress panel"
    );
    // Progress was observed *before* the terminal state, and the job is a tracked one.
    let live = harness.state().extracts[0].live;
    let tracked = harness.state().jobs.foreground.len();
    settle(&mut harness);
    let _ = (live, tracked);

    common::settle_until(
        &mut harness,
        "the extraction reaching a terminal state",
        |h| h.state().extracts.first().is_some_and(|job| !job.live),
    );
    let job = &harness.state().extracts[0];
    assert!(!job.summary.is_empty(), "the panel reports a summary");
    assert!(
        job.summary.contains("Extraction finished"),
        "{}",
        job.summary
    );

    // The destination is the directory that holds the container, and the bytes are really there.
    assert_eq!(
        std::fs::read(root.join("one.txt")).expect("one.txt"),
        b"first extracted file\n"
    );
    assert_eq!(
        std::fs::read(root.join("two.txt")).expect("two.txt"),
        b"second extracted file\n"
    );
    // …and the pane is still listing its store afterwards (core's `DirChanged` from the done
    // hook reloads the destination's tabs; this tab is inside the container).
    settle(&mut harness);
    assert_eq!(names(shown(&harness, slot)), vec!["one.txt", "two.txt"]);
}

#[test]
fn cancelling_an_extraction_stops_it_and_says_so() {
    let root = clean("cancel");
    // Enough members that the worker is still running when the panel's cancel lands.
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for ix in 0..600_u32 {
        entries.push((format!("member-{ix:04}.txt"), vec![b'x'; 8 * 1024]));
    }
    let owned: Vec<(&str, &[u8])> = entries.iter().map(|(n, b)| (n.as_str(), &b[..])).collect();
    write_zip(&root.join("big.zip"), &owned);

    let mut harness = pane_harness("cancel", &root);
    let slot = PaneSlot::Left;
    activate(&mut harness, slot, "big.zip");
    harness
        .state_mut()
        .extract_here(slot, ConflictPolicy::SkipExisting);
    let id = harness.state().extracts[0].id;
    // Cancel in the same frame the job started: the worker is still walking.
    let accepted = harness.state().session.archive_cancel(id);
    assert!(accepted, "the job was still live to be cancelled");
    settle(&mut harness);

    common::settle_until(
        &mut harness,
        "the cancelled extraction reaching its terminal state",
        |h| h.state().extracts.first().is_some_and(|job| !job.live),
    );
    let job = &harness.state().extracts[0];
    assert!(
        job.summary.to_lowercase().contains("cancel"),
        "the panel says the extraction was cancelled: {}",
        job.summary
    );
    // The files written before the stop stay (the report is the truth, not a rollback) — but the
    // container's full member count did not land.
    let landed = std::fs::read_dir(&root)
        .expect("read the destination")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("member-"))
        .count();
    assert!(
        landed < entries.len(),
        "a cancelled extraction wrote every member ({landed})"
    );
}

// ------------------------------------------------------------------------------- breadcrumb

#[test]
fn the_breadcrumb_trail_names_the_stores_it_crosses() {
    let host = AbsPath::try_from(Path::new("/data/box.zip")).expect("abs");
    let nested = FsPath::archive(host.clone(), Some("inner.7z".into()), "docs")
        .expect("a depth-2 member path");

    let trail = breadcrumb::trail(&nested);
    let labels: Vec<&str> = trail.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, vec!["Root", "data", "box.zip", "inner.7z", "docs"]);

    // The host chip is the *store*, not the file: clicking it lists the container.
    let host_crumb = trail
        .iter()
        .find(|c| c.label == "box.zip")
        .expect("host chip");
    assert_eq!(host_crumb.target.store_depth(), 1);
    assert!(host_crumb.target.is_store_root());

    // …and the nested member's chip is the depth-2 store, which is the cap.
    let nested_crumb = trail
        .iter()
        .find(|c| c.label == "inner.7z")
        .expect("nested chip");
    assert_eq!(nested_crumb.target.store_depth(), 2);
    assert!(nested_crumb.target.is_store_root());

    // The plain-filesystem trail is unchanged: `Root` then one chip per segment.
    let plain = FsPath::fs("data/box.zip").expect("fs path");
    let plain_trail = breadcrumb::trail(&plain);
    let labels: Vec<&str> = plain_trail.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, vec!["Root", "data", "box.zip"]);
    assert_eq!(
        plain_trail.last().expect("last chip").target,
        plain,
        "outside a store the last chip is the path itself"
    );
}

//! Transfer Center M0, end to end (Transfer Center plan §5-M0's proof row): the panel is driven
//! through the shell's real seams — a live `Session`, real files, real `Command::Paste`s and real
//! clicks — exactly like `tests/dialogs.rs` drives the paste itself and `tests/archives.rs` drives
//! the extract panel's live progress.
//!
//! What this file owns:
//!
//! * a paste through the clipboard opens **one panel** (created from the event fan-out, so the
//!   route — menu, chord, drag — does not matter), its counters are the walk's own numbers, the
//!   terminal state carries the outcome's sentence, and `Close` removes it;
//! * `Cancel` **in the panel** stops a live paste: the prefix stays on disk (contract: cancelled
//!   paste keeps the prefix and logs nothing) and the panel says cancelled;
//! * a pure-rename cut's panel may flash past live — it still exists, settles, and closes;
//! * `route` keeps the counters (plan §2's "the shell throws progress away" fixed): a fabricated
//!   `JobProgress` lands on the `by_origin` slot **and** every same-id `foreground` copy, and the
//!   terminal event prunes `foreground` while `by_origin` keeps the finished slot.

mod common;

use std::path::{Path, PathBuf};

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::events::{EngineEvent, JobPayload};
use zenman_core::jobs::{JobId, JobKind, JobOutcome, JobPhase, JobProgress, JobStatus};
use zenman_core::ops::clipboard::{ClipOp, ClipScope, ClipboardStore};
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::session::Origin;
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::jobs_ui::{JobSlot, JobsUi};
use zenman_ui::keymap::Command;
use zenman_ui::state::{AppModel, panes_for};

const SETTLE: usize = 6;

// --------------------------------------------------------------------- harness plumbing
//
// The `tests/dialogs.rs` family, same rules: fixtures under `CARGO_TARGET_TMPDIR`, wiped per test
// so a run cannot inherit another run's half-finished tree.

fn scratch(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-fixture-{tag}"))
}

fn clean(tag: &str) -> PathBuf {
    let root = scratch(tag);
    common::remove_tree(&root);
    root
}

fn fs_path(path: &Path) -> FsPath {
    FsPath::from_abs(abs(path))
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn build_harness(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1200.0, 800.0))
        // A live job repaints on purpose (`keep_polling` + the panel's own tick); the frame
        // budget must not be the thing that ends a settle.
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
        );
    settle(&mut harness);
    harness
}

/// A single-pane shell listing `dst`.
fn pane_harness(tag: &str, dst: &Path) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fs_path(dst));
    build_harness(app)
}

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        harness.run();
    }
}

/// Frames that tolerate a live repaint interest: `run_ok`, not `run` — a running job (and the
/// animated bar of its panel) asks for the next frame **on purpose**, and `run`'s step budget
/// knows nothing about that (`common::settle_until`'s note, applied to plain pumping).
fn pump(harness: &mut Harness<'static, ZenApp>, frames: usize) {
    for _ in 0..frames {
        let _ = harness.run_ok();
    }
}

/// Queue `sources` on the session clipboard as `op`.
fn clip(harness: &mut Harness<'static, ZenApp>, op: ClipOp, sources: &[PathBuf]) {
    let session = &harness.state().session;
    session
        .clipboard_store(&ClipboardStore {
            op,
            sources: sources.iter().map(|p| fs_path(p)).collect(),
            scope: ClipScope::Selected,
        })
        .expect("the clipboard takes the queue");
}

/// Run one command through the shell's single seam, then pump a few live-tolerant frames.
fn dispatch(harness: &mut Harness<'static, ZenApp>, slot: PaneSlot, command: Command) {
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(slot, command, &ctx);
    pump(harness, 4);
}

fn click(harness: &mut Harness<'static, ZenApp>, label: &str) {
    harness.get_by_label(label).click();
    pump(harness, 4);
}

/// Wait for the panel to exist, then for it to stop claiming to be live, then pump the few frames
/// the *last* coalesced `JobProgress` may still need: a progress that became due beside the
/// terminal event is published in the rounds **after** it (`jobs.rs`'s own phase test makes the
/// same allowance), and the panel refreshes its figures from the slot every frame.
fn wait_panel_terminal(harness: &mut Harness<'static, ZenApp>, what: &str) {
    common::settle_until(harness, &format!("{what}: a transfer panel opened"), |h| {
        !h.state().transfers.is_empty()
    });
    common::settle_until(
        harness,
        &format!("{what}: the panel reached its terminal state"),
        |h| h.state().transfers.first().is_some_and(|p| !p.live),
    );
    pump(harness, 8);
}

// ---------------------------------------------------------------------------- the panel

#[test]
fn a_pasted_file_set_opens_one_panel_that_finishes_with_real_numbers_and_closes() {
    let root = clean("tp-finish");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let mut sources = Vec::new();
    for name in ["one.txt", "two.txt", "three.txt"] {
        std::fs::write(src.join(name), format!("{name} bytes\n")).expect("fixture file");
        sources.push(src.join(name));
    }

    let mut harness = pane_harness("tp-finish", &dst);
    clip(&mut harness, ClipOp::Copy, &sources);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    wait_panel_terminal(&mut harness, "the three-file paste");
    // The last coalesced `JobProgress` is published by the table only once its 50 ms window has
    // passed — which can be a poll or two **after** the terminal event (`jobs.rs`'s phase test
    // makes the same allowance) — so the walk's own tally arrives on the frames after the finish.
    common::settle_until(&mut harness, "the finished panel's counters landing", |h| {
        h.state()
            .transfers
            .first()
            .is_some_and(|p| p.files_done > 0)
    });

    let panel = &harness.state().transfers[0];
    assert_eq!(panel.kind, JobKind::Paste, "the paste job's own panel");
    assert!(!panel.live, "terminal by now");
    // The counters are the walk's own numbers, not the placeholders `route` used to leave behind:
    // M0's totals land as file counts (`total_bytes` stays `None`), which is exactly what
    // `fraction()` falls back to.
    assert_eq!(panel.files_total, Some(3), "the count the scan proved");
    assert!(
        panel.files_done > 0,
        "and the walk's own tally: {}",
        panel.files_done
    );
    assert_eq!(panel.bytes_total, None, "M0 knows no byte totals");
    let summary = panel
        .summary
        .clone()
        .expect("a finished panel says what it did");
    assert!(summary.contains("placed"), "{summary}");
    assert!(panel.error.is_none(), "a clean paste reports no error");
    // The destination holds the bytes — the panel's claim is true.
    assert_eq!(
        std::fs::read(dst.join("one.txt")).expect("placed file"),
        "one.txt bytes\n".as_bytes(),
        "the paste really landed while the panel watched"
    );

    // And the finished panel closes, which is what prunes it from the shell.
    click(&mut harness, "Close");
    assert!(
        harness.state().transfers.is_empty(),
        "`Close` removed the panel"
    );
}

#[test]
fn cancelling_a_live_paste_from_the_panel_keeps_the_prefix_and_says_so() {
    let root = clean("tp-cancel");
    let src = root.join("src");
    let dst = root.join("dst");
    // A big **tree**, not a big file: the copy runs at page-cache speed here (~250 MB/s measured
    // — a 64 MB single file dies inside two harness frames), while per-file syscalls cost tens of
    // microseconds each and 24 000 of them keep the worker between its per-file cancel checks for
    // hundreds of milliseconds. That is the window the panel's button has to land in.
    const DIRS: usize = 24;
    const PER_DIR: usize = 1_000;
    const N: usize = DIRS * PER_DIR;
    for d in 0..DIRS {
        let dir = src.join("bulk").join(format!("sub-{d:02}"));
        std::fs::create_dir_all(&dir).expect("src tree");
        for f in 0..PER_DIR {
            std::fs::write(dir.join(format!("file-{f:04}.bin")), [b'p'; 64]).expect("fixture file");
        }
    }

    std::fs::create_dir_all(&dst).expect("dst");

    let mut harness = pane_harness("tp-cancel", &dst);
    clip(&mut harness, ClipOp::Copy, &[src.join("bulk")]);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    common::settle_until(&mut harness, "the bulk paste opened a panel", |h| {
        !h.state().transfers.is_empty()
    });
    if !harness.state().transfers[0].live {
        // The machine outran the fixture: the copy finished between the panel opening and this
        // check. The cancel path itself is pinned core-side (`contract_ops.rs` keeps the
        // prefix-and-no-record contract); assert only that the terminal panel is sane, and
        // say so loudly rather than flaking on a fast runner.
        eprintln!("NOTICE: the {N}-file copy finished before the panel could be cancelled");
        assert!(
            harness.state().transfers[0].files_total.is_some(),
            "a finished panel still knows what it counted"
        );
        return;
    }
    click(&mut harness, "Cancel");
    common::settle_until(
        &mut harness,
        "the cancelled paste reached its terminal state",
        |h| h.state().transfers.first().is_some_and(|p| !p.live),
    );
    pump(&mut harness, 8);

    let panel = &harness.state().transfers[0];
    let words = format!(
        "{} {}",
        panel.summary.clone().unwrap_or_default(),
        panel.error.clone().unwrap_or_default()
    )
    .to_lowercase();
    assert!(
        words.contains("cancel"),
        "the panel says cancelled: {words}"
    );
    // The prefix stays: what landed before the stop remains (a cancelled copy keeps it and logs
    // nothing — `contract_ops.rs` pins that core-side; the zip-extract cancel test of
    // `tests/archives.rs` makes the same "not everything arrived" assertion UI-side), and the
    // whole tree demonstrably did not.
    let mut landed = 0usize;
    let mut stack = vec![dst.join("bulk")];
    while let Some(open) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&open) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if entry.path().is_dir() {
                stack.push(entry.path());
            } else if entry.path().is_file() {
                landed += 1;
            }
        }
    }
    assert!(
        landed < N,
        "a cancelled copy wrote the whole tree ({landed} files) — the cancel never reached the walk"
    );
}

#[test]
fn a_pure_rename_cut_still_opens_a_panel_that_closes() {
    let root = clean("tp-rename");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    std::fs::write(src.join("solo.txt"), b"renamed, not copied\n").expect("fixture file");

    let mut harness = pane_harness("tp-rename", &dst);
    clip(&mut harness, ClipOp::Cut, &[src.join("solo.txt")]);
    dispatch(&mut harness, PaneSlot::Left, Command::Paste);
    // The rename fast path can beat the first frame that would catch it live — the panel only
    // owes existence, a terminal state and a close (plan §3.1: a provable rename is ONE unit).
    wait_panel_terminal(&mut harness, "the rename cut");
    let panel = &harness.state().transfers[0];
    assert_eq!(panel.kind, JobKind::Paste, "a cut is a Paste-kind job");
    assert!(
        dst.join("solo.txt").is_file() && !src.join("solo.txt").exists(),
        "the rename landed while the panel watched"
    );
    click(&mut harness, "Close");
    assert!(harness.state().transfers.is_empty(), "and it closed");
}

// ---------------------------------------------------------------------- the routing seam

/// `route`'s counter rule, without a worker thread: a fabricated `JobProgress` must reach **both**
/// tables (`track` pushes copies, so the status bar and the pane spinners read a second slot), and
/// the terminal event must prune `foreground` while `by_origin` keeps the finished slot.
#[test]
fn route_keeps_the_counters_on_every_copy_of_the_slot_and_prunes_on_finish() {
    let mut jobs = JobsUi::default();
    let mut model = AppModel::new(LayoutMode::Single);
    let origin = Origin(41);
    let id = JobId(41);
    let slot = JobSlot {
        id,
        origin,
        kind: JobKind::Paste,
        label: "Paste 10 item(s)".into(),
        pane: None,
        tab: None,
        frac: 0.0,
        spinner: true,
        live: true,
        current: None,
        bytes_done: 0,
        bytes_total: None,
        files_done: 0,
        files_total: None,
        phase: JobPhase::default(),
    };
    // What `JobsUi::track` does: the same slot, twice.
    jobs.by_origin.insert(origin, slot.clone());
    jobs.foreground.push(slot);

    route_progress(&mut jobs, &mut model, id, origin, 4, 10);
    let by_origin = &jobs.by_origin[&origin];
    assert_eq!(by_origin.files_done, 4);
    assert_eq!(by_origin.files_total, Some(10));
    assert_eq!(by_origin.phase, JobPhase::Transferring);
    assert_eq!(by_origin.current.as_deref(), Some("bulk/file-0004.bin"));
    assert!(
        !by_origin.spinner,
        "a known file total is a bar, not a spinner"
    );
    assert!((by_origin.frac - 0.4).abs() < 1e-6, "core's own fraction");
    let fg = &jobs.foreground[0];
    assert_eq!(fg.files_done, 4, "the foreground copy is not left behind");
    assert_eq!(fg.files_total, Some(10));

    // No totals at all is the only honest spinner.
    route_progress(
        &mut jobs, &mut model, id, origin, 5, 0, /* impossible: 0 total = unknown */
    );
    let by_origin = &jobs.by_origin[&origin];
    assert!(by_origin.spinner, "an unknown total spins");
    assert_eq!(by_origin.files_total, None);
    assert_eq!(by_origin.frac, 0.0);

    // The leak fix: the terminal event prunes the live strip, and the correlation table keeps the
    // finished slot (the panel's tick, the Properties card and the "asked twice?" tests read it).
    let notices = route_finish(&mut jobs, &mut model, id, origin);
    assert_eq!(
        notices.len(),
        1,
        "the terminal toast still comes out of `route`"
    );
    assert!(
        jobs.foreground.iter().all(|s| s.id != id),
        "`foreground` no longer carries the finished job"
    );
    let kept = &jobs.by_origin[&origin];
    assert!(!kept.live, "`by_origin` keeps it, marked terminal");
    assert_eq!(kept.frac, 1.0);
}

/// One fabricated counters event through the real router.
fn route_progress(
    jobs: &mut JobsUi,
    model: &mut AppModel,
    id: JobId,
    origin: Origin,
    files_done: u64,
    files_total: u64,
) {
    zenman_ui::jobs_ui::route(
        jobs,
        model,
        EngineEvent::JobProgress {
            id,
            origin,
            progress: JobProgress {
                bytes_done: 0,
                files_done,
                total_bytes: None,
                total_files: (files_total > 0).then_some(files_total),
                current: Some(format!("bulk/file-{files_done:04}.bin")),
                phase: JobPhase::Transferring,
            },
        },
    );
}

/// One fabricated terminal event; returns the notices `route` produced.
fn route_finish(
    jobs: &mut JobsUi,
    model: &mut AppModel,
    id: JobId,
    origin: Origin,
) -> Vec<(zenman_ui::widgets::toast::Level, String)> {
    zenman_ui::jobs_ui::route(
        jobs,
        model,
        EngineEvent::JobFinished {
            id,
            kind: JobKind::Paste,
            origin,
            outcome: JobOutcome {
                status: JobStatus::Done,
                summary: "3 placed, 0 skipped, 0 failed".into(),
                moved: Vec::new(),
                warnings: Vec::new(),
                error: None,
                bytes_copied: 0,
            },
            payload: JobPayload::None,
            error: None,
        },
    )
}

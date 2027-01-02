//! Transfer Center M0 acceptance gate (`.scratch/TRANSFER_CENTER_PLAN.md` §5-M0, core half):
//! the cheap scan, the phase lane, and the pre-flight comparison.
//!
//! Three seams, all the ones `contract_ops.rs` established:
//!
//! * a local [`ProgressSink`] double that records every `advance`/`set_phase` call, so the
//!   delta-report scheme inside `copy_file` and the `Removing` phase of a cross-device teardown
//!   are asserted through the same channel a job hands the engine;
//! * the `EXDEV` seam (`MoveFs` answering `exdev()` on one disk) for the phase of the teardown;
//! * a real `Session` pasting into a real scratch tree, because the totals must arrive through
//!   the job table's *coalescing* — what the UI actually receives — not from the worker directly.
//!
//! Unix-only: the fixtures need symlinks and the same-device predicate reads `st_dev`.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zenman_core::error::CoreError;
use zenman_core::events::{EngineEvent, JobPayload};
use zenman_core::jobs::{CancelToken, JobId, JobPhase};
use zenman_core::limits::Limits;
use zenman_core::ops::copy::copy_file;
use zenman_core::ops::r#move::{MoveFs, OsMoveFs, exdev};
use zenman_core::ops::paste::{PasteMode, PasteReport, PasteReq};
use zenman_core::ops::transfer::{self, Counts};
use zenman_core::ops::{ConflictPolicy, ProgressSink};
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::platform::default_env;
use zenman_core::session::{Receipt, Session, SessionPaths};
use zenman_core::store::config::ZenConfig;

// Scratch trees: the shared test-support module (`contract_ops.rs` includes the same file).
#[path = "../src/scratch.rs"]
mod scratch;

fn temp_dir(tag: &str) -> PathBuf {
    scratch::create(&format!("contract-transfer-{tag}"))
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    scratch::remove_tree(path)
}

fn write(path: &Path, bytes: &[u8]) -> AbsPath {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent created");
    }
    fs::write(path, bytes).expect("file written");
    abs(path)
}

fn mkdir(path: &Path) -> AbsPath {
    fs::create_dir_all(path).expect("dir created");
    abs(path)
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn cancel() -> Arc<CancelToken> {
    Arc::new(CancelToken::new())
}

/// Records every sink call; `set_phase` is captured on the side so a phase order can be asserted
/// independently of how the byte reports interleave.
struct Recorder {
    calls: Mutex<Vec<(u64, u64, String)>>,
    phases: Mutex<Vec<JobPhase>>,
}

impl Recorder {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            phases: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> usize {
        self.calls.lock().expect("recorder is not poisoned").len()
    }

    fn totals(&self) -> (u64, u64) {
        let guard = self.calls.lock().expect("recorder is not poisoned");
        guard
            .iter()
            .fold((0, 0), |(b, f), (nb, nf, _)| (b + nb, f + nf))
    }

    fn call(&self, index: usize) -> (u64, u64, String) {
        self.calls
            .lock()
            .expect("recorder is not poisoned")
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("no report #{index}"))
    }

    fn phases(&self) -> Vec<JobPhase> {
        self.phases
            .lock()
            .expect("recorder is not poisoned")
            .clone()
    }
}

impl ProgressSink for Recorder {
    fn advance(&self, bytes: u64, files: u64, current: &str) {
        self.calls.lock().expect("recorder is not poisoned").push((
            bytes,
            files,
            current.to_string(),
        ));
    }

    fn set_phase(&self, phase: JobPhase) {
        self.phases
            .lock()
            .expect("recorder is not poisoned")
            .push(phase);
    }
}

/// The `EXDEV` seam, copied from `contract_ops.rs` so the teardown phase is exercised on one disk.
struct CrossDevice;

impl MoveFs for CrossDevice {
    fn rename(&self, _src: &AbsPath, _dst: &AbsPath) -> Result<(), CoreError> {
        Err(exdev())
    }

    fn remove(&self, path: &AbsPath) -> Result<(), CoreError> {
        OsMoveFs.remove(path)
    }
}

fn open_session(dir: &Path) -> Session {
    let (session, notes) = Session::open(
        SessionPaths::new(
            dir.join("config.json"),
            dir.join("action.log"),
            None,
            dir.join("probe"),
        ),
        ZenConfig::default(),
        default_env(),
        Limits::default(),
    )
    .expect("a session over a clean scratch directory opens");
    assert!(notes.is_empty(), "nothing here is damaged: {notes:?}");
    session
}

fn paste_req(sources: Vec<AbsPath>, dest: AbsPath, mode: PasteMode) -> PasteReq {
    PasteReq {
        sources: sources.into_iter().map(FsPath::from_abs).collect(),
        dest,
        mode,
        policy: ConflictPolicy::SkipExisting,
    }
}

/// Drive a paste job to its terminal event, keeping every event the table published on the way.
fn wait_paste(session: &mut Session, job: JobId) -> (PasteReport, Vec<EngineEvent>) {
    let mut events = Vec::new();
    let mut report: Option<PasteReport> = None;
    for round in 0..120 {
        events.extend(session.poll());
        if report.is_none() {
            report = events.iter().find_map(|ev| match ev {
                EngineEvent::JobFinished { id, payload, .. } if *id == job => match payload {
                    JobPayload::Paste(r) => Some(r.clone()),
                    other => panic!("paste job {job} finished with a non-paste payload: {other:?}"),
                },
                _ => None,
            });
        }
        if report.is_some() && round > 8 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    match report {
        Some(r) => (r, events),
        None => panic!("the paste job {job} never produced a terminal event: {events:?}"),
    }
}

// --------------------------------------------------------------------------------- the count walk

/// The fixture: two files, a nested directory with one file, an empty directory, a symlink to a
/// directory (counted as a file, **never followed**), and a symlink to a file.
fn fixture_tree(root: &Path) -> AbsPath {
    let tree = mkdir(&root.join("tree"));
    write(&root.join("tree/a.txt"), b"a");
    write(&root.join("tree/b.txt"), b"b");
    write(&root.join("tree/sub/c.txt"), b"c");
    mkdir(&root.join("tree/empty"));
    std::os::unix::fs::symlink(root.join("tree/sub"), root.join("tree/linkdir")).expect("symlink");
    std::os::unix::fs::symlink(root.join("tree/a.txt"), root.join("tree/dlink.txt"))
        .expect("symlink");
    tree
}

#[test]
fn count_sources_counts_the_tree_with_readdir_only() {
    let root = temp_dir("count");
    let tree = fixture_tree(&root);
    let lone = write(&root.join("lone.txt"), b"lone");

    // Below-the-top counts (`Counts` doc): a.txt, b.txt, sub/c.txt, linkdir, dlink.txt are five
    // file-like entries (the link to `sub` is one of them and its target's children are not
    // walked); `sub` and `empty` are the two directories. The top source itself is not in either
    // field — `units_for` adds one unit per top-level source.
    let counts = count_ok(std::slice::from_ref(&tree));
    assert_eq!(
        counts,
        Counts { files: 5, dirs: 2 },
        "files, nested dir, symlink-to-dir (as a file, un-followed), empty dir"
    );
    assert_eq!(counts.units_for(1), 8, "five + two + the top itself");

    // Several sources: the lone file contributes nothing below its own top, only the unit
    // `units_for` adds.
    let both = count_ok(&[tree, lone]);
    assert_eq!(both, Counts { files: 5, dirs: 2 });
    assert_eq!(both.units_for(2), 9, "one rename/file = one unit each");

    let _ = remove_tree(&root);
}

#[test]
fn count_sources_honours_cancellation() {
    let root = temp_dir("count-cancel");
    let tree = fixture_tree(&root);
    let token = cancel();
    token.cancel();
    let err = transfer::count_sources(&[tree], &token).expect_err("a fired token stops the walk");
    assert!(matches!(err, CoreError::Cancelled), "{err:?}");
    let _ = remove_tree(&root);
}

fn count_ok(sources: &[AbsPath]) -> Counts {
    transfer::count_sources(sources, &cancel()).expect("nothing here cancels")
}

// ------------------------------------------------------------------------------ count_units

#[test]
fn count_units_answers_in_the_executors_vocabulary() {
    let root = temp_dir("units");
    let file = write(&root.join("f.txt"), b"f");
    let dir = mkdir(&root.join("d"));
    write(&root.join("d/inner.txt"), b"i");
    write(&root.join("d/sub/s1"), b"s");
    let dest = mkdir(&root.join("dest"));
    let cut = |sources: &[AbsPath], policy: ConflictPolicy| {
        transfer::count_units(sources, &dest, PasteMode::Cut, &policy, &cancel()).unwrap()
    };
    let copy = |sources: &[AbsPath]| {
        transfer::count_units(
            sources,
            &dest,
            PasteMode::Copy,
            &ConflictPolicy::SkipExisting,
            &cancel(),
        )
        .unwrap()
    };

    // Same-device cut onto a free name: one `rename(2)` carries the subtree inside one report
    // — for a file and for a directory however deep.
    assert_eq!(
        cut(std::slice::from_ref(&dir), ConflictPolicy::Overwrite),
        1,
        "free-name cut of a tree is one unit"
    );
    assert_eq!(
        cut(std::slice::from_ref(&file), ConflictPolicy::Overwrite),
        1
    );

    // Cut onto a blank same-named folder: `rename(2)` replaces an empty directory — still one.
    mkdir(&root.join("dest/d"));
    assert_eq!(
        cut(std::slice::from_ref(&dir), ConflictPolicy::Overwrite),
        1,
        "blank-dst cut keeps its single report"
    );

    // Cut of a file onto a taken file: `rename(2)` replaces it in one call.
    write(&root.join("dest/f.txt"), b"taken");
    assert_eq!(
        cut(std::slice::from_ref(&file), ConflictPolicy::Overwrite),
        1
    );

    // Cut onto a non-empty same-named folder: the merge descends, and only the merge spine is
    // walked — `d`, `inner.txt`, `sub`, and no further (`sub` lands whole, `s1` rides inside
    // its rename; `other.txt` is the destination's own and never a source unit).
    write(&root.join("dest/d/other.txt"), b"o");
    assert_eq!(
        cut(std::slice::from_ref(&dir), ConflictPolicy::Overwrite),
        3,
        "the merge spine only"
    );

    // Skip and rename answers never merge and never descend: one report for the whole subtree.
    for policy in [ConflictPolicy::SkipExisting, ConflictPolicy::Rename] {
        assert_eq!(
            cut(std::slice::from_ref(&dir), policy.clone()),
            1,
            "cut under {policy:?} is one report"
        );
    }

    // Copy descends per entry whatever the destination holds: d, inner.txt, sub, s1 = 4.
    assert_eq!(copy(std::slice::from_ref(&dir)), 4);
    assert_eq!(copy(std::slice::from_ref(&file)), 1);

    // Link creates one symlink per top-level source, deep folder included.
    assert_eq!(
        transfer::count_units(
            &[dir, file],
            &dest,
            PasteMode::Link,
            &ConflictPolicy::SkipExisting,
            &cancel()
        )
        .unwrap(),
        2,
        "one unit per link made"
    );

    let _ = remove_tree(&root);
}

// ---------------------------------------------------------------------------- the paste contract

#[test]
fn a_paste_job_publishes_totals_and_a_transferring_phase() {
    let root = temp_dir("paste-totals");
    let mut session = open_session(&root);
    let tree = mkdir(&root.join("src"));
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&root.join("src").join(name), b"x");
    }
    write(&root.join("src/sub/d.txt"), b"y");
    write(&root.join("src/sub/e.txt"), b"z");
    // Below the top: 5 files + 1 dir; the top source itself is the +1 → 7 units.
    let dest = mkdir(&root.join("dest"));
    let origin = session.next_origin();
    let req = paste_req(vec![tree], dest.clone(), PasteMode::Copy);
    let job = match session.paste(&req, origin) {
        Ok(Receipt::Running { job, .. }) => job,
        other => panic!("a paste is a running job: {other:?}"),
    };
    let (report, events) = wait_paste(&mut session, job);
    assert!(report.placed_any(), "the paste placed its sources");

    let progress: Vec<&zenman_core::jobs::JobProgress> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::JobProgress { progress, .. } => Some(progress),
            _ => None,
        })
        .collect();
    assert!(
        !progress.is_empty(),
        "the paste is no longer deaf: totals reach the table"
    );
    let totals: Vec<Option<u64>> = progress.iter().map(|p| p.total_files).collect();
    assert!(
        totals.contains(&Some(7)),
        "the count walk's units reach a published JobProgress: {totals:?}"
    );
    let phase_of = |p: &&zenman_core::jobs::JobProgress| p.phase;
    assert!(
        progress
            .iter()
            .any(|p| phase_of(p) == JobPhase::Transferring),
        "the transferring phase reaches the table: {:?}",
        progress.iter().map(phase_of).collect::<Vec<_>>()
    );
    // The count phase is subject to the table's last-value-wins coalescing on a fast job, so
    // only its *order* is asserted when it survives (the guaranteed Counting→Transferring
    // transition is the jobs.rs table test's subject).
    let counting = progress
        .iter()
        .position(|p| phase_of(p) == JobPhase::Counting);
    let transferring = progress
        .iter()
        .position(|p| phase_of(p) == JobPhase::Transferring)
        .expect("Transferring above");
    if let Some(at) = counting {
        assert!(at < transferring, "phases never run backwards");
    }
    // A copy never claims the teardown phase.
    assert!(
        !progress.iter().any(|p| phase_of(p) == JobPhase::Removing),
        "Removing belongs to a cross-device move only"
    );
    // The other half of the promise: the walk *reported* every unit the count promised, so the
    // bar closes where the paste ends. (The old count charged the copy for `sub` and the top
    // folder — units the walker never reported — and every tree copy ended "N-2 of N".)
    let done_at_end = progress
        .iter()
        .map(|p| p.files_done)
        .max()
        .unwrap_or_default();
    assert_eq!(
        done_at_end, 7,
        "every unit reports itself by the end of a copy"
    );
    let _ = remove_tree(&root);
}

// ------------------------------------------------------------------------ intra-file byte reports

#[test]
fn a_large_file_reports_its_bytes_while_it_copies() {
    let root = temp_dir("bigcopy");
    // Past the 8 MiB cancel window, so the window boundary reports at least once before the
    // completion does. 9 MiB of literal zero through the page cache is quick and allocation-free.
    let size = 9 * 1024 * 1024usize;
    let src = write(&root.join("big.bin"), &vec![0u8; size]);
    let dst = abs(&root.join("out.bin"));
    let rec = Recorder::new();

    let copied = copy_file(&src, &dst, &cancel(), &rec).expect("the copy succeeds");
    assert_eq!(copied, size as u64);

    // The unit convention: every byte is reported exactly once across the calls, the file is
    // counted exactly once, and the headline was up from the first call.
    assert_eq!(
        rec.totals(),
        (size as u64, 1),
        "delta scheme, no double-count"
    );
    assert!(
        rec.seen() >= 2,
        "start + window + completion, saw {}",
        rec.seen()
    );
    let first = rec.call(0);
    assert_eq!(
        (first.0, first.1),
        (0, 0),
        "the open report carries no counters"
    );
    assert_eq!(
        first.2, "out.bin",
        "the current name arrives with the open report"
    );
    let mid = rec.call(1);
    assert!(
        mid.0 > 0 && mid.1 == 0,
        "an intra-file report is bytes only: {mid:?}"
    );
    let last = rec.call(rec.seen() - 1);
    assert_eq!(last.1, 1, "only the completion counts the file");
    assert_eq!(
        first.0 + mid.0 + last.0,
        size as u64,
        "three reports for a 9 MiB file (start, one window, completion)"
    );
    let _ = remove_tree(&root);
}

// ------------------------------------------------------------------------ window-edge sizes

/// The delta scheme at the boundaries: an empty file and an exactly-one-window file must not
/// double-count, skip the file count, or invent an extra report.
#[test]
fn window_edge_sizes_report_every_byte_once() {
    const MIB: usize = 8 * 1024 * 1024;
    // (label, size, expected reports): open + completion, except the exact window, where the
    // boundary fires on the final chunk and the completion carries (0 bytes, 1 file).
    for (label, size, expected) in [
        ("empty.bin", 0usize, 2usize),
        ("edge-1.bin", MIB - 1, 2),
        ("edge.bin", MIB, 3),
    ] {
        let root = temp_dir(&format!("copy-edge-{}", label.replace('.', "-")));
        let src = write(&root.join(label), &vec![0u8; size]);
        let dst = abs(&root.join(format!("out-{label}")));
        let rec = Recorder::new();

        let copied = copy_file(&src, &dst, &cancel(), &rec).expect("the copy succeeds");
        assert_eq!(copied, size as u64, "{label}: byte count");
        assert_eq!(
            rec.totals(),
            (size as u64, 1),
            "{label}: every byte once, one file"
        );
        assert_eq!(rec.seen(), expected, "{label}: report count");
        assert_eq!(
            rec.call(rec.seen() - 1).1,
            1,
            "{label}: only the completion counts the file"
        );
        let _ = remove_tree(&root);
    }
}

// -------------------------------------------------------------------------- the Removing phase

#[test]
fn a_cross_device_teardown_announces_the_removing_phase() {
    let root = temp_dir("removing");
    let src = mkdir(&root.join("src"));
    write(&root.join("src/a.txt"), b"a");
    write(&root.join("src/b.txt"), b"b");
    let dest = mkdir(&root.join("dest"));
    let rec = Recorder::new();

    let moved = zenman_core::ops::r#move::move_item(
        &src,
        &dest.join("src").expect("joined"),
        ConflictPolicy::SkipExisting,
        &CrossDevice,
        &cancel(),
        &rec,
    )
    .expect("the fallback completes on one disk");
    assert!(moved.bytes > 0 || moved.files > 0, "the copy half wrote");
    let phases = rec.phases();
    let removing = phases
        .iter()
        .position(|p| *p == JobPhase::Removing)
        .expect("the teardown announces itself");
    assert_eq!(
        phases.iter().filter(|p| **p == JobPhase::Removing).count(),
        1,
        "one phase change per teardown, not one per directory"
    );
    // Everything the sink saw before that point was copy-phase (no phase was announced, which is
    // the worker's job, not the ops layer's).
    assert!(
        phases[..removing].is_empty(),
        "ops::move changes the phase exactly once, at the seam: {phases:?}"
    );
    let _ = remove_tree(&root);
}

// --------------------------------------------------------------------------- the free-space gate

#[test]
fn room_ok_refuses_a_known_short_destination_with_a_typed_error() {
    // The comparison is a pure function (filling a test disk is not on the table, and mounting a
    // tmpfs is not either); the transfer module's own unit test covers the arithmetic, this one
    // pins the wire facts a toast/contract consumer reads.
    let dest = abs(&temp_dir("room").join("vol"));
    assert!(transfer::room_ok(&dest, 10, Some(10)).is_ok());
    assert!(
        transfer::room_ok(&dest, 10, None).is_ok(),
        "no meter, no refusal"
    );
    let err = transfer::room_ok(&dest, 4096, Some(4095)).expect_err("one byte short");
    assert_eq!(err.kind(), "no_space");
    assert_eq!(err.status_code(), 507);
    assert!(
        err.user_message().contains("4096"),
        "the message names the need: {}",
        err.user_message()
    );
    match &err {
        CoreError::NoSpace { need, have, .. } => assert_eq!((*need, *have), (4096, 4095)),
        other => panic!("wrong variant: {other:?}"),
    }
    let _ = remove_tree(dest.parent().expect("vol has a parent").as_path());
}

// ---------------------------------------------------------------- walk-closing totals

/// Pull one session paste to its end, keeping the published progress frames.
fn paste_frames(
    session: &mut Session,
    req: PasteReq,
) -> (PasteReport, Vec<zenman_core::jobs::JobProgress>) {
    let origin = session.next_origin();
    let job = match session.paste(&req, origin) {
        Ok(Receipt::Running { job, .. }) => job,
        other => panic!("a paste is a running job: {other:?}"),
    };
    let (report, events) = wait_paste(session, job);
    let frames = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::JobProgress { progress, .. } => Some(progress.clone()),
            _ => None,
        })
        .collect();
    (report, frames)
}

fn last_pair(frames: &[zenman_core::jobs::JobProgress]) -> (u64, Option<u64>) {
    let done = frames.iter().map(|p| p.files_done).max().unwrap_or(0);
    let total = frames.iter().map(|p| p.total_files).max().flatten();
    (done, total)
}

/// The merge spine counted it, the merge walk reported it: a cut onto a non-empty same-named
/// folder ends with the bar exactly closed. (The merged shell's own unit was the walk's missing
/// report, and the whole subtrees that rename away were units the count never should have asked.)
#[test]
fn a_merge_paste_closes_its_bar() {
    let root = temp_dir("merge-units");
    let mut session = open_session(&root);
    let src = mkdir(&root.join("src"));
    write(&root.join("src/f1"), b"a");
    write(&root.join("src/f2"), b"b");
    write(&root.join("src/sub/s1"), b"c");
    let dest = mkdir(&root.join("dest"));
    // A non-empty same-named folder: the rename answers `ENOTEMPTY` and the merge takes over.
    mkdir(&root.join("dest/src"));
    write(&root.join("dest/src/old"), b"z");
    // The spine: `src` + f1 + f2 + sub = 4 (`s1` travels inside sub's rename, `old` is not a
    // source unit).
    let req = PasteReq {
        sources: vec![FsPath::from_abs(src)],
        dest: dest.clone(),
        mode: PasteMode::Cut,
        policy: ConflictPolicy::Overwrite,
    };
    let (report, frames) = paste_frames(&mut session, req);
    assert!(report.placed_any(), "the merge placed its children");
    assert!(
        fs::symlink_metadata(root.join("src")).is_err(),
        "the source shell is gone"
    );
    assert!(
        fs::symlink_metadata(root.join("dest/src/old")).is_ok(),
        "the destination's own entry stays"
    );
    assert!(
        fs::symlink_metadata(root.join("dest/src/sub/s1")).is_ok(),
        "the subtree travelled in one rename"
    );
    assert_eq!(
        last_pair(&frames),
        (4, Some(4)),
        "the merge walk reported every unit the spine counted"
    );
    let _ = remove_tree(&root);
}

/// A rename-policy cut of a deep tree is one `rename(2)`: the count says 1 without walking it,
/// and the single report closes the bar — the fast path's speed is the reason it counts one.
#[test]
fn a_rename_cut_counts_one_unit_and_reports_one() {
    let root = temp_dir("rename-units");
    let mut session = open_session(&root);
    let src = mkdir(&root.join("src"));
    for n in 0..20 {
        write(&root.join(format!("src/f{n}")), b"x");
    }
    let dest = mkdir(&root.join("dest"));
    mkdir(&root.join("dest/src"));
    write(&root.join("dest/src/old"), b"z");
    let req = PasteReq {
        sources: vec![FsPath::from_abs(src)],
        dest: dest.clone(),
        mode: PasteMode::Cut,
        policy: ConflictPolicy::Rename,
    };
    let (report, frames) = paste_frames(&mut session, req);
    assert!(report.placed_any(), "the tree was renamed aside whole");
    assert!(
        fs::symlink_metadata(root.join("dest/src-1/f0")).is_ok(),
        "the whole tree moved in one rename"
    );
    assert_eq!(
        last_pair(&frames),
        (1, Some(1)),
        "one rename is one unit, counted without the walk"
    );
    let _ = remove_tree(&root);
}

/// Linking makes one symlink per top-level source; the deep folder's contents are not entries
/// the walk visits, and the batch report carries the unit per link made.
#[test]
fn a_link_paste_counts_and_reports_one_unit_per_link() {
    let root = temp_dir("link-units");
    let mut session = open_session(&root);
    let a = write(&root.join("a"), b"a");
    let dir = mkdir(&root.join("d"));
    write(&root.join("d/deep"), b"x");
    let dest = mkdir(&root.join("dest"));
    let req = paste_req(vec![a, dir], dest.clone(), PasteMode::Link);
    let (report, frames) = paste_frames(&mut session, req);
    assert!(report.placed_any(), "two links were placed");
    assert_eq!(
        last_pair(&frames),
        (2, Some(2)),
        "one unit per link, none for the linked folder's contents"
    );
    let _ = remove_tree(&root);
}

//! §12's Size Tree API surface, and §11.3's fresh measurement, as contracts (design §16 step 9).
//!
//! The four facades the future Size Tree will call — [`Session::size_subtree`],
//! [`Session::size_subtree_known`], [`Session::size_largest`], [`Session::size_prune_before`] — and
//! the engine entry point [`Session::dir_size_fresh`] that `Folder size ▸ Recalculate` answers with.
//! There is no tree widget here: §17.1 keeps the renderer future work, and this file's whole reason
//! to exist is §12's line "an API nobody has called is how you get a bad API".
//!
//! # The tree
//!
//! Every number below is a sum the reader can check by eye:
//!
//! ```text
//! root/                 root/a.txt 1 B · root/docs/a1.txt 10 B · root/docs/z/z1.txt 100 B
//!   a.txt                                        · root/docs-backup/b1.txt 1 000 B
//!   docs/        → root          = 1 111 B, 4 files
//!     a1.txt     → docs          =   110 B, 2 files
//!     z/         → docs/z        =   100 B, 1 file
//!       z1.txt   → docs-backup   = 1 000 B, 1 file
//!   docs-backup/
//!     b1.txt
//! ```
//!
//! The two sibling names are chosen so **pre-order and text order disagree**: `docs` and
//! `docs-backup` sort `docs`, `docs-backup`, `docs/z` as strings (`-` is 0x2D, below `/` at 0x2F),
//! but the key space puts a parent's child directly after the parent, because the separator is
//! `\0` — below every byte a name may hold (§4 rule 1). That is the one shape that proves a scan
//! answered in the tree's order rather than in whatever order a `BTreeMap` of strings would give.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

// Scratch naming, recursive delete and stale-tree reaping: the shared test-support module.
#[path = "../src/scratch.rs"]
mod scratch;

use zenman_core::events::EngineEvent;
use zenman_core::jobs::{CancelToken, JobId, JobStatus};
use zenman_core::limits::Limits;
use zenman_core::path::AbsPath;
use zenman_core::platform::Env;
use zenman_core::services::dirs::{
    CountingSource, DirService, DirSizeOpts, DirSizeStat, OsDirRead, SilentSink,
};
use zenman_core::services::sizes::SizeService;
use zenman_core::session::{Receipt, Session, SessionPaths};
use zenman_core::store::config::ZenConfig;
use zenman_core::store::sizes::{F_FROM_CACHE, F_PARTIAL, F_SUBTREE_KNOWN, SizeKey, SizeRecord};

/// The four directory rows of [`tree`], in the order §12 promises.
const PRE_ORDER: [&str; 4] = ["root", "root/docs", "root/docs/z", "root/docs-backup"];

/// The same four rows sorted as **text**, which is the shape the scan must *not* answer with.
const TEXT_ORDER: [&str; 4] = ["root", "root/docs", "root/docs-backup", "root/docs/z"];

/// The four rows' own totals, in [`PRE_ORDER`].
const BYTES: [u64; 4] = [1_111, 110, 100, 1_000];

// ------------------------------------------------------------------------------------- the fixture

/// Build the documented tree under `base` and return its `root`.
fn tree(base: &Path) -> AbsPath {
    let root = base.join("root");
    for (name, bytes) in [
        ("a.txt", 1usize),
        ("docs/a1.txt", 10),
        ("docs/z/z1.txt", 100),
        ("docs-backup/b1.txt", 1_000),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent directory")).expect("mkdir");
        std::fs::write(&path, vec![b'x'; bytes]).expect("write");
    }
    abs(&root)
}

/// The path of one directory of [`tree`], named the way the rows are named here.
fn node(root: &AbsPath, name: &str) -> AbsPath {
    let mut path = root.as_path().to_path_buf();
    for part in name.split('/').skip_while(|p| *p == "root") {
        path.push(part);
    }
    abs(&path)
}

fn abs(path: &Path) -> AbsPath {
    AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A session over `base`. Its **data directory is `base/.run`**, a sibling of the measured tree and
/// never an ancestor: §9.5 refuses to cache rows under the data directory, so a fixture that nested
/// the tree inside it would measure nothing and assert nothing.
fn open_session(base: &Path) -> Session {
    let (session, notes) = Session::open(
        session_paths(base, false),
        ZenConfig::default(),
        real_env(),
        Limits::default(),
    )
    .expect("a session over a clean scratch directory opens");
    assert!(notes.is_empty(), "nothing here is damaged: {notes:?}");
    session
}

/// As [`open_session`], but durable: `database` names a real file, so [`SessionPaths::sizes_db`]
/// puts `sizes.redb` beside it (§14) and a prune can be proven against a **reopen**.
fn open_durable_session(base: &Path) -> Session {
    let session = open_session_at(session_paths(base, true));
    wait_for_size_cache(&session);
    session
}

fn open_session_at(paths: SessionPaths) -> Session {
    let (session, notes) =
        Session::open(paths, ZenConfig::default(), real_env(), Limits::default())
            .expect("a session over a clean scratch directory opens");
    assert!(notes.is_empty(), "nothing here is damaged: {notes:?}");
    session
}

/// As [`open_durable_session`], with `size_cache_max_age` off: the tests below date rows by hand
/// at epoch scale (1970-2001), which the shipped 30-day default would make expired **and**
/// delete at the next open (§13's startup vacuum). A test about that vacuum sets the age itself;
/// tests that are not, turn it off so their hand-dated rows mean what they say.
fn open_durable_session_undated(base: &Path) -> Session {
    let limits = Limits {
        size_cache_max_age: None,
        ..Limits::default()
    };
    let (session, notes) = Session::open(
        session_paths(base, true),
        ZenConfig::default(),
        real_env(),
        limits,
    )
    .expect("a session over a clean scratch directory opens");
    assert!(notes.is_empty(), "nothing here is damaged: {notes:?}");
    wait_for_size_cache(&session);
    session
}

fn session_paths(base: &Path, durable: bool) -> SessionPaths {
    let run = base.join(".run");
    std::fs::create_dir_all(run.join("probe")).expect("probe dir");
    let database = durable.then(|| run.join("zen-man.db"));
    SessionPaths::new(
        run.join("config.json"),
        run.join("action.log"),
        database,
        run.join("probe"),
    )
    .with_db_open(1, std::time::Duration::from_millis(1))
}

fn real_env() -> Arc<dyn Env> {
    zenman_core::platform::default_env()
}

/// Wait for the size cache's worker to report its open outcome. `Session::open` deliberately does
/// not wait (§14: startup must not be slowed by the file), so a test that reads the store has to.
fn wait_for_size_cache(session: &Session) {
    for _ in 0..2_500 {
        if session.size_cache().is_ready() {
            if let Some(reason) = session.size_cache().failure_note() {
                panic!("the size cache degraded: {reason}");
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("the size cache never reported its open");
}

/// One subtree answer as `(tree-relative name, bytes)` pairs, in the order the facade returned them
/// — the shape every ordering assertion below is written against.
fn rows(session: &Session, root: &AbsPath, limit: usize) -> Vec<(String, u64)> {
    let base = root.as_path();
    session
        .size_subtree(root, limit)
        .into_iter()
        .map(|(path, record)| {
            let rel = path
                .as_path()
                .strip_prefix(base)
                .unwrap_or(path.as_path())
                .to_string_lossy()
                .to_string();
            let name = if rel.is_empty() {
                "root".to_string()
            } else {
                format!("root/{rel}")
            };
            (name, record.bytes)
        })
        .collect()
}

/// The names of a subtree answer.
fn names(session: &Session, root: &AbsPath, limit: usize) -> Vec<String> {
    rows(session, root, limit)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Hand the test a row with a chosen `walked_at`: [`SizeService::record_walk`] is the public door
/// the engine itself walks through, and the only way to get **old** rows without a clock the
/// product does not have.
fn aged_at(path: &AbsPath, bytes: u64, files: u64, walked_at: i64) -> (SizeKey, SizeRecord) {
    (
        SizeKey::host(path),
        SizeRecord {
            bytes,
            files,
            dirs: 0,
            walked_at,
            flags: 0,
        },
    )
}

/// Drain events until the size walk `job` has answered, and hand back its number: the walk is a
/// worker thread, and the answer a caller sees is the broadcast `Session::poll_at` synthesises from
/// the job's payload (`EngineEvent::DirSizeReady`, plan §4.1).
fn wait_for_walk(session: &mut Session, job: JobId) -> DirSizeStat {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        for event in session.poll() {
            match event {
                EngineEvent::DirSizeReady { stat, .. } => return stat,
                EngineEvent::JobFinished {
                    id, outcome, error, ..
                } if id == job && !matches!(outcome.status, JobStatus::Done) => {
                    panic!(
                        "the walk ended {:?}: {:?}",
                        outcome.status,
                        error.map(|e| e.user_message())
                    );
                }
                _ => {}
            }
        }
        if std::time::Instant::now() >= deadline {
            panic!("the size walk never answered");
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The walk every test here starts from: synchronous and **cold** (`prune: false`, §8.7), so the
/// rows are read off this tree rather than credited from anything a previous run left behind.
fn cold_walk(session: &Session, path: &AbsPath) -> DirSizeStat {
    session
        .dir_size_walk(
            path,
            &DirSizeOpts {
                prune: false,
                ..DirSizeOpts::default()
            },
            &CancelToken::new(),
            &SilentSink,
        )
        .expect("cold walk")
}

// ---------------------------------------------------------------------------- §12: `size_subtree`

/// §12's first row: one call paints the root and **every** directory inside it, in the tree's own
/// order. The order is not cosmetic — the renderer indents by walking the list, so a text-ordered
/// answer would draw `docs/z` as a sibling of `docs`.
#[test]
fn a_walked_tree_answers_size_subtree_in_pre_order_with_every_descendant() {
    let base = scratch::create("contract-sizes-subtree");
    let root = tree(&base);
    let session = open_session(&base);

    let stat = cold_walk(&session, &root);
    assert_eq!(
        (stat.bytes, stat.files_count),
        (1_111, 4),
        "1 + 10 + 100 + 1 000 over four files, so the rows the scan returns are this walk's own"
    );

    let got = rows(&session, &root, 100);
    let order: Vec<&str> = got.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        order, PRE_ORDER,
        "parent, then its children, then its sibling"
    );
    assert_ne!(
        order, TEXT_ORDER,
        "and not the order a text sort of the same four names gives"
    );
    assert_eq!(
        got.iter().map(|(_, bytes)| *bytes).collect::<Vec<u64>>(),
        BYTES,
        "every row is that directory's own total, not the root's repeated"
    );

    // The cap cuts the **tail**: the tree view pages down the tree, so the front is the useful part.
    assert_eq!(
        rows(&session, &root, 2),
        vec![("root".to_string(), 1_111), ("root/docs".to_string(), 110),],
        "`limit` keeps the head of the pre-order"
    );
    assert!(
        rows(&session, &root, 0).is_empty(),
        "a zero limit asks for nothing"
    );

    // §6: the flag on the root is what makes the list above a *complete* picture, and the next test
    // is the case where it is not.
    let head = session.size_subtree(&root, 1);
    let head = head
        .first()
        .map(|(_, record)| record)
        .expect("a walked root has its own row");
    assert!(head.has_flag(F_SUBTREE_KNOWN), "one scan is the whole tree");

    // A subtree nobody ever walked answers empty — the `--` of the tree view, not a zero-sized node.
    assert!(
        names(&session, &node(&root, "root/nothing-here"), 10).is_empty(),
        "an unknown subtree has no rows to paint"
    );

    scratch::remove_tree(&base).expect("clean up");
}

/// A scan that is *missing* a child must say so, because the tree view's next question is "which
/// children still need a walk" (§12's second row). §9.5's refusal is the honest hole: the missing
/// subtree can never gain a row, so a flag that promised completeness there would be a lie the Size
/// Tree would render as a folder that looks fully measured.
#[test]
fn size_subtree_known_is_false_for_a_tree_with_a_hole() {
    let base = scratch::create("contract-sizes-hole");
    let root = tree(&base);
    let session = open_session(&base);

    session
        .size_cache()
        .add_denied(&SizeKey::host(&node(&root, "root/docs-backup")));
    cold_walk(&session, &root);

    assert_eq!(
        names(&session, &root, 100),
        ["root", "root/docs", "root/docs/z"],
        "the scan answers what exists, and the refused subtree simply is not there"
    );
    assert!(
        !session.size_subtree_known(&root),
        "a child with no row under a parent that has one is a hole, and the flag says false"
    );
    assert!(
        session.size_subtree_known(&node(&root, "root/docs")),
        "`docs`' own children are all present, so *its* picture is complete: the hole is not \
         inherited upward as a false negative"
    );

    scratch::remove_tree(&base).expect("clean up");
}

/// §12's "no disk reads". **The counting seam is `DirService`'s, not `Session`'s**: `Session::open`
/// hard-wires `OsDirRead` (`session.rs`, the `let source: Arc<dyn FsSource>` line), so a `Session`
/// cannot be handed a [`CountingSource`] and the proof is made one level down, against the same
/// [`SizeService`] the facades read. Two claims, both measured:
///
/// * a **pruning walk** reads its own root and nothing inside it (§8.2 — the rows are the answer);
/// * the **scan** is answered from the rows, with no walk behind it (§12's first table row: one
///   `range` scan of a pre-order key space, and the tree it paints is complete because of D6).
#[test]
fn a_walked_subtree_is_credited_and_scanned_from_the_rows() {
    let base = scratch::create("contract-sizes-nodisk");
    let root = tree(&base);
    let docs = node(&root, "root/docs");

    let counting = Arc::new(CountingSource::new(Arc::new(OsDirRead)));
    let limits = Arc::new(Limits::default());
    let sizes = SizeService::memory_only(&limits);
    let dirs = DirService::new(counting.clone(), limits, Arc::clone(&sizes));
    let cancel = CancelToken::new();

    // Cold: `docs` and `docs/z` are both read, and the rows are written (§15's fan-out).
    let cold = dirs
        .dir_size(&docs, &DirSizeOpts::default(), &cancel, &SilentSink)
        .expect("cold walk");
    assert_eq!(
        (cold.bytes, cold.files_count),
        (110, 2),
        "the tree's `docs`"
    );
    let after_cold = counting.reads();
    assert_eq!(after_cold, 2, "one `read_dir` for `docs`, one for `docs/z`");

    // The same walk again, with the rows in place: the descendant is credited, so the subtree is
    // not read. One `read_dir` is the root's own — the walk always re-reads its root (§8.7).
    let warm = dirs
        .dir_size(&docs, &DirSizeOpts::default(), &cancel, &SilentSink)
        .expect("pruned walk");
    assert_eq!(
        (warm.bytes, warm.files_count),
        (110, 2),
        "the same number, assembled from rows"
    );
    assert_eq!(
        counting.reads() - after_cold,
        1,
        "exactly one `read_dir` for a second walk of a measured subtree: `docs/z` was credited (§8.2)"
    );

    // And the scan the Size Tree answers from. What is asserted is that the picture came from the
    // rows: `SizeService` owns no `FsSource` at all, so no `counting.reads()` could move here — the
    // earlier version of this block compared the counter with itself and could not fail (review
    // finding 7b). "no disk reads" is a *structural* claim about this type, and the halves above are
    // the measurable ones: a walk that stopped crediting rows costs a `read_dir` and dies there.
    let scanned = sizes.subtree(&SizeKey::host(&docs), 100);
    assert_eq!(
        scanned.len(),
        2,
        "`docs` and `docs/z`, straight out of the cache — the scan's whole picture, no walk behind it"
    );
    assert_eq!(
        scanned[0].0,
        SizeKey::host(&docs),
        "pre-order: the subject first, its child next (§12)"
    );

    scratch::remove_tree(&base).expect("clean up");
}

// ------------------------------------------------------------------------------ §13: `size_largest`

/// §13's analytics question, capped: descending by bytes, never more than `n`, and the `n` it keeps
/// are the head of the same order the uncapped answer has. The implementation is a full scan into a
/// heap of `n` entries (`LargestHeap`, `store/sizes.rs`), whose whole discipline is that a row is
/// compared against the worst survivor **before** its key is cloned — which is a claim about
/// allocations, so what is asserted here is the behaviour that discipline could break: a heap that
/// evicted the wrong row, or a sort that ran the other way, both die on these lines.
#[test]
fn size_largest_answers_descending_capped_and_the_cap_keeps_the_same_head() {
    let base = scratch::create("contract-sizes-largest");
    let root = tree(&base);
    let session = open_session(&base);
    cold_walk(&session, &root);

    let all = session.size_largest(99);
    let bytes: Vec<u64> = all.iter().map(|(_, record)| record.bytes).collect();
    assert_eq!(
        bytes,
        [1_111, 1_000, 110, 100],
        "descending by bytes — which is *not* the pre-order of the same rows (§12's other question)"
    );
    let who: Vec<String> = all
        .iter()
        .map(|(key, _)| {
            key.host_abs()
                .expect("a `fs:` key names a host path")
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(who.len(), 4, "one row per directory the walk visited");
    assert!(
        who.iter().all(|p| p.contains("root")),
        "the keys are this tree's own: {who:?}"
    );

    for cap in [1, 2, 3] {
        let capped = session.size_largest(cap);
        assert_eq!(
            capped.len(),
            cap,
            "a cap of {cap} answers {cap} rows, no more"
        );
        assert_eq!(
            capped
                .iter()
                .map(|(_, record)| record.bytes)
                .collect::<Vec<u64>>(),
            bytes[..cap],
            "and they are the first {cap} of the uncapped answer, in the same order"
        );
    }
    assert!(
        session.size_largest(0).is_empty(),
        "a cap of zero is nothing, not a full scan"
    );

    scratch::remove_tree(&base).expect("clean up");
}

/// A bytes-tie is broken by the key, which *is* the pre-order (§13's stable ties). `docs/z` and a
/// second 100-byte directory are made equal on purpose, and the answer must not depend on which
/// one the scan happened to reach first.
#[test]
fn size_largest_breaks_a_bytes_tie_in_pre_order() {
    let base = scratch::create("contract-sizes-tie");
    let root = tree(&base);
    // Make `docs` and `docs-backup` both exactly 100 bytes, so the tie is between a parent and its
    // sibling — and the deeper `docs/z` (100 as well) ties with both.
    std::fs::write(base.join("root/docs/a1.txt"), vec![b'x'; 0]).expect("empty a1");
    std::fs::write(base.join("root/docs-backup/b1.txt"), vec![b'x'; 100]).expect("rewrite b1");
    let session = open_session(&base);
    cold_walk(&session, &root);

    let top = session.size_largest(4);
    assert_eq!(
        top.iter().map(|(_, r)| r.bytes).collect::<Vec<u64>>(),
        vec![201, 100, 100, 100],
        "the root's 201 first, then the three 100-byte directories"
    );
    let order: Vec<String> = top
        .iter()
        .skip(1)
        .map(|(key, _)| {
            key.host_abs()
                .expect("a host key")
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(
        order[0],
        root.as_path().join("docs").to_string_lossy(),
        "the pre-order-first tie wins the first slot: {order:?}"
    );
    assert_eq!(
        order[1],
        root.as_path().join("docs/z").to_string_lossy(),
        "…then `docs`' own child, before the sibling that text-sorts between them: {order:?}"
    );

    scratch::remove_tree(&base).expect("clean up");
}

// --------------------------------------------------------------------------- §13: `size_prune_before`

/// §13's `largest` over a **durable** cache, where the mirror is a window on the file and so every
/// mirrored key also exists in the file. The memory-only contract tests above cannot see that
/// shape at all — `reader()` is `None`, so exactly one layer answers — which is how a merge with no
/// key identity between the layers reached a commit: `size_largest(4)` over four directories
/// answered with two, twice each (review finding 2).
#[test]
fn size_largest_merges_the_two_layers_by_key_and_names_each_directory_once() {
    let base = scratch::create("contract-sizes-merge");
    let root = tree(&base);
    let docs = node(&root, "root/docs");
    let session = open_durable_session(&base);
    cold_walk(&session, &root);
    session.flush_sizes();

    // …and now re-measure `docs` into the **mirror only**: §9.3 makes an insert durable lazily, and
    // nothing here flushes, so the file keeps answering 110 B for a directory whose fresher total
    // is 900 B. Both layers are in front of the merge, which is the shape the fix is for.
    let proof = session.size_cache().proof(&SizeKey::host(&root));
    session
        .size_cache()
        .record_walk(&proof, vec![aged_at(&docs, 900, 2, 100)]);

    let name = |key: &SizeKey| {
        key.host_abs()
            .map(|abs| abs.to_string_lossy().to_string())
            .unwrap_or_else(|| key.to_string())
    };
    let all = session.size_largest(99);
    let mut once: Vec<String> = all.iter().map(|(key, _)| name(key)).collect();
    let distinct = {
        let mut sorted = once.clone();
        sorted.sort();
        sorted.dedup();
        sorted.len()
    };
    assert_eq!(
        distinct,
        all.len(),
        "one row per directory, not one per layer: {once:?}"
    );
    assert_eq!(
        all.len(),
        4,
        "the four directories of the tree — the file's rows and the mirror's are the same four"
    );
    assert_eq!(
        all.iter()
            .map(|(_, record)| record.bytes)
            .collect::<Vec<u64>>(),
        [1_111, 1_000, 900, 100],
        "descending by bytes, with the **mirror's** 900 for `docs` where the file still says 110"
    );
    once.sort();
    assert!(
        once.iter().any(|p| p.ends_with("/docs")),
        "`docs` is in the answer once: {once:?}"
    );
    // The cap is the second half of the defect: with the duplicate in the way, `n` was spent on
    // the same directory twice and the answer named fewer places than it had rows.
    let top_two = session.size_largest(2);
    assert_eq!(
        top_two
            .iter()
            .map(|(_, record)| record.bytes)
            .collect::<Vec<u64>>(),
        [1_111, 1_000],
        "two rows, two different directories: the root and `docs-backup`"
    );
    assert_ne!(
        top_two[0].0, top_two[1].0,
        "and a cap of two never spends a slot on a mirror of the row it already has"
    );

    scratch::remove_tree(&base).expect("clean up");
}

/// §13's other user-triggered scan: delete **exactly** the rows older than an epoch, and keep them
/// deleted across a process boundary — which is the whole point of routing the delete through the
/// worker's write transaction (§7) instead of dropping mirror rows on the floor.
#[test]
fn size_prune_before_deletes_exactly_the_old_rows_and_survives_a_reopen() {
    let base = scratch::create("contract-sizes-prune");
    let root = tree(&base);
    let docs = node(&root, "root/docs");
    let z = node(&root, "root/docs/z");
    let backup = node(&root, "root/docs-backup");

    {
        let session = open_durable_session_undated(&base);
        cold_walk(&session, &root);
        // Three rows dated by hand. The ages are the 1970s, so no clock skew, and no `walked_at`
        // the cold walk wrote just now, can cross the cut.
        let proof = session.size_cache().proof(&SizeKey::host(&root));
        session.size_cache().record_walk(
            &proof,
            vec![
                aged_at(&docs, 110, 2, 100),
                aged_at(&z, 100, 1, 200),
                aged_at(&backup, 1_000, 1, 1_000_000_000),
            ],
        );
        session.flush_sizes();

        assert_eq!(
            session.size_prune_before(150),
            1,
            "only `docs` (`walked_at` 100) is strictly older than 150"
        );
        assert_eq!(
            names(&session, &root, 100),
            ["root", "root/docs/z", "root/docs-backup"],
            "the young rows survive, and `docs/z` stays under a parent whose row is gone: the scan \
             is a range, not a join"
        );
        assert_eq!(
            session.size_prune_before(150),
            0,
            "a second prune at the same epoch deletes nothing twice"
        );
    }

    // A cold process: no mirror, so every answer below came out of `sizes.redb`.
    let session = open_durable_session_undated(&base);
    assert!(
        session
            .cached_dir_sizes(std::slice::from_ref(&docs))
            .first()
            .is_some_and(|row| row.is_none()),
        "the pruned row stayed deleted (§9.3: losing a delete is the wrong number, not a lost re-walk)"
    );
    assert_eq!(
        session
            .cached_dir_sizes(&[z.clone(), backup.clone()])
            .iter()
            .map(|row| row.as_ref().map(|stat| stat.bytes))
            .collect::<Vec<Option<u64>>>(),
        vec![Some(100), Some(1_000)],
        "and the rows the prune was told to leave read back like any other stored row"
    );
    assert_eq!(
        names(&session, &root, 100),
        ["root", "root/docs/z", "root/docs-backup"],
        "the tree the file still describes, after a reopen"
    );

    scratch::remove_tree(&base).expect("clean up");
}

// ------------------------------------------------------------------------ §11.3: `dir_size_fresh`

/// The reason §8.7 gave the walk a `prune` flag at all: a **pruning** walk credits a child's clean
/// row, so it cannot re-measure the one row the caller distrusts. [`Session::dir_size_fresh`]
/// deletes the rows first (§9.2's shape) and then walks with `prune: false` (§8.7), so the number
/// it lands is read off the disk — which is §2's manual repair, and §11.3's `Recalculate`.
#[test]
fn a_fresh_walk_measures_the_children_a_pruning_walk_would_have_credited() {
    let base = scratch::create("contract-sizes-fresh");
    let root = tree(&base);
    let mut session = open_session(&base);
    cold_walk(&session, &root);

    // A foreign write inside the tree, reported by nobody — §2's admitted hole. The rows are still
    // "clean", so the cache believes a total that is now 500 bytes short.
    std::fs::write(base.join("root/docs-backup/b1.txt"), vec![b'x'; 1_500]).expect("foreign write");

    // A *pruning* walk of the same root answers with the cached number: that is what §8.2 buys, and
    // exactly why it cannot be the repair.
    let credited = session
        .dir_size_walk(
            &root,
            &DirSizeOpts::default(),
            &CancelToken::new(),
            &SilentSink,
        )
        .expect("pruning walk");
    assert_eq!(
        credited.bytes, 1_111,
        "`docs-backup`'s clean row was credited rather than read, so the stale total stands"
    );

    let origin = session.next_origin();
    let Receipt::Running { job, .. } = session.dir_size_fresh(&root, origin) else {
        panic!("a fresh walk is a job: a home directory is not a frame's work (§8.7)");
    };
    let stat = wait_for_walk(&mut session, job);
    assert_eq!(
        (stat.bytes, stat.files_count),
        (1_611, 4),
        "1 + 10 + 100 + 1 500: the fresh walk re-read the child the other walk believed"
    );

    let after = rows(&session, &root, 100);
    assert_eq!(
        after.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        PRE_ORDER,
        "and the fan-out re-seeded a row for every directory on the way"
    );
    assert_eq!(
        after
            .iter()
            .find(|(name, _)| name == "root/docs-backup")
            .map(|(_, bytes)| *bytes),
        Some(1_500),
        "`docs-backup`'s own row is the new number, not the old one re-labelled"
    );
    assert!(
        session
            .size_subtree(&root, 100)
            .iter()
            .all(|(_, record)| !record.has_flag(F_FROM_CACHE)),
        "a walk that credits nothing writes no `F_FROM_CACHE` row (§8.7: the flag marks a total \
         that took a shortcut, and this one took none)"
    );

    scratch::remove_tree(&base).expect("clean up");
}

/// The delete half of [`Session::dir_size_fresh`], proven on the one row the fresh walk is
/// **forbidden** to write — its own parent. §8.3 drops any row above the walk's root, so an
/// ancestor that the reset removed stays removed no matter when the job lands: the assertion cannot
/// race the thread it is about.
#[test]
fn a_fresh_walk_forgets_its_key_its_subtree_and_its_ancestor_chain() {
    let base = scratch::create("contract-sizes-fresh-chain");
    let root = tree(&base);
    let docs = node(&root, "root/docs");
    let mut session = open_session(&base);
    cold_walk(&session, &root);
    assert!(
        session
            .cached_dir_sizes(std::slice::from_ref(&root))
            .first()
            .is_some_and(|row| row.is_some()),
        "the parent has a row before the reset"
    );

    let origin = session.next_origin();
    let Receipt::Running {
        job,
        origin: echoed,
    } = session.dir_size_fresh(&docs, origin)
    else {
        panic!("a fresh walk is a job");
    };
    assert_eq!(
        echoed, origin,
        "the origin comes back to sender (plan §4.3)"
    );
    assert!(
        session
            .cached_dir_sizes(std::slice::from_ref(&root))
            .first()
            .is_some_and(|row| row.is_none()),
        "§9.2 rule 3: every strict ancestor went with the reset, and this walk may not write `root`"
    );
    assert!(
        !session.size_subtree_known(&root),
        "so the parent's promise of a complete picture went too, which is what the listing's `--` \
         is answering to (§6)"
    );

    let stat = wait_for_walk(&mut session, job);
    assert_eq!(
        (stat.bytes, stat.files_count),
        (110, 2),
        "the subtree was re-measured, not re-believed"
    );
    assert_eq!(
        names(&session, &root, 100),
        ["root/docs", "root/docs/z", "root/docs-backup"],
        "`root`'s own row is still absent: `Recalculate` on a row repairs that subtree, and the \
         directory that *contains* it goes back to unknown — the honest direction for a repair \
         (§2: `--` is always preferred to a stale number)"
    );

    scratch::remove_tree(&base).expect("clean up");
}

// ------------------------------------------------------------------- §12/D10: `dir_size_records`

/// [`Session::dir_sizes`] is the projection: `(bytes, files)`, the pair a listing's size cell
/// renders. [`Session::dir_size_records`] is the same batch in the row the store actually holds,
/// **flags included** — and the flags are the half a Size Tree cannot do without: §10's `~` is
/// [`F_PARTIAL`], and §12's "is the picture complete?" is [`F_SUBTREE_KNOWN`].
///
/// Mirrors [`a_walked_subtree_is_credited_and_scanned_from_the_rows`]'s walk, on a tree with one
/// unreadable directory added, so a real `F_PARTIAL` row exists to lose:
#[test]
fn the_record_batch_keeps_the_flags_the_size_batch_projects_away() {
    let base = scratch::create("contract-sizes-records");
    let root = tree(&base);
    // A directory the walk cannot read: it gets its own `0/0` row, flagged partial, and it drags
    // the `F_SUBTREE_KNOWN` promise off every ancestor (§8.2, §8.5).
    let noread = node(&root, "root/noread");
    std::fs::create_dir_all(noread.as_path()).expect("the unreadable directory");
    std::fs::write(noread.as_path().join("hidden.bin"), vec![b'x'; 100]).expect("a file");
    std::fs::set_permissions(noread.as_path(), std::fs::Permissions::from_mode(0o000))
        .expect("chmod the fixture directory");
    let session = open_session(&base);
    cold_walk(&session, &root);

    // Both batches, the same two paths, the same order.
    let docs = node(&root, "root/docs");
    let refs = [&noread, &docs];
    let records = session.dir_size_records(&refs);
    let sizes = session.dir_sizes(&refs);
    assert_eq!(
        records.len(),
        refs.len(),
        "one answer per question, in the order they were asked"
    );
    // The projection claim, checked row for row rather than asserted in a comment: `dir_sizes` is
    // `dir_size_records(..).map(SizeRecord::sizes)`, so the number the two agree on is one answer.
    let projected: Vec<_> = records
        .clone()
        .into_iter()
        .map(|row| row.map(SizeRecord::sizes))
        .collect();
    assert_eq!(
        projected, sizes,
        "the same rows, projected — the two facades cannot disagree about a total"
    );

    // The unreadable row: a `0/0` total, and the flag that says it is a **lower bound**.
    let partial = records[0].expect("`noread` got a row even though it could not be read (§8.5)");
    assert_eq!(
        (partial.bytes, partial.files),
        (0, 0),
        "the bytes it could not see are not in the total"
    );
    assert!(
        partial.has_flag(F_PARTIAL),
        "and the row says so — the flag `FileSizes` has no field for: {:?}",
        sizes[0]
    );
    assert!(
        !partial.has_flag(F_SUBTREE_KNOWN),
        "an unreadable directory cannot promise its children have rows"
    );
    // The readable sibling: a clean row, the same number out of both facades.
    let clean = records[1].expect("`docs` was walked");
    assert_eq!((clean.bytes, clean.files), (110, 2), "the tree's `docs`");
    assert!(
        !clean.has_flag(F_PARTIAL),
        "a whole walk is not a lower bound"
    );
    assert_eq!(
        sizes[1],
        Some(clean.sizes()),
        "…and both facades agree on its number"
    );
    // The root: partial *and* not known, because the loss propagates (§8.2) — the exact pair of
    // flags §8.4's gate reads through `size_subtree_known`, and the reason one walk of an
    // unreadable tree never becomes a walk per frame.
    let root_record = session.dir_size_records(&[&root])[0].expect("the root has its own row");
    assert!(
        root_record.has_flag(F_PARTIAL),
        "the root's total is a lower bound"
    );
    assert!(
        !session.size_subtree_known(&root),
        "and the picture is not complete: the flag the Size Tree's gate is built on"
    );
    // A path nobody measured answers `None` in both shapes, never a zero.
    let missing = node(&root, "root/no-such-directory");
    assert_eq!(session.dir_size_records(&[&missing]), vec![None]);
    assert_eq!(session.dir_sizes(&[&missing]), vec![None]);

    std::fs::set_permissions(noread.as_path(), std::fs::Permissions::from_mode(0o755))
        .expect("restore the mode so the tree can be reaped");
    scratch::remove_tree(&base).expect("clean up");
}

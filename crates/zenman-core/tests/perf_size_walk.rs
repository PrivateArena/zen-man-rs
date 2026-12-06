//! The size walk at the size the design claims to survive (`docs/size-cache-design.md` §8.1's
//! "constant memory, unlike legacy's `map[string]DirSizeInfo` over the whole tree", §18's measurement
//! plan).
//!
//! Same shape as `perf_batch_rename.rs` / `perf_frame.rs`, which are the precedents this follows: a
//! **separate perf target**, run on every `cargo xtask ci` (this repo bans `#[ignore]` — an ignored
//! test is a gate that is green by absence), printing what it measured. It lives in its own binary
//! on purpose: the tree it builds is ~21 000 `mkdir`s, and in `--lib` that storm runs on a worker
//! thread next to `services::sizes`' timing gate, which has a 100 ms bound and does not deserve the
//! company.
//!
//! # What is actually asserted, and what is only printed
//!
//! The memory bound is **structural** — the walk holds one frame per *open* directory and
//! hands its rows to the cache in batches of 1 024, so nothing in it is proportional to the size of
//! the tree — and a test cannot observe a data structure another module owns. What a test CAN say is
//! the two things that would break if the bound were a lie:
//!
//! * **every** directory of a 20 721-directory tree has a row after one walk (a whole-tree map is
//!   not needed to produce them, and a leak would show as rows missing from a capped mirror);
//! * the warm walk reads **one** directory. That is the prune, at scale: 20 721 `readdir`s cold
//!   against 1 warm, with an identical answer, which is also the proof that the fan-out's rows are
//!   the ones the walk prunes on.
//!
//! The wall time is printed, never bounded: a CI box that is busy must not turn a 60 ms walk into a
//! red gate. `cargo test --release -p zenman-core --test perf_size_walk` prints the number §18 asked
//! for in the profile the design's cost claims were written against.

use std::sync::Arc;

// Scratch naming, recursive delete and stale-tree reaping: the shared test-support module.
#[path = "../src/scratch.rs"]
mod scratch;

use zenman_core::jobs::CancelToken;
use zenman_core::limits::Limits;
use zenman_core::path::AbsPath;
use zenman_core::services::dirs::{
    CountingSource, DirService, DirSizeOpts, FsSource, OsDirRead, SilentSink,
};
use zenman_core::services::sizes::SizeService;
use zenman_core::store::sizes::SizeKey;

/// Directories at the leaf level: 20 × 20 × [`LEAVES_PER_BRANCH`] = 20 000.
const BRANCHES: usize = 20;
const TWIGS: usize = 20;
const LEAVES_PER_BRANCH: usize = 50;
/// The chain that proves the stack, not the call graph, is doing the recursion.
const DEEP: usize = 300;

fn abs_path(p: &std::path::Path) -> AbsPath {
    AbsPath::try_from(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// One walk, timed, of a generated tree: 20 branches × 20 twigs × 50 leaves, a file in each of the
/// 400 twigs, and a 300-deep chain hanging off the first leaf.
#[test]
fn a_twenty_thousand_directory_tree_walks_prunes_and_fans_out() {
    let root = scratch::Scratch::new("perf-size-walk");
    let tree = root.join("tree");
    let mut leaves = 0usize;
    for a in 0..BRANCHES {
        let one = tree.join(format!("d{a:02}"));
        std::fs::create_dir_all(&one).expect("level 1");
        for b in 0..TWIGS {
            let two = one.join(format!("e{b:02}"));
            std::fs::create_dir_all(&two).expect("level 2");
            std::fs::write(two.join("f.txt"), b"12345").expect("a file");
            for c in 0..LEAVES_PER_BRANCH {
                std::fs::create_dir_all(two.join(format!("g{c:02}"))).expect("level 3");
                leaves += 1;
            }
        }
    }
    let mut deep = tree.join("d00/e00/g00");
    for i in 0..DEEP {
        deep = deep.join(format!("x{i}"));
    }
    std::fs::create_dir_all(&deep).expect("the deep chain");
    std::fs::write(deep.join("bottom.txt"), b"678").expect("the deep file");
    assert_eq!(
        leaves, 20_000,
        "the generated tree is the one the timing means"
    );
    // root + branches + twigs + leaves + the chain.
    let dirs = 1 + BRANCHES + BRANCHES * TWIGS + leaves + DEEP;

    let limits = Arc::new(Limits {
        // The test asserts on every row of the tree, so the mirror must not evict one: the headroom
        // is explicit instead of relying on the scratch key length staying short.
        size_cache_mirror_bytes: 64 * 1024 * 1024,
        ..Limits::default()
    });
    let counter = Arc::new(CountingSource::new(Arc::new(OsDirRead) as Arc<dyn FsSource>));
    let sizes = SizeService::memory_only(&limits);
    let svc = DirService::new(
        Arc::clone(&counter) as Arc<dyn FsSource>,
        Arc::clone(&limits),
        Arc::clone(&sizes),
    );
    let key = SizeKey::host(&abs_path(&tree));

    let started = std::time::Instant::now();
    let cold = svc
        .dir_size(
            &abs_path(&tree),
            &DirSizeOpts::default(),
            &CancelToken::new(),
            &SilentSink,
        )
        .expect("the cold walk");
    let cold_time = started.elapsed();
    let cold_reads = counter.reads();
    let rows = sizes.subtree(&key, dirs + 10);

    let started = std::time::Instant::now();
    let warm = svc
        .dir_size(
            &abs_path(&tree),
            &DirSizeOpts::default(),
            &CancelToken::new(),
            &SilentSink,
        )
        .expect("the warm walk");
    let warm_time = started.elapsed();
    let warm_reads = counter.reads() - cold_reads;

    // Fan-out: one row for every directory, the root's own included, and nothing for the 401 files.
    assert_eq!(
        rows.len(),
        dirs,
        "one row per directory of a {dirs}-directory tree"
    );
    // The arithmetic is the flat walk's: 400 twig files of 5 bytes, and the chain's 3-byte leaf.
    assert_eq!(
        (cold.bytes, cold.files_count),
        (400 * 5 + 3, 401),
        "the root's total"
    );
    assert_eq!(
        (warm.bytes, warm.files_count),
        (cold.bytes, cold.files_count),
        "the prune changed the reads, never the answer"
    );
    assert_eq!(
        warm_reads, 1,
        "a warm walk of a fully-measured tree re-reads its own root and prunes all {dirs} others"
    );
    // The deepest directory of the chain has its own row, so the stack really did unwind 300 frames.
    assert!(
        sizes
            .lookup(&SizeKey::host(&abs_path(&deep)))
            .is_some_and(|row| row.files == 1),
        "the {DEEP}-deep chain's leaf was measured"
    );
    // Every leaf of the wide part has a row with the empty-directory total (§8.5).
    let one_leaf = tree.join("d07/e13/g42");
    assert_eq!(
        sizes
            .lookup(&SizeKey::host(&abs_path(&one_leaf)))
            .map(|row| row.files),
        Some(0),
        "{} has its own row",
        one_leaf.display()
    );

    println!(
        "perf_size_walk: {dirs} directories ({leaves} of them leaves) — cold walk {:.3?} over \
         {cold_reads} readdirs, warm walk {:.3?} over {warm_reads} readdir; {} rows flushed, \
         root {} B / {} files",
        cold_time,
        warm_time,
        rows.len(),
        cold.bytes,
        cold.files_count,
    );
}

//! The Size Tree view (`docs/size-tree-design.md`), as `egui_kittest` sees it.
//!
//! Step 2's share of §14 — the **paint path**: the cached order reaching the widget tree, the fold
//! triangle as a real mouse target, and the size cell reading like the listing's. The later steps
//! own the rest of that list (the automatic walk, the deep-row commands, the `… and N more` row,
//! the arrow chords), and their cases land here.
//!
//! Two things the tests do that a unit test cannot:
//!
//! * they enter the mode the way a user does — the navigation bar's `Recursive listing` dropdown —
//!   so the fifth row of `FlatMode::rows()` is proven to reach the pane, and
//! * they **click the triangle**, which means clicking the rect the painter drew: the position comes
//!   from [`entry_row::twisty_rect`] measured off the row's own accessible rect, so a change to the
//!   geometry moves the click and the paint together or the test says so.
//!
//! A node's children are seeded through `SizeTree::note_kids` rather than by opening the node:
//! the fetch that fills `kids` is Step 4's `open_node`, and until it exists the state the pane paints
//! from has to be put there by hand. The rewrite §5.2 does (`rel_path = key`) happens inside
//! `note_kids`, so the rows the tests assert on are the rows a real fetch will produce.

mod common;

use std::sync::Arc;

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use zenman_core::entry::FileEntry;
use zenman_core::jobs::JobKind;
use zenman_core::metrics::FileSizes;
use zenman_core::ops::delete::DeleteReq;
use zenman_core::path::{AbsPath, FsPath};
use zenman_core::store::config::{LayoutMode, PaneSlot};
use zenman_ui::app::ZenApp;
use zenman_ui::panels::file_pane::{PaneCommand, RowOrder, VisualRowRef};
use zenman_ui::state::{FlatMode, Tab, TabSelKind, TreeKids, panes_for};
use zenman_ui::theme::Tokens;
use zenman_ui::widgets::entry_row;

/// Frames to let the shell settle after an action.
const SETTLE: usize = 6;

/// A writable scratch directory beside the shared fixtures: `<base>/zenman-ui-fixture-<tag>`.
///
/// The fixtures in `common` are fixed-shape on purpose; the two tests that need a folder the size
/// tree has never seen (one with more children than a page, one that is a zip) build their own
/// here instead of bending a shared fixture out of shape.
fn fixture_dir(tag: &str) -> std::path::PathBuf {
    common::nested_tree(tag)
        .parent()
        .expect("a fixture parent")
        .to_path_buf()
}

/// The folder the shown tab is listing — the fixture's path, **without** re-creating it. The
/// creating helpers (`common::nested_tree`, and `fixture_dir` through it) *write* the fixture's
/// files, which is right at the head of a test and wrong after a mutation: it would put back a
/// file the test has just deleted or renamed, and the tree — telling the truth — would show it.
fn shown_dir(harness: &Harness<'static, ZenApp>) -> std::path::PathBuf {
    shown(harness)
        .path
        .host_abs()
        .expect("the fixture is a host path")
        .as_path()
        .to_path_buf()
}

fn abs(path: &std::path::Path) -> AbsPath {
    AbsPath::try_from(path).expect("a fixture path parses")
}

/// A stored (uncompressed) zip, so the sizes in the assertions are the bytes that were written.
fn write_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        writer
            .start_file(name.to_string(), options)
            .expect("zip entry");
        std::io::Write::write_all(&mut writer, bytes).expect("zip bytes");
    }
    let bytes = writer.finish().expect("the zip closes").into_inner();
    std::fs::write(path, bytes).expect("write the container");
}

/// A single-pane shell on a folder holding `many/` with five files in it — the fixture §11 needs,
/// where a node's children are more than one page.
fn many_harness(tag: &str) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let root = fixture_dir(tag).join("many-root");
    std::fs::create_dir_all(root.join("many")).expect("the many directory");
    for ix in 0..5 {
        std::fs::write(
            root.join("many").join(format!("f{ix}.txt")),
            format!("row {ix}\n"),
        )
        .expect("a many-child");
    }
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&root));
    build(app)
}

/// A single-pane shell listing [`common::nested_tree`]: `alpha/` (two files), `beta/` (one file and
/// `inner/`), and `top.txt` — three rows on the page, small enough that every tree row is painted.
fn tree_harness(tag: &str) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let dir = common::nested_tree(tag);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&dir));
    build(app)
}

/// The harness every test in this file runs on: `logic` then `ui` per frame, so the shell's passes
/// are driven the way the real loop drives them — which is what makes §8's logic pass, and the
/// fetch behind a fold, observable from a test at all.
fn build(app: ZenApp) -> Harness<'static, ZenApp> {
    let mut harness = Harness::builder()
        .with_accessibility_check(true)
        .with_size(egui::vec2(1200.0, 800.0))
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

fn settle(harness: &mut Harness<'static, ZenApp>) {
    for _ in 0..SETTLE {
        // Stepped, not settled: `run` panics when the frame budget (4) expires, and a live size
        // walk *asks* for repaints on purpose (`jobs_ui::keep_polling`) — the same reason
        // `common::settle_until` runs `run_ok` (its doc names the exact panic this avoids).
        // Under a loaded `cargo test`, entering the mode used to lose that race.
        let _settled = harness.run_ok();
    }
}

/// Enter a view mode the way the pane's own command does, for the tests whose fixture the dropdown
/// cannot show (an unreadable folder, an archive listing): the guard under test is on
/// `run_command`, and the click path is covered by every other test here.
fn choose_flat_at(harness: &mut Harness<'static, ZenApp>, mode: &str) {
    let flat = if mode == "Size Tree" {
        FlatMode::SizeTree
    } else {
        FlatMode::Off
    };
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::SetFlat(flat));
    settle(harness);
}

/// The recursive-listing control is one dropdown, so a mode is two clicks: the button, then its row.
fn choose_flat(harness: &mut Harness<'static, ZenApp>, mode: &str) {
    harness.get_by_label("recursive listing").click();
    settle(harness);
    harness.get_by_label(mode).click();
    settle(harness);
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

/// The shown tab, mutably — the seam the seeding helpers use, because Step 3's logic pass and Step
/// 4's node fetch do not exist yet.
fn shown_mut<'h>(harness: &'h mut Harness<'static, ZenApp>) -> &'h mut Tab {
    harness
        .state_mut()
        .model
        .panes
        .get_mut(&PaneSlot::Left)
        .and_then(|p| p.active_tab_mut())
        .expect("the harness has a shown tab")
}

/// The tab's own folder, which is what §8's one walk is of and what `Tab::sizes` keys its number by.
fn root_abs(tab: &Tab) -> AbsPath {
    tab.path.host_abs().expect("the fixture is a host path")
}

/// Wait for the tab's **one** root walk to answer (§8), so an order, a number or a `--` is asserted
/// on a settled tree and not on a race with the engine's worker thread. It returns as soon as the
/// root has a number *or* the walk latched — the two answers the gate accepts.
fn wait_for_walk(harness: &mut Harness<'static, ZenApp>) {
    let root = root_abs(shown(harness));
    common::settle_until(harness, "the root walk to answer", |h| {
        let tab = shown(h);
        tab.sizes.contains_key(&root) || tab.tree.walk_failed
    });
}

/// The size walks the shell has started this session, live or finished (`folder_size.rs`'s helper,
/// same definition): the count §8.4's loop-proof is about, because a second ask is a second job.
fn walks(harness: &Harness<'static, ZenApp>) -> usize {
    harness
        .state()
        .jobs
        .by_origin
        .values()
        .filter(|job| job.kind == JobKind::DirSize)
        .count()
}

/// How many **pages the engine's directory cache holds** (`DirService::cache_stats`). The UI harness
/// cannot hand a session a counting `FsSource` — `Session::open` builds `OsDirRead` itself
/// (`session.rs:600`) — so this is the seam the "a node is listed once" test counts on: the folder
/// a fold-out reads enters the cache once, and a second fold-out of the same node cannot add it
/// again. (The hit/miss counters would double-count a cold read, because `page_dir` looks the key up
/// before `page_with_cancel` looks it up again, which is why this counts *entries* and not misses.)
fn cached_pages(harness: &Harness<'static, ZenApp>) -> usize {
    harness.state().session.dirs().cache_stats().pages
}

fn fixture_path(path: &std::path::Path) -> FsPath {
    FsPath::from_abs(AbsPath::try_from(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

/// A child row of the fixture, spelled the way the engine spells a plain-listing row: `rel_path`
/// empty, which is what `SizeTree::note_kids` rewrites into the tree key.
fn kid(name: &str, is_dir: bool, size: i64) -> FileEntry {
    FileEntry {
        name: name.into(),
        is_dir,
        is_symlink: false,
        size,
        mod_time: zenman_core::entry::unix_to_datetime(1_700_000_000),
        mode: if is_dir { "drwxr-xr-x" } else { "-rw-r--r--" }.into(),
        rel_path: String::new(),
        depth: 0,
        files_count: None,
    }
}

/// Record the children of the node `parent`, the way Step 4's node fetch will.
fn open_node(harness: &mut Harness<'static, ZenApp>, parent: &str, children: Vec<FileEntry>) {
    let total = children.len();
    shown_mut(harness).tree.note_kids(
        parent.to_string(),
        TreeKids::new(Arc::new(children), total, None),
    );
    settle(harness);
}

/// The **paint path's** order: what [`RowOrder`] hands the scroller, as `(depth, name)` pairs. The
/// root row answers its name rather than its key, because `key_at` answers `None` for it.
fn painted_rows(tab: &Tab) -> Vec<(u32, String)> {
    let order = RowOrder::build(tab);
    (0..order.len())
        .map(|ix| match order.get(ix) {
            Some(VisualRowRef::Node(row)) => (row.depth, row.name.clone()),
            // A frame that answers anything else for a Size Tree tab is answering the wrong order.
            other => panic!("row {ix} is not a tree row: {other:?}"),
        })
        .collect()
}

/// The cached order the builder wrote, in the same shape — so `painted_rows == cached_rows` *is*
/// §7's claim that a frame copies the order instead of computing it.
fn cached_rows(tab: &Tab) -> Vec<(u32, String)> {
    tab.tree
        .shared()
        .rows
        .iter()
        .map(|row| (row.depth, row.name.clone()))
        .collect()
}

/// Where one painted row sits, measured from its own accessible node.
fn node_rect(harness: &Harness<'static, ZenApp>, label: &str) -> egui::Rect {
    harness
        .query_all_by_label(label)
        .next()
        .map(|node| node.rect())
        .unwrap_or_else(|| panic!("no painted row {label:?}"))
}

/// The centre of the fold triangle of the painted row `label`, at depth `depth` — the painter's own
/// geometry, not the test's guess at it.
fn twisty_centre(harness: &Harness<'static, ZenApp>, label: &str, depth: u32) -> egui::Pos2 {
    let rect = node_rect(harness, label);
    entry_row::twisty_rect(rect, depth, &Tokens::dark()).center()
}

/// A real press-and-release at a position: the path a click on painted decoration takes, given that
/// the triangle is geometry and not a widget (rule 10 — an overlapping rect would steal the click).
fn click_at(harness: &mut Harness<'static, ZenApp>, pos: egui::Pos2) {
    harness.hover_at(pos);
    harness.run();
    harness.drag_at(pos);
    harness.run();
    harness.drop_at(pos);
    settle(harness);
}

/// The rect of the painted row **above** `label`: the pane's rows are one pitch apart, and the two
/// measurements are the pitch. Needed for the root row, whose name is also a breadcrumb chip, so
/// [`node_rect`] cannot single it out.
fn row_rect_above(harness: &Harness<'static, ZenApp>, label: &str, next: &str) -> egui::Rect {
    let row = node_rect(harness, label);
    let below = node_rect(harness, next);
    let pitch = (below.min.y - row.min.y).abs();
    assert!(pitch > 0.0, "two painted rows pin the pitch down");
    egui::Rect::from_min_size(
        egui::pos2(row.min.x, row.min.y - pitch),
        egui::vec2(row.width(), pitch),
    )
}

/// How many accessible nodes carry this exact label — the widget-tree reading of "the row is on
/// screen", and the same question the grouped tests ask of a collapsed group.
fn label_count(harness: &Harness<'static, ZenApp>, label: &str) -> usize {
    harness.query_all_by_label(label).count()
}

/// `true` when the tree's cached order has a row for `key` — the state question behind the
/// widget-tree question [`label_count`] asks, and the one a re-fetch actually answers.
fn has_row(tab: &Tab, key: &str) -> bool {
    tab.tree.shared().rows.iter().any(|row| row.key == key)
}

/// The children of an opened node, as identity: two `Arc::ptr_eq` reads are the *same* listing, so
/// "this node was not re-read" is a fact about a pointer rather than about a name.
fn listed_entries(harness: &Harness<'static, ZenApp>, key: &str) -> Arc<Vec<FileEntry>> {
    Arc::clone(
        &shown(harness)
            .tree
            .kids(key)
            .unwrap_or_else(|| panic!("`{key}` is not an opened node"))
            .entries,
    )
}

/// The tab's own page, as identity — the same trick for "the root was not re-listed".
fn page_of(harness: &Harness<'static, ZenApp>) -> Arc<zenman_core::entry::DirPage> {
    Arc::clone(&shown(harness).entries)
}

/// Wait for the engine's report of a change to reach the tree's rows, and say which way.
fn wait_for_row(harness: &mut Harness<'static, ZenApp>, key: &str, want: bool) {
    let what = if want {
        "row to appear"
    } else {
        "row to vanish"
    };
    common::settle_until(harness, what, |h| has_row(shown(h), key) == want);
}

#[test]
fn entering_the_size_tree_lists_the_children_under_a_root_row() {
    // §1's first sentence, through the dropdown: the pane's folder is row zero, its children are
    // depth 1, and the mode costs no extra listing (§3) because the root's page *is* the tab's.
    let mut harness = tree_harness("paint-order");
    // The pane's folder is a breadcrumb chip before the mode is entered, which is why the root row's
    // own node is measured as a change in the count and not as a count of one.
    let chrome = label_count(&harness, "nested");
    choose_flat(&mut harness, "Size Tree");
    // §8: entering the mode asks for the one root walk, and every order assertion below is made
    // after it answers — a size-sorted list read mid-walk is a race with a worker thread.
    wait_for_walk(&mut harness);
    let tab = shown(&harness);
    assert_eq!(
        tab.flat,
        FlatMode::SizeTree,
        "the fifth dropdown row reached the tab"
    );
    assert_eq!(
        tab.entries.entries.len(),
        3,
        "the plain listing is unchanged: the mode is a view, not a second fetch (§4)"
    );
    // The *logic* pass rebuilt the order on the stamp (§7: `tick_size_trees` is the only caller of
    // `size_tree::refresh`, and the paint path is a reader), so the frame is reading a cache.
    assert!(
        !tab.tree.is_dirty(),
        "the logic pass rebuilt the order on the stamp and cleared it"
    );
    let painted = painted_rows(tab);
    assert_eq!(
        painted,
        vec![
            // The walk's numbers: `alpha` 6 B, `beta` 6 B (b1.txt 3 + inner 3), `top.txt` 4 B. The
            // two folders tie, so §9's name tie-break decides between them, and the file is last
            // because it is smaller than either — one queue, not dirs-first (§9).
            (0, "nested".to_string()),
            (1, "alpha".to_string()),
            (1, "beta".to_string()),
            (1, "top.txt".to_string()),
        ],
        "the root row, then its children one level in — ordered by the numbers the walk gave"
    );
    assert_eq!(
        painted,
        cached_rows(tab),
        "§7: the visual order IS the cached order, row for row"
    );
    // And the rows are really in the widget tree, one accessible node each, labelled with the bare
    // name (never the indent or the key) so `query_all_by_label` keeps working across modes.
    assert_eq!(
        label_count(&harness, "alpha"),
        1,
        "a depth-1 row is painted"
    );
    assert_eq!(label_count(&harness, "top.txt"), 1);
    assert_eq!(
        label_count(&harness, "nested"),
        chrome + 1,
        "the root row is a row: it paints its own name from the TreeRow, and adds one node"
    );
    assert_eq!(
        label_count(&harness, "a1.txt"),
        0,
        "a node nobody opened has no children on screen (§3's per-node listings)"
    );
}

#[test]
fn a_triangle_click_folds_a_node_and_another_gives_its_subtree_back() {
    // §10's control, end to end: the triangle of a depth-1 node, clicked, removes that node's
    // children from the widget tree and leaves the node's own row standing.
    let mut harness = tree_harness("fold-triangle");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    open_node(
        &mut harness,
        "beta",
        vec![kid("inner", true, 0), kid("b1.txt", false, 3)],
    );
    assert_eq!(
        painted_rows(shown(&harness)),
        vec![
            (0, "nested".to_string()),
            (1, "alpha".to_string()),
            (1, "beta".to_string()),
            // Both are 3 B — `b1.txt` by its own `lstat`, `inner` by the walk's total — and a tie
            // breaks by name (§9), so the file is first and the folder second.
            (2, "b1.txt".to_string()),
            (2, "inner".to_string()),
            (1, "top.txt".to_string()),
        ],
        "beta's children hang under it, one level deeper, biggest first"
    );
    assert_eq!(label_count(&harness, "b1.txt"), 1, "listed, so on screen");
    // Fold: the triangle is painted in the `tree_twisty_width` points left of beta's glyph, so that
    // is where the click has to land.
    let twisty = twisty_centre(&harness, "beta", 1);
    click_at(&mut harness, twisty);
    let tab = shown(&harness);
    assert!(
        tab.tree.is_folded("beta"),
        "the click landed on the triangle and folded the node (§10)"
    );
    assert_eq!(
        painted_rows(tab),
        vec![
            (0, "nested".to_string()),
            (1, "alpha".to_string()),
            (1, "beta".to_string()),
            (1, "top.txt".to_string()),
        ],
        "the subtree is off the painted order and the node's own row stays"
    );
    assert_eq!(
        label_count(&harness, "b1.txt"),
        0,
        "and it is out of the widget tree, not merely hidden behind a row"
    );
    assert_eq!(label_count(&harness, "beta"), 1, "still clickable");
    // Unfold: the same triangle, now drawn `▶`, answers `▼` and the children come back — from the
    // listing that was already in `kids`, with no second fetch to be forgotten (§5.4).
    let twisty = twisty_centre(&harness, "beta", 1);
    click_at(&mut harness, twisty);
    let tab = shown(&harness);
    assert!(
        !tab.tree.is_folded("beta"),
        "the same target toggles, it does not latch"
    );
    assert_eq!(
        label_count(&harness, "b1.txt"),
        1,
        "the subtree is on screen again"
    );
    assert_eq!(
        tab.tree.shared().rows.len(),
        6,
        "and the order is the one that was folded away, not a shorter one"
    );
}

#[test]
fn a_triangle_click_folds_without_moving_the_selection() {
    // The other half of §12's input table: `click the triangle` means *only* fold. A press inside
    // the triangle must not also select the row, or every fold would silently throw away the
    // selection the user is about to act on.
    let mut harness = tree_harness("fold-no-select");
    choose_flat(&mut harness, "Size Tree");
    open_node(&mut harness, "beta", vec![kid("b1.txt", false, 3)]);
    assert!(
        shown(&harness).sel.is_empty(),
        "the fixture starts with nothing selected"
    );
    let fold = twisty_centre(&harness, "beta", 1);
    click_at(&mut harness, fold);
    let tab = shown(&harness);
    assert!(
        tab.tree.is_folded("beta"),
        "the fold happened — so the click *was* the triangle's, and not the row's"
    );
    assert!(
        tab.sel.is_empty(),
        "and it selected nothing: {:?}",
        tab.sel.keys()
    );
    // The row body still selects, which is what makes the guard above a test rather than a tautology.
    let body = node_rect(&harness, "top.txt").center();
    click_at(&mut harness, body);
    let tab = shown(&harness);
    assert!(
        tab.sel.contains("top.txt"),
        "a click outside the triangle selects by key, so a deep row will be deletable (Step 4): {:?}",
        tab.sel.keys()
    );
    // And a *deep* row selects too: it has no listing index, and `Select` is keyed by `key_at`.
    let body = node_rect(&harness, "alpha").center();
    click_at(&mut harness, body);
    assert!(
        shown(&harness).sel.contains("alpha"),
        "a root child selects through the tree's own key"
    );
}

#[test]
fn the_root_row_is_not_selectable_because_nothing_can_name_it() {
    // §6's rule, in its one negative case: a row the shell cannot name is not a row the selection
    // may hold. The root row's key is `""`, the fold-all key, which no `row_by_key` answers for.
    let mut harness = tree_harness("root-not-selectable");
    choose_flat(&mut harness, "Size Tree");
    let order = RowOrder::build(shown(&harness));
    assert!(
        order.key_at(0).is_none(),
        "row zero is the synthetic root, and `key_at` says so (documented there)"
    );
    // The two rows under the root, whatever order they came out in: `row_rect_above` measures the
    // pitch off a pair of painted rows and steps up from the first one, which is the root row.
    let rows = painted_rows(shown(&harness));
    let root = row_rect_above(
        &harness,
        &rows[1].1.clone(),
        rows.get(2).map_or("nested", |row| row.1.as_str()),
    );
    click_at(&mut harness, root.center());
    assert!(
        shown(&harness).sel.is_empty(),
        "so clicking it selects nothing rather than an unresolvable empty key"
    );
    // It still folds, which is the one thing the root row is for (§5.3's collapse-all gesture).
    let fold = entry_row::twisty_rect(root, 0, &Tokens::dark()).center();
    click_at(&mut harness, fold);
    let tab = shown(&harness);
    assert!(
        tab.tree.is_folded(""),
        "the root's triangle folds its whole subtree"
    );
    assert_eq!(
        painted_rows(tab),
        vec![(0, "nested".to_string())],
        "and only its own row is left"
    );
}

#[test]
fn a_seeded_size_reaches_a_tree_row_and_reads_exactly_like_the_list_cell() {
    // §10's size cell: the tree resolves its bytes from `Tab::sizes` when it builds the order, and
    // the string it prints must be the string the *listing* prints for the same numbers — one
    // formatter, two callers. The walk has run (the order is only meaningful once it answered), so
    // the seeded numbers **overwrite** the engine's and the row reads the seeded pair.
    let mut harness = tree_harness("size-cell");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    let (alpha, root_abs) = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "alpha")
            .expect("alpha is a row of the nested listing");
        (
            tab.row_abs(entry).expect("a host row has an absolute path"),
            root_abs(tab),
        )
    };
    let measured = FileSizes {
        bytes: 4096,
        files: None,
    };
    {
        let tab = shown_mut(&mut harness);
        tab.sizes.insert(alpha.clone(), measured);
        // The anchor, so `alpha`'s share is a real fraction and not `0.0` for want of a parent.
        tab.sizes.insert(
            root_abs.clone(),
            FileSizes {
                bytes: 8192,
                files: None,
            },
        );
        // A row the engine has *no* number for: the honest rendering of that is `--` and no bar,
        // and the only way to make one on a settled tree is to take its number away.
        tab.sizes
            .retain(|path, _| path == &alpha || path == &root_abs);
        // §7's *sizes* stamp: the numbers changed, so the cached rows' bytes and shares are stale.
        tab.note_sizes_changed();
    }
    settle(&mut harness);
    let tab = shown(&harness);
    assert_eq!(
        painted_rows(tab),
        vec![
            (0, "nested".to_string()),
            (1, "alpha".to_string()),
            (1, "top.txt".to_string()),
            (1, "beta".to_string()),
        ],
        "§9: 4096, then the 4-byte file, then the directory nobody measured — an unknown counts \
         as `0` so it cannot outrank a measured one, even though its name beats both"
    );
    let row = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.key == "alpha")
        .expect("alpha is a row");
    assert_eq!(row.bytes, Some(4096), "the walk's answer reached the row");
    assert_eq!(
        row.share, 0.5,
        "4096 of the root's 8192, so the bar is half its cell"
    );
    let entry = tab
        .entries
        .entries
        .iter()
        .find(|e| e.name == "alpha")
        .expect("alpha is still a page row");
    assert_eq!(
        entry_row::tree_size_cell(row, Some(entry)),
        entry_row::size_cell(entry, Some(measured)),
        "the tree's size cell and the listing's say the same words over the same numbers"
    );
    assert_eq!(
        entry_row::tree_size_cell(row, Some(entry)),
        "4.1 KB (-- files)",
        "the count is the cache's to give, and it has not: `--`, never `0 files`"
    );
    let unmeasured = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.key == "beta")
        .expect("beta is a row");
    assert_eq!(unmeasured.bytes, None, "its number was taken away");
    assert_eq!(
        entry_row::tree_size_cell(unmeasured, None),
        "--",
        "and a node nobody measured reads `--` (§2)…"
    );
    assert_eq!(unmeasured.share, 0.0, "…and paints no bar at all (§D8)");
}

#[test]
fn folding_out_a_node_gives_its_children_their_numbers() {
    // The mode's core promise, through the door a user actually walks: the root walk has already
    // measured `beta/inner` (the fan-out writes a row for every descendant directory), so the
    // number exists — but `Tab::sizes` was resolved **before that row existed**, and a fold-out
    // that does not stamp the tab leaves the fresh directory child painting `--` forever. The
    // seeded-size test above hand-inserts into the map and so cannot see this; here the number can
    // only arrive through `fetch_node` → a stale stamp → `refresh_stale_sizes` → the order rebuild.
    let mut harness = tree_harness("foldout-numbers");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    // The **real** fold-out: a click on beta's triangle, which runs `PaneCommand::FoldNode` →
    // `open_node` → `fetch_node` → `note_kids` — the listing a user gets, not one a test writes.
    unfold_beta(&mut harness);
    // `click_at` already settles six frames; pump more so a resolution that lands a frame or two
    // later (the pass order is the point of the bug) is not raced, then assert on the settled tab.
    for _ in 0..SETTLE {
        let _settled = harness.run_ok();
    }
    let tab = shown(&harness);
    let row = |key: &str| {
        tab.tree
            .shared()
            .rows
            .iter()
            .find(|row| row.key == key)
            .unwrap_or_else(|| panic!("`{key}` is a painted row after the fold-out"))
    };
    // The **directory** child: 3 bytes from the root walk's fan-out (`inner/b2.txt` is `"b2\n"`),
    // and the cell must say the number and not `--`.
    let inner = row("beta/inner");
    assert_eq!(
        inner.bytes,
        Some(3),
        "the walk measured `beta/inner` before the fold; the fold-out has to get that number onto \
         the row (a `--` here is the gap: nothing re-asked `Tab::sizes` after `note_kids`)"
    );
    assert_ne!(
        entry_row::tree_size_cell(inner, None),
        "--",
        "and the painted cell says the number, not the unknown"
    );
    // The sibling **file** row: its bytes are its own `lstat` (`b1.txt` is `"b1\n"`), which needs
    // no cache at all — but it shares the row builder, so pin it beside the directory.
    let b1 = row("beta/b1.txt");
    assert_eq!(b1.bytes, Some(3), "the file row carries its `lstat` size");
    let entry = tab
        .tree
        .kids("beta")
        .expect("beta is open")
        .entries
        .iter()
        .find(|e| e.name == "b1.txt")
        .expect("b1.txt is in the node's listing");
    assert_eq!(
        entry_row::tree_size_cell(b1, Some(entry)),
        "3 B",
        "the file's cell reads its own bytes"
    );
}

#[test]
fn entering_the_mode_starts_exactly_one_root_walk_and_the_number_lands_without_a_relist() {
    // §14's loop-proof, both halves in one frame sequence: **ten frames, one job** (§8.4), and the
    // answer arriving in the rows of a page nobody re-listed (§8's whole reason the mode is cheap).
    let mut harness = tree_harness("one-walk");
    let page_before = std::sync::Arc::clone(&shown(&harness).entries);
    choose_flat(&mut harness, "Size Tree");
    for _ in 0..5 {
        harness.run();
    }
    assert_eq!(
        walks(&harness),
        1,
        "the mode asked for its one root walk, and asked once in five frames"
    );
    assert!(
        shown(&harness).pending_size.len() <= 1,
        "one tab, one outstanding walk (§8.4's dedup, through the map the gesture uses)"
    );
    // §8.6's notice line, on the frames the walk is genuinely in flight. A five-file folder can
    // answer before this frame, so the assertion is guarded — what it pins down when it does fire
    // is that the line the pane paints is the line this test's own condition asks for.
    wait_for_walk(&mut harness);
    for _ in 0..4 {
        harness.run();
    }
    assert_eq!(
        walks(&harness),
        1,
        "ten frames after entering the mode there is still exactly one `DirSize` job: the walk \
         landed, the numbers are in, and nothing re-asked"
    );
    let tab = shown(&harness);
    assert!(
        tab.sizes.contains_key(&root_abs(tab)),
        "the root's own row is one of the rows the batch asked about (§8.3's union)"
    );
    assert!(
        tab.tree
            .shared()
            .rows
            .iter()
            .filter(|row| row.is_dir)
            .all(|row| row.bytes.is_some()),
        "one walk of the root sized every directory in the pane (§8.1's fan-out)"
    );
    assert!(
        std::sync::Arc::ptr_eq(&page_before, &tab.entries),
        "and it arrived in the rows the tab already had: no re-list, no page swap (§10.4's seam)"
    );
}

#[test]
fn a_live_walk_paints_the_measuring_line_and_an_answered_one_does_not() {
    // §8.6's notice line. The walk of a five-file folder answers inside the frames the dropdown
    // needs, so the "a job is outstanding" state is installed by hand rather than raced: the pane
    // reads `Tab::pending_size`, which is exactly what the real walk files there and `jobs_ui`
    // clears on the terminal event.
    let mut harness = tree_harness("measuring-line");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    assert_eq!(
        label_count(&harness, "measuring sizes\u{2026}"),
        0,
        "the walk answered, so the line is gone — it is a wait and not a status bar"
    );
    let job = zenman_core::jobs::JobId(1);
    let root = root_abs(shown(&harness));
    shown_mut(&mut harness).pending_size.insert(job, root);
    settle(&mut harness);
    assert_eq!(
        label_count(&harness, "measuring sizes\u{2026}"),
        1,
        "while a walk is outstanding the pane says so, in the banner's shape and none of its alarm"
    );
    shown_mut(&mut harness).pending_size.remove(&job);
    settle(&mut harness);
    assert_eq!(
        label_count(&harness, "measuring sizes\u{2026}"),
        0,
        "and it goes away on its own when the job lands"
    );
}

#[test]
fn a_second_fold_of_one_node_costs_the_engine_nothing() {
    // §14's test 5, and D1's promise: opening a node is *one* plain listing, read once. Counted
    // through the engine's own page-cache misses — `Session::open` builds its `FsSource`
    // (`session.rs:600`) and offers no seam to wrap it, so a counting source cannot be injected
    // here; a miss is the only thing a `read_dir` the cache could not serve leaves behind.
    let mut harness = tree_harness("fetch-once");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    assert!(
        shown(&harness).tree.kids("alpha").is_none(),
        "nobody has opened `alpha` yet: its triangle is §5.4's `unknown`, not a listing"
    );
    let before = cached_pages(&harness);
    let fold = twisty_centre(&harness, "alpha", 1);
    click_at(&mut harness, fold);
    let after = cached_pages(&harness);
    let tab = shown(&harness);
    assert!(
        tab.tree.kids("alpha").is_some(),
        "the fold-out read the folder, through `Session::page_dir` and not a walk"
    );
    assert_eq!(
        after - before,
        1,
        "exactly one page in the engine's cache for one node opened (the walk above added none: \
         it reads directories, it does not page them)"
    );
    assert_eq!(
        label_count(&harness, "a1.txt"),
        1,
        "and its children are on screen in the frame after the click"
    );
    // Fold it away and back. The listing is the same `Arc`, the engine was asked nothing, and the
    // children came out of the state the first click put there.
    let listed = std::sync::Arc::clone(
        &shown(&harness)
            .tree
            .kids("alpha")
            .expect("alpha is listed")
            .entries,
    );
    let misses = cached_pages(&harness);
    let fold = twisty_centre(&harness, "alpha", 1);
    click_at(&mut harness, fold);
    assert!(shown(&harness).tree.is_folded("alpha"), "folded");
    let fold = twisty_centre(&harness, "alpha", 1);
    click_at(&mut harness, fold);
    let tab = shown(&harness);
    assert!(!tab.tree.is_folded("alpha"), "unfolded again");
    assert!(
        std::sync::Arc::ptr_eq(
            &listed,
            &tab.tree.kids("alpha").expect("still listed").entries
        ),
        "the same listing, not a second one"
    );
    assert_eq!(
        cached_pages(&harness),
        misses,
        "and zero engine reads for the second fold-out: `kids(key).is_some()` is the gate, and the \
         listing is still the one the first click put there"
    );
}

#[test]
fn a_truncated_node_offers_its_rest_and_the_row_goes_when_it_is_loaded() {
    // §11's honest truncation, on a node with more children than the page it is read at.
    let mut harness = many_harness("more-row");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    // Two at a time, so the node's listing is short of what the folder holds. The root's own page
    // was read before this changed and stays whole — §11: the root keeps Go's paging banner.
    shown_mut(&mut harness).page_size = 2;
    assert!(
        !shown(&harness).has_more,
        "the root's page is complete, so the paging banner is not what this test is about"
    );
    let fold = twisty_centre(&harness, "many", 1);
    click_at(&mut harness, fold);
    let label = "… and 3 more items in many";
    assert_eq!(
        label_count(&harness, label),
        1,
        "the node is open, its page is short, and the row says so"
    );
    let tab = shown(&harness);
    assert_eq!(
        tab.tree.kids("many").expect("listed").entries.len(),
        2,
        "two children loaded of five"
    );
    let order = RowOrder::build(tab);
    let more = (0..order.len())
        .find(|ix| matches!(order.get(*ix), Some(VisualRowRef::Node(r)) if r.is_more))
        .expect("a more row in the visual order");
    assert!(
        order.key_at(more).is_none() && order.entry_at(more).is_none(),
        "it is not selectable and owns no entry, so neither the selection nor the keyboard \
         cursor can stop on it"
    );
    let spot = node_rect(&harness, label).center();
    click_at(&mut harness, spot);
    let tab = shown(&harness);
    assert_eq!(
        tab.tree.kids("many").expect("still listed").entries.len(),
        4,
        "the click appended the node's next page"
    );
    assert_eq!(
        label_count(&harness, label),
        0,
        "the old label is gone because the count changed…"
    );
    assert_eq!(
        label_count(&harness, "… and 1 more item in many"),
        1,
        "…and the new one says what is left"
    );
    let spot = node_rect(&harness, "… and 1 more item in many").center();
    click_at(&mut harness, spot);
    let tab = shown(&harness);
    assert_eq!(
        tab.tree.kids("many").expect("still listed").entries.len(),
        5,
        "everything is loaded"
    );
    assert!(
        tab.tree.kids("many").expect("still listed").next.is_none(),
        "and the engine has no cursor left to hand out"
    );
    assert_eq!(
        label_count(&harness, "… and 1 more item in many"),
        0,
        "so the row is gone: no dead button"
    );
    assert_eq!(
        tab.tree
            .shared()
            .rows
            .iter()
            .filter(|row| row.is_more)
            .count(),
        0,
        "and no more row in the order at all"
    );
}

#[test]
#[cfg(unix)]
fn a_directory_the_engine_cannot_read_shows_a_tilde_and_a_lower_bound_total() {
    // §10's `~`, on the two rows a real partial walk produces: `noread` (mode 000, with a file
    // inside nobody can see) contributes nothing, and §8.2 propagates the loss up to the root — so
    // both totals are **lower bounds** and both must say so. The flag has to survive from the
    // engine's `SizeRecord` through `Tab::sizes_partial` into the row, which is the chain
    // `Session::dir_sizes`' projection cuts; this is the test that says it did not get cut.
    let session = common::session("partial-tilde");
    let root = fixture_dir("partial-tilde").join("partial-root");
    // Claimed **before** the directory is built: the scratch tree outlives the process, so a `000`
    // left by an earlier failed run would refuse the `write` below and blame this fixture for it.
    let noread = common::FixtureMode::claim(&root.join("noread"));
    std::fs::create_dir_all(root.join("noread")).expect("the unreadable directory");
    std::fs::write(root.join("noread").join("hidden.bin"), vec![b'x'; 100]).expect("a file");
    std::fs::write(root.join("plain.txt"), vec![b'y'; 10]).expect("a readable file");
    noread.restrict(0o000);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&root));
    let mut harness = build(app);
    choose_flat_at(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    let tab = shown(&harness);
    let noread = tab
        .entries
        .entries
        .iter()
        .find(|e| e.name == "noread")
        .expect("noread is a row");
    let noread_abs = tab.row_abs(noread).expect("a host row");
    let root_abs = root_abs(tab);
    assert!(
        tab.sizes.contains_key(&noread_abs),
        "the unreadable directory still got a row: `0 B`, which is what the engine saw"
    );
    assert!(
        tab.sizes_partial.contains(&noread_abs),
        "…and the flag came with it: `dir_size_records` kept what `dir_sizes` would have lost"
    );
    assert!(
        tab.sizes_partial.contains(&root_abs),
        "and it propagated to the root, whose total is now a lower bound too (§8.2)"
    );
    for key in &tab.sizes_partial {
        assert!(
            tab.sizes.contains_key(key),
            "the invariant: `sizes_partial` is a subset of `sizes`, so a `~` never outlives a number"
        );
    }
    let cell = |key: &str| {
        let row = tab
            .tree
            .shared()
            .rows
            .iter()
            .find(|row| row.key == key)
            .unwrap_or_else(|| panic!("{key} is a row"));
        entry_row::tree_size_cell(row, None)
    };
    assert_eq!(
        cell("noread"),
        "~0 B (-- files)",
        "an unreadable folder reads `~0 B`, never a bare `0 B`"
    );
    // The root's total is the 10 bytes it *could* read, `~`-prefixed because 100 are missing.
    assert!(
        cell("").starts_with('~'),
        "the root's number is a lower bound: {}",
        cell("")
    );
    assert!(
        cell("").contains("10 B"),
        "…of the bytes it did read: {}",
        cell("")
    );
    // `noread`'s mode comes back with the guard, pass or fail.
}

#[test]
fn an_archive_tab_is_refused_the_mode_and_says_why() {
    // §15 step 3's archive guard: `size-cache` §17.2 writes no `ar:` rows and `Session::page_dir`
    // is a host-path call, so a Size Tree over an archive could only show `--` and fail every
    // fold-out. The click is refused and the reason is posted.
    let session = common::session("zip-tree");
    let dir = fixture_dir("zip-tree");
    let zip = dir.join("plain.zip");
    write_zip(
        &zip,
        &[("a.txt", b"first member\n"), ("b.txt", b"second member\n")],
    );
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(
        PaneSlot::Left,
        FsPath::archive(abs(&zip), None, "").expect("an archive path parses"),
    );
    let mut harness = build(app);
    settle(&mut harness);
    assert!(
        matches!(
            shown(&harness).path.store,
            zenman_core::path::VfsKind::Archive { .. }
        ),
        "the tab is on an archive store, which is the thing the guard reads"
    );
    let before = shown(&harness).flat;
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::SetFlat(FlatMode::SizeTree));
    settle(&mut harness);
    assert_eq!(
        shown(&harness).flat,
        before,
        "the mode was refused: the tab still lists the archive the way it did"
    );
    let texts: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|notice| notice.text.clone())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("no size cache")),
        "and the reason was said out loud: {texts:?}"
    );
}

#[test]
#[cfg(unix)]
fn a_walk_that_cannot_finish_asks_once_and_a_refresh_asks_again() {
    // §8.4's latch, on a folder the engine cannot measure: the root is unreadable, so the walk
    // writes a partial row and §12's `size_subtree_known` stays false — the picture will never be
    // complete, and asking again every frame is the loop the latch exists to stop.
    let session = common::session("latch");
    // Claimed on the *path*, before the fixture is built over it — the sweep is the point.
    let mode = common::FixtureMode::claim(&common::nested_tree_path("latch"));
    let dir = common::nested_tree("latch");
    mode.restrict(0o000);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&dir));
    let mut harness = build(app);
    // The page was listed before the chmod above? No: the tab was opened after it, so the pane
    // shows its error and the mode is entered on whatever the listing answered. The walk is the
    // thing under test, and it cannot read the folder either.
    settle(&mut harness);
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::SetFlat(FlatMode::SizeTree));
    wait_for_walk(&mut harness);
    for _ in 0..4 {
        harness.run();
    }
    assert!(
        shown(&harness).tree.walk_failed,
        "the walk answered without completing the picture, so the tab latched (§8.4)"
    );
    assert_eq!(
        walks(&harness),
        1,
        "one walk, and ten frames of not asking again"
    );
    // `Refresh` is the user saying the picture may be wrong (§8.4's unlatch list).
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::Refresh);
    wait_for_walk(&mut harness);
    assert_eq!(
        walks(&harness),
        2,
        "the refresh asked once more — and the latch stopped it at once more"
    );
    // The guard leaves the folder readable again, whoever comes next — including a run that gets
    // here by panic and never reached the final `set_mode` this used to end with.
}

/// A harness whose session opened the **real** `sizes.redb` (`SessionPaths` with a database path,
/// which is what [`zenman_core::session::SessionPaths::sizes_db`] derives the size-cache file
/// from). Every other harness here runs on `common::session`'s memory-only cache, where a lookup
/// miss returns before the store is ever touched — and the frame cost under test *is* the store
/// touch, so only a store-backed shell can measure it.
fn store_harness(tag: &str) -> Harness<'static, ZenApp> {
    let dir = common::nested_tree(tag);
    let data = fixture_dir(tag).join(format!("zenman-ui-store-{tag}"));
    std::fs::create_dir_all(&data).expect("the store fixture directory is creatable");
    let paths = zenman_core::session::SessionPaths::new(
        data.join("config.json"),
        data.join("action.log"),
        Some(data.join("zen-man.db")),
        data.join("probe"),
    )
    .with_db_open(4, std::time::Duration::from_millis(25));
    let (session, _notes) = zenman_core::session::Session::open(
        paths,
        zenman_core::store::config::ZenConfig::default(),
        std::sync::Arc::new(common::NoDesktopEnv::new())
            as std::sync::Arc<dyn zenman_core::platform::Env>,
        zenman_core::store::config::ZenConfig::default().limits(),
    )
    .expect("a session opens over a fresh directory with a real index db");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&dir));
    build(app)
}

#[test]
fn a_walk_in_flight_asks_the_store_nothing_per_frame() {
    // §7's frame cost, on the **engine** side of the seam. While a root walk is outstanding the
    // root has no row (the fan-out records it *last*), so `size_subtree_known` is not a mirror
    // read — `SizeService::lookup` falls through to `reader.read_many`, which opens one redb
    // read transaction and never memoises the miss. The gate used to ask the question on every
    // logic pass, *before* the cheap flags that decide whether the answer could be used at all;
    // the pass therefore paid a transaction per frame for every shown tree tab while a walk ran.
    //
    // The outstanding job is a stand-in that never answers, which is the walk's exact shape for
    // the frames it runs: `asking` true, a rowless root, nothing the pass may act on. Ten of those
    // frames must cost **zero** transactions; the answer belongs to the asking frame and the
    // finishing frame alone.
    let mut harness = store_harness("b1-frame-io");
    let root = root_abs(shown(&harness));
    shown_mut(&mut harness)
        .pending_size
        .insert(zenman_core::jobs::JobId(999_999), root.clone());
    choose_flat(&mut harness, "Size Tree");
    settle(&mut harness);
    let store_txns =
        |h: &Harness<'static, ZenApp>| h.state().session.size_cache().store_read_txns();
    // The store must actually be open (its worker opens it on its own thread), and a miss must
    // actually cost a transaction — without both, the assertion below is green by absence.
    common::settle_until(&mut harness, "the size store to open", |h| {
        h.state().session.size_cache().is_ready()
    });
    let opened = store_txns(&harness);
    let _ = harness.state().session.size_subtree_known(&root);
    assert_eq!(
        store_txns(&harness),
        opened + 1,
        "the probe miss must open exactly one store read transaction, or this session has no \
         size store to fall through to and the real assertion cannot fail"
    );
    let before = store_txns(&harness);
    for _ in 0..10 {
        let _ = harness.run_ok();
    }
    assert_eq!(
        store_txns(&harness) - before,
        0,
        "ten logic passes with a walk in flight opened store read transactions; the gate may ask \
         `size_subtree_known` only on the frames whose answer it uses",
    );
    // And the mode is still *on* and still waiting — the zero is the gate skipping the question,
    // not the gate having been skipped by leaving the mode or by the walk landing.
    assert_eq!(
        shown(&harness).flat,
        FlatMode::SizeTree,
        "still a Size Tree tab"
    );
    assert!(
        shown(&harness).pending_size.values().any(|w| w == &root),
        "the walk is still outstanding for the root"
    );
    assert!(
        !shown(&harness).tree.walk_failed,
        "and the tab did not latch its way out of the question"
    );
}

#[test]
fn the_tree_indent_and_the_triangle_agree_on_one_column_per_level() {
    // §10's geometry, stated as the invariant the mouse depends on: the triangle of a row at depth
    // `d` sits exactly where the painter put it, one `tree_indent` per level, and the name starts
    // after it — so a row whose siblings have triangles does not jitter, and a click between two
    // levels' triangles belongs to exactly one of them.
    let tokens = Tokens::dark();
    let row = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
    let mut previous: Option<egui::Rect> = None;
    for depth in 0..4 {
        let twisty = entry_row::twisty_rect(row, depth, &tokens);
        assert!(
            twisty.width() > 0.0 && twisty.height() > 0.0,
            "depth {depth} has a real hit target, not a degenerate rect"
        );
        assert!(
            twisty.min.x >= row.min.x + tokens.row_pad_x,
            "the triangle never sits left of the row's own padding"
        );
        if let Some(above) = previous {
            assert!(
                twisty.min.x > above.min.x,
                "depth {depth}'s triangle sits right of the level above it's: {twisty:?} vs {above:?}"
            );
        }
        // The name cell's content, which is what the painter lays out from: the triangle's own
        // width is reserved even on a row that paints nothing in it.
        let content = row.min.x + tokens.row_pad_x + entry_row::tree_name_offset(depth, &tokens);
        assert_eq!(
            content, twisty.max.x,
            "the glyph starts on the triangle's right edge, so the two cannot overlap"
        );
        previous = Some(twisty);
    }
    // A row one level deeper is exactly one `tree_indent` further right — the reason the test can
    // click a triangle by measuring the row rather than guessing at pixels.
    let at_zero = entry_row::twisty_rect(row, 0, &tokens);
    let at_one = entry_row::twisty_rect(row, 1, &tokens);
    assert_eq!(
        at_one.min.x - at_zero.min.x,
        tokens.tree_indent,
        "one indent, one level"
    );
}

// ================================================================ Step 4: a deep row is actionable
//
// Design §6's rule — *a row the tree shows is a row the shell can act on* — walked from the pane's
// side: the key-carrying `PaneCommand`s, the `selection_*` switch to `Tab::all_rows`, the keyed
// rename, the hold on a deep folder, the arrow chords, and §8.5's deletion-triggered re-arm.

/// One keyboard press through the harness's real event queue, so the chord goes through
/// `handle_keys`' lookup exactly as a user's would, and the frames run the logic pass that owns
/// the tree rebuild.
fn press_key(harness: &mut Harness<'static, ZenApp>, key: egui::Key) {
    harness.input_mut().events.push(egui::Event::Key {
        modifiers: Default::default(),
        physical_key: None,
        key,
        pressed: true,
        repeat: false,
    });
    harness.run();
    settle(harness);
}

/// The menu/chord seam: `ZenApp::dispatch`, the same front end the menu rows and the keyboard
/// share (plan **D7**).
fn dispatch(harness: &mut Harness<'static, ZenApp>, command: zenman_ui::keymap::Command) {
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch(PaneSlot::Left, command, &ctx);
    settle(harness);
}

/// Fold `beta` out through the *real* door — the triangle click, the `FoldNode` command, the
/// engine's listing — so the deep rows the Step 4 tests act on are rows a fetch produced, not
/// rows a test seeded.
fn unfold_beta(harness: &mut Harness<'static, ZenApp>) {
    let fold = twisty_centre(harness, "beta", 1);
    click_at(harness, fold);
    assert!(
        shown(harness).tree.kids("beta").is_some(),
        "`beta` was listed through the same door a user's click walks"
    );
}

#[test]
fn opening_a_deep_directory_row_navigates_the_tab_there() {
    // §12's "double-click / `Enter` a directory row": the pane's folder moves, the tree resets
    // with it, and the new root is sized (§8's one walk, now owned by `inner`).
    let mut harness = tree_harness("open-key");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    // The command `node_row_event`'s `ActivateKey` becomes in `apply_events` — the keyed twin of
    // the double-click the page rows have always had.
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::OpenKey {
            key: "beta/inner".into(),
        },
    );
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.path.to_string().ends_with("/inner"),
        "the tab navigated to the deep folder: {}",
        tab.path
    );
    assert!(
        tab.tree.kids("beta").is_none(),
        "the opened nodes went with the old root (§12's navigate reset)"
    );
    let names: Vec<String> = tab.entries.entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(
        names,
        vec!["b2.txt".to_string()],
        "and the page is the folder it moved to"
    );
    wait_for_walk(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.sizes.contains_key(&root_abs(tab)),
        "the new root has a number: the first walk's fan-out already sized `inner`, which is
         §1's promise that a folder measured once needs no disk read"
    );
}

#[test]
fn right_clicking_a_deep_row_menus_that_row() {
    // `ContextKey`: the fold rule the index form has (right-click selects an unselected row,
    // leaves a multi-selection alone), and a menu resolved through `row_by_key` — proven by
    // `on_dir`: a deep *directory* row must read as a directory, which it only can if the key
    // resolved to the tree row and not to a page row of the same name (there is none).
    let mut harness = tree_harness("context-key");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let at = node_rect(&harness, "inner").center();
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::ContextKey {
            key: "beta/inner".into(),
            at,
        },
    );
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.sel.contains("beta/inner"),
        "the right-click selected the deep row it landed on: {:?}",
        tab.sel.keys()
    );
    let target = harness
        .state()
        .menu
        .as_ref()
        .map(|open| open.target)
        .expect("the menu was adopted");
    assert_eq!(
        target,
        zenman_ui::menus::MenuTarget::Row {
            on_dir: true,
            on_run: false
        },
        "and the menu is about the deep directory, not the background or a page row"
    );
    // Go's other half: a right-click **outside** the selection replaces it — `inner` was the
    // first click's row, `b1.txt` is not in the set, so the set becomes the one row clicked.
    let at = node_rect(&harness, "b1.txt").center();
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::ContextKey {
            key: "beta/b1.txt".into(),
            at,
        },
    );
    settle(&mut harness);
    let keys: Vec<String> = shown(&harness).sel.keys().iter().cloned().collect();
    assert_eq!(
        keys,
        vec!["beta/b1.txt".to_string()],
        "a right-click on an unselected row folds it into the set as the whole selection"
    );
    // And a right-click *inside* the selection leaves the set and the anchor exactly where they
    // were — the same `fold_right_click` rule the index form has.
    let at = node_rect(&harness, "b1.txt").center();
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::ContextKey {
            key: "beta/b1.txt".into(),
            at,
        },
    );
    settle(&mut harness);
    let tab = shown(&harness);
    assert_eq!(
        tab.sel.keys().len(),
        1,
        "already-selected: the set is untouched: {:?}",
        tab.sel.keys()
    );
    assert_eq!(
        tab.sel.origin(),
        Some("beta/b1.txt"),
        "and so is the anchor"
    );
}

#[test]
fn a_deep_selection_copies_the_deep_path() {
    // §6's proof, the one that matters: `Copy` on a selected deep row queues **the deep file**,
    // not the root and not nothing. Before Step 4, `selection_fs` walked the page and a deep
    // selection answered an empty list — copy/delete would have silently targeted nothing (the
    // dispatch's `nothing_selected` toast) or, worse, whatever a name collision found first.
    let mut harness = tree_harness("copy-deep");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    // A real click on the deep row's body — the selection path, not a test writing the set.
    let body = node_rect(&harness, "b1.txt").center();
    click_at(&mut harness, body);
    assert!(
        shown(&harness).sel.contains("beta/b1.txt"),
        "the deep row selected through the visual order"
    );
    dispatch(&mut harness, zenman_ui::keymap::Command::Copy);
    let clip = harness
        .state()
        .session
        .clipboard()
        .expect("Copy queued something");
    let paths: Vec<String> = clip
        .items
        .iter()
        .map(|item| item.path.to_string())
        .collect();
    assert_eq!(
        paths.len(),
        1,
        "one row selected, one item queued: {paths:?}"
    );
    assert!(
        paths[0].ends_with("beta/b1.txt"),
        "the queued path is the DEEP file, not the tab's folder: {}",
        paths[0]
    );
}

#[test]
fn rename_works_on_a_deep_row() {
    // Sweep a name an earlier failed run left behind: `nested_tree` re-creates `b1.txt`, so a
    // stale `renamed.txt` would turn the rename below into a collision instead of a rename.
    let _ = std::fs::remove_file(
        common::nested_tree("rename-deep")
            .join("beta")
            .join("renamed.txt"),
    );
    // F2 arms by key already (`start_rename` reads the selection), so Step 4's halves are the
    // editor *drawing* on a tree row (`finish_editor` seeds through `row_by_key`, the field lands
    // on the indented name) and the commit resolving its key.
    let mut harness = tree_harness("rename-deep");
    let dir = shown_dir(&harness);
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let body = node_rect(&harness, "b1.txt").center();
    click_at(&mut harness, body);
    press_key(&mut harness, egui::Key::F2);
    assert_eq!(
        shown(&harness).rename_target.as_deref(),
        Some("beta/b1.txt"),
        "F2 armed the rename on the deep row"
    );
    // The live editor: `finish_editor` seeds it during the draw only when the arming's key names
    // a row it can resolve — before Step 4 a deep key was *cleared* here (the page scan found
    // nothing), so `rename_target` above already says the resolver reached the node. This is the
    // other half: the field itself exists.
    assert!(
        shown(&harness).rename_editor.is_some(),
        "the in-cell rename editor was seeded for the deep row"
    );
    // Commit through the pane's own command (what Enter sends from a deep row).
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::CommitRenameKey {
            key: "beta/b1.txt".into(),
            name: "renamed.txt".into(),
        },
    );
    settle(&mut harness);
    assert!(
        dir.join("beta").join("renamed.txt").exists(),
        "the file on disk is the new name"
    );
    assert!(
        shown(&harness).rename_target.is_none(),
        "and the editor is disarmed"
    );
    // `BeginRenameKey` is the same arming named directly: it arms on a key the selection does not
    // even hold, and a key naming nothing is refused out loud. Which key that is *now* is Step 5's
    // change: the rename invalidates `beta`, the re-fetch replaces the node's listing, so the row
    // on screen says `renamed.txt` and `row_by_key` answers the same — the old key is refused, the
    // new one arms. (Before Step 5 the old key kept resolving until the next fold-out: that was the
    // gap this step closes, not a rule to pin.)
    wait_for_row(&mut harness, "beta/renamed.txt", true);
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::BeginRenameKey {
            key: "beta/renamed.txt".into(),
        },
    );
    assert_eq!(
        shown(&harness).rename_target.as_deref(),
        Some("beta/renamed.txt"),
        "the re-read row arms by its new key"
    );
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::CancelRename);
    let texts: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|n| n.text.clone())
        .collect();
    // The other half of the same re-read: the key the rename replaced is a row no longer, so the
    // arming that used to work until the next fold-out now walks the refusal below.
    assert!(
        shown(&harness).row_by_key("beta/b1.txt").is_none(),
        "the old key stopped naming a row the moment the node was re-read"
    );
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::BeginRenameKey {
            key: "nowhere/nothing.txt".into(),
        },
    );
    let after: Vec<String> = harness
        .state()
        .notices
        .queued()
        .iter()
        .map(|n| n.text.clone())
        .collect();
    assert!(
        after.len() > texts.len() && after.iter().any(|t| t.contains("no row")),
        "a key that names no row says so: {after:?}"
    );
    // Leave the fixture tidy for whoever reaps it.
    let _ = std::fs::rename(
        dir.join("beta").join("renamed.txt"),
        dir.join("beta").join("b1.txt"),
    );
}

#[test]
fn arrows_fold_unfold_descend_and_answer_nothing_in_a_plain_tab() {
    // §12's `ArrowLeft`/`ArrowRight` row, one press one move: Right on a never-listed directory
    // *only* fetches-and-opens (the click's own path), the next Right descends; Left on an open
    // directory folds, on a folded one or a file steps to the parent, and a root child answers
    // nothing (the root row is not a cursor stop — §6).
    let mut harness = tree_harness("arrows");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    // Put the cursor on `beta` the way a click does.
    let body = node_rect(&harness, "beta").center();
    click_at(&mut harness, body);
    assert_eq!(shown(&harness).sel.origin(), Some("beta"));
    // Right: never listed → the fold-out, not a cursor move.
    press_key(&mut harness, egui::Key::ArrowRight);
    let tab = shown(&harness);
    assert!(
        tab.tree.kids("beta").is_some(),
        "Right fetched and opened the node (same path as a triangle click)"
    );
    assert!(!tab.tree.is_folded("beta"));
    assert_eq!(
        tab.sel.origin(),
        Some("beta"),
        "and did not move the cursor"
    );
    // Right again: open and listed → descend onto the first child. The children tie at 3 B, so
    // §9's name order puts `b1.txt` before `inner`.
    press_key(&mut harness, egui::Key::ArrowRight);
    assert_eq!(
        shown(&harness).sel.origin(),
        Some("beta/b1.txt"),
        "the cursor stepped onto the first child"
    );
    // Left on a file: step to the parent node's row.
    press_key(&mut harness, egui::Key::ArrowLeft);
    assert_eq!(
        shown(&harness).sel.origin(),
        Some("beta"),
        "the file's parent row, not its sibling"
    );
    // Left on an open directory: fold, cursor stays.
    press_key(&mut harness, egui::Key::ArrowLeft);
    let tab = shown(&harness);
    assert!(tab.tree.is_folded("beta"), "Left folded the open node");
    assert_eq!(tab.sel.origin(), Some("beta"));
    // Left on a folded directory: step to the parent — which is the root row, and the root row
    // answers no key, so the cursor stays.
    press_key(&mut harness, egui::Key::ArrowLeft);
    assert_eq!(
        shown(&harness).sel.origin(),
        Some("beta"),
        "a root child has no nameable parent to land on"
    );
    // Right on a file row: nothing at all.
    let body = node_rect(&harness, "top.txt").center();
    click_at(&mut harness, body);
    press_key(&mut harness, egui::Key::ArrowRight);
    let tab = shown(&harness);
    assert_eq!(
        tab.sel.origin(),
        Some("top.txt"),
        "a file descends into nothing"
    );
    assert!(tab.tree.kids("top.txt").is_none(), "and is never fetched");

    // The same two keys in a *plain* tab: nothing. This is the promise that made them free to
    // bind (§10/D8), so it is tested, not asserted in a comment.
    let mut plain = tree_harness("arrows-plain");
    // No `choose_flat`: the tab lists the folder the ordinary way.
    plain.get_by_label("beta").click();
    settle(&mut plain);
    press_key(&mut plain, egui::Key::ArrowRight);
    press_key(&mut plain, egui::Key::ArrowRight);
    let tab = shown(&plain);
    assert_eq!(
        tab.sel.origin(),
        Some("beta"),
        "ArrowRight in a plain tab moves nothing and folds nothing: {:?}",
        tab.sel.keys()
    );
    assert!(tab.tree.kids("beta").is_none(), "and fetches nothing");
    press_key(&mut plain, egui::Key::ArrowLeft);
    assert_eq!(
        shown(&plain).sel.origin(),
        Some("beta"),
        "ArrowLeft in a plain tab is the same nothing (it used to be unbound)"
    );
}

#[test]
fn the_arrow_cursor_steps_onto_rows_that_were_off_screen() {
    // `move_cursor_to_key` must carry `move_cursor`'s scroll bookkeeping: the parent row a Left
    // step lands on can be *above the fold*, and a cursor nobody can see is a cursor lost. The
    // assertion reads the `jump_to_row` request the scroller answers — dispatched without a
    // settle, because a frame is exactly what consumes the request.
    let mut harness = many_harness("fold-scroll");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    // Forty children under `many`, sized `i` bytes each: sorted biggest-first, the small ones —
    // the ones the bottom of the pane shows — are the last rows of a 42-row order.
    let kids: Vec<FileEntry> = (0..40)
        .map(|i| kid(&format!("f{i}.txt"), false, i64::from(i)))
        .collect();
    open_node(&mut harness, "many", kids);
    // Scroll to the bottom, the way a jump-to-row does, and prove the parent went off screen.
    shown_mut(&mut harness).scroll.jump_to_row = Some(41);
    settle(&mut harness);
    assert!(
        shown(&harness).scroll.first > 5,
        "the pane is scrolled well past `many`'s row: first = {}",
        shown(&harness).scroll.first
    );
    // Park the cursor on a row the *scrolled* pane shows (no click needed — `select_key` is the
    // same state a click leaves), then press Left through the dispatch seam and read the
    // request the scroll helper filed.
    shown_mut(&mut harness).sel.select_key("many/f1.txt");
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::FoldNode, &ctx);
    let tab = shown(&harness);
    assert_eq!(
        tab.sel.origin(),
        Some("many"),
        "Left stepped the cursor from the file to its parent's row"
    );
    assert_eq!(
        tab.scroll.jump_to_row,
        Some(1),
        "and asked the scroller to bring row 1 (the parent, under the root row) back on screen"
    );
}

/// Rev 2.2's F2: `handle_keys` runs **before** `tick_size_trees` in the logic pass, so a key that
/// arrives in the pass right after a *synchronous* page swap used to move the cursor over the
/// order of the page that is gone — `Selection` then holds a key the tab cannot name, which is a
/// wrong row for Copy/Delete, and the paint reconciliation never fixes the *selection* at all.
/// The cursor path now runs `Tab::tree_rows_ready` first: free on every ordinary keypress (it is
/// on the stamp), one rebuild when the stamp says the page moved.
#[test]
fn a_key_after_a_synchronous_page_swap_selects_a_row_the_tab_has() {
    let mut harness = tree_harness("f2-stale-key");
    choose_flat(&mut harness, "Size Tree");
    settle(&mut harness);
    // The synchronous swap, spelled the way `Refresh`/`Open` spell it when the listing answers
    // `Receipt::Done` inside the same command: `Tab::set_page` with a page that shares **no key**
    // with the loaded one. The cached order is now one command behind and no logic pass has run
    // since — the exact window the keyboard used to read.
    {
        let tab = shown_mut(&mut harness);
        let path = tab.path.clone();
        let fresh = vec![kid("zeta.txt", false, 7), kid("eta.txt", false, 3)];
        tab.set_page(Arc::new(zenman_core::entry::DirPage {
            entries: fresh,
            ..zenman_ui::state::empty_page(path)
        }));
    }
    // The key that races it: `ArrowDown` with no cursor yet lands on the first selectable row of
    // whatever order the key path read. Stale, that row is `alpha` — a key of the page that is
    // gone; fresh, it is `zeta.txt`.
    press_key(&mut harness, egui::Key::ArrowDown);
    let tab = shown(&harness);
    let origin = tab
        .sel
        .origin()
        .expect("ArrowDown put the cursor on a row")
        .to_string();
    let keys: Vec<String> = tab
        .all_rows()
        .map(|e| Tab::row_key(e).to_string())
        .collect();
    assert!(
        keys.contains(&origin),
        "the selection holds {origin}, which is not a row the tab can name: {keys:?} — the key          path read the order of the page that was swapped away"
    );
    assert_eq!(
        origin, "zeta.txt",
        "and it is on the row the *current* page leads with, not merely on a named one"
    );
}

#[test]
#[cfg(unix)]
fn a_hold_on_a_deep_folder_measures_that_folder() {
    // The 1.5 s hold on a *deep* directory row. `hold_sight` reports any row `entry_at` answers,
    // so the pane already armed; what Step 4 fixed is `measure_row_size`, which used to scan the
    // page only and found nothing for `x/noread`. The walk it starts names the deep path in its
    // job label — and it is the only new walk, so the root was not measured in its place.
    let session = common::session("hold-deep");
    let root = fixture_dir("hold-deep").join("hold-root");
    let noread = common::FixtureMode::claim(&root.join("x").join("noread"));
    std::fs::create_dir_all(root.join("x").join("noread")).expect("the deep directory");
    std::fs::write(root.join("x").join("noread").join("hidden.bin"), b"deep")
        .expect("a file nobody can reach");
    noread.restrict(0o000);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&root));
    let mut harness = build(app);
    choose_flat_at(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    assert_eq!(
        walks(&harness),
        1,
        "the mode's own root walk, which sized `x` and left `noread` a `~` lower bound"
    );
    // Open `x` — the real fold-out — so `noread` is a deep row.
    let fold = twisty_centre(&harness, "x", 1);
    click_at(&mut harness, fold);
    assert!(shown(&harness).tree.kids("x").is_some());
    // A `~` row is a row `Session::dir_size` will walk again (the partial flag refuses the
    // shortcut), so the hold's consequence is a *job*, and the job's label is the path it walks.
    let at = node_rect(&harness, "noread").center();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(at));
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Secondary,
        pressed: true,
        modifiers: egui::Modifiers::default(),
    });
    harness.step();
    for _ in 0..7 {
        // One frame per step, `kittest`'s 1/4 s clock included: 1.75 s > the 1.5 s timer.
        harness.step();
    }
    let labels: Vec<String> = harness
        .state()
        .jobs
        .by_origin
        .values()
        .map(|job| job.label.clone())
        .collect();
    assert!(
        labels.iter().any(|l| l.ends_with("x/noread")),
        "the hold on the deep row measured THAT folder: {labels:?}"
    );
    // Part D changed this count deliberately. The hold is the fresh route now, and the fresh
    // route's reset is §9.2's delete triple — subject, subtree, **and every strict ancestor**,
    // the same triple `dir_size_fresh` (Properties ▸ Recalculate) has always run on a deep row.
    // The root's row counted `noread`'s bytes, so it goes too, and §8.4's gate then self-heals:
    // exactly one re-ask of the root, which lands and satisfies — three walks, stable, and the
    // loop-proof says not a fourth.
    common::settle_until(&mut harness, "the gate's one root re-ask to land", |h| {
        walks(h) == 3 && shown(h).pending_size.is_empty()
    });
    let labels: Vec<String> = harness
        .state()
        .jobs
        .by_origin
        .values()
        .map(|job| job.label.clone())
        .collect();
    assert_eq!(
        walks(&harness),
        3,
        "the entry walk, the hold's deep walk, and ONE re-ask of the root the reset forgot: \
         {labels:?}"
    );
    // …and the deep folder's mode comes back with `noread`'s guard, however the test ended.
}

#[test]
#[cfg(unix)]
fn a_delete_under_a_latched_tree_gets_the_numbers_back() {
    // §8.5's self-healing on the tab whose gate can never satisfy — rewritten for the delta
    // (`size-tree` §8.5's credit path, `size-cache` §9.3's pair in one unit): a tree containing
    // one unreadable directory latches after the first walk, and the OLD build could only get
    // the numbers back through the re-arm's blank frame plus a second prune walk. Under the
    // credit, the delete subtracts from the ancestor rows in place: `beta`'s number never leaves
    // the map, the totals that land are the disk's, and the walk count stays at one.
    let session = common::session("rearm");
    let root = fixture_dir("rearm").join("rearm-root");
    // Sweep a mode left behind by an earlier *failed* run, and promise to leave none behind for
    // the next (`common::FixtureMode`, the pattern every chmod test shares).
    let noread = common::FixtureMode::claim(&root.join("noread"));
    std::fs::create_dir_all(root.join("noread")).expect("the unreadable directory");
    std::fs::write(root.join("noread").join("hidden.bin"), vec![b'x'; 100]).expect("a file");
    std::fs::create_dir_all(root.join("beta")).expect("the readable directory");
    std::fs::write(root.join("beta").join("b1.txt"), b"b1\n").expect("a deep file");
    noread.restrict(0o000);
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&root));
    let mut harness = build(app);
    choose_flat_at(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    for _ in 0..4 {
        harness.run();
    }
    let root_abs = root_abs(shown(&harness));
    let beta_abs = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .expect("`beta` is a row of the fixture");
        tab.row_abs(entry).expect("a host row")
    };
    let beta_before = shown(&harness)
        .sizes
        .get(&beta_abs)
        .unwrap_or_else(|| panic!("`beta` has a number, from the one root walk"))
        .bytes;
    let root_before = shown(&harness).sizes[&root_abs].bytes;
    assert!(
        shown(&harness).tree.walk_failed,
        "and the tab latched: the picture can never complete over a `noread`"
    );
    assert_eq!(walks(&harness), 1, "one walk, latched, nothing asking");
    // Open `beta` for real, select the deep file, delete it through the product's own verb
    // (which doubles as the §14.6 proof: `Command::Delete` on a deep selection).
    let fold = twisty_centre(&harness, "beta", 1);
    click_at(&mut harness, fold);
    assert!(shown(&harness).tree.kids("beta").is_some());
    shown_mut(&mut harness).sel.select_key("beta/b1.txt");
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    // The delete is a job (the trash move answers `Running`), so the disk change has to settle
    // *before* the observation loop starts.
    common::settle_until(&mut harness, "the deep delete to reach the disk", |_| {
        !root.join("beta").join("b1.txt").exists()
    });
    // Frame by frame: (a) `beta`'s key never leaves the map — the delta credits the ancestor it
    // stands under, and the refresh pass keeps getting an answer for it, so there is no blank
    // window to witness any more; (b) the numbers that land are the credited ones; (c) no second
    // walk ever started.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        // One frame per iteration, not `run_ok`'s settle-until-quiet: a batching runner would
        // swallow a blank frame if one ever came back, and "never" is the assertion.
        harness.step();
        {
            let tab = shown(&harness);
            assert!(
                tab.sizes.contains_key(&beta_abs),
                "(a) the delete must never blank the ancestor it credits"
            );
            if tab
                .sizes
                .get(&beta_abs)
                .is_some_and(|s| s.bytes == beta_before - 3)
                && tab
                    .sizes
                    .get(&root_abs)
                    .is_some_and(|s| s.bytes == root_before - 3)
            {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "(b) the credited numbers never arrived: beta {:?}",
            shown(&harness).sizes.get(&beta_abs)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        walks(&harness),
        1,
        "(c) no re-arm, no re-walk: the delta answered the delete in place"
    );
    assert!(
        shown(&harness).tree.walk_failed,
        "the latch is untouched — the credit never needed it"
    );
}

// ==================================================================== Step 5: the rows follow a change
//
// The mode's whole loop is *see a hog, delete it, see the new totals*, and Step 5 owns the middle
// step: a mutation inside an **opened node** has to leave its rows as well as its numbers. The
// numbers were Step 3's (`invalidation` + `tick_size_trees`' re-arm); the rows are `route`'s node
// mark (`jobs_ui.rs`) and `ZenApp::refresh_stale_tree_nodes` (`app.rs`), which re-read exactly the
// opened nodes a `DirChanged` named and nothing else.

#[test]
fn a_deep_delete_takes_its_row_out_of_the_tree_without_a_refold() {
    // Sweep a planted name an earlier failed run left behind (see `rename_works_on_a_deep_row`).
    let _ = std::fs::remove_file(common::nested_tree("refold-delete").join("unseen.txt"));
    // §15 step 5's headline case, from §1: the row of the file that no longer exists must leave
    // the screen on its own. `beta` stays open the whole time — no fold, no refold, no re-list of
    // the tab's folder (which is *also* asserted, because the pane-relist rule is the neighbour
    // this one must not imitate).
    let mut harness = tree_harness("refold-delete");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let dir = shown_dir(&harness);
    // A root file the page has never seen. If the delete caused a re-list, this is what would
    // prove it — and a re-list is what must NOT happen: the change is inside `beta`, not in the
    // tab's folder.
    std::fs::write(dir.join("unseen.txt"), b"unseen\n").expect("a root file the page has not seen");
    let page = page_of(&harness);
    assert!(
        !shown(&harness)
            .entries
            .entries
            .iter()
            .any(|e| e.name == "unseen.txt"),
        "the planted file is not on the page yet (that is the point of planting it)"
    );
    // Click the deep row, delete it with the product's own verb.
    let at = node_rect(&harness, "b1.txt").center();
    click_at(&mut harness, at);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    common::settle_until(&mut harness, "the deep delete to reach the disk", |_| {
        !dir.join("beta").join("b1.txt").exists()
    });
    // …and now the row. Nothing else takes it: the tab's page never changed, so the only witness
    // is the node re-read that the `DirChanged` naming `<root>/beta` queued.
    wait_for_row(&mut harness, "beta/b1.txt", false);
    assert_eq!(
        label_count(&harness, "b1.txt"),
        0,
        "the deleted row is out of the widget tree, not just out of the order"
    );
    let tab = shown(&harness);
    assert!(
        tab.tree.kids("beta").is_some() && !tab.tree.is_folded("beta"),
        "and `beta` is still the open node it was: the correction was a re-read, not a refold"
    );
    assert!(
        !tab.sel.contains("beta/b1.txt"),
        "the selection lost the key the new listing lost: {:?}",
        tab.sel.keys()
    );
    assert!(
        std::sync::Arc::ptr_eq(&page, &tab.entries),
        "the tab did NOT re-list its root: the page is the same `Arc` it was before the delete"
    );
    let _ = std::fs::remove_file(dir.join("unseen.txt"));
}

#[test]
fn an_emptied_node_loses_its_triangle_because_the_re_read_said_so() {
    // §5.4's rule, reached the only way it can be: `beta/inner` had one child, it is gone, and the
    // re-read of `beta/inner` answers an empty listing. A node listed-and-empty has no triangle —
    // a claim about the disk, not a guess, which is why the re-read is what earns it.
    let mut harness = tree_harness("refold-empty");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    // Open `inner` through its own triangle, at depth 2 under `beta`.
    let fold = twisty_centre(&harness, "inner", 2);
    click_at(&mut harness, fold);
    assert!(
        shown(&harness).tree.kids("beta/inner").is_some(),
        "`beta/inner` is an opened node now"
    );
    let at = node_rect(&harness, "b2.txt").center();
    click_at(&mut harness, at);
    let dir = shown_dir(&harness);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    common::settle_until(&mut harness, "the last child to reach the trash", |_| {
        !dir.join("beta").join("inner").join("b2.txt").exists()
    });
    wait_for_row(&mut harness, "beta/inner/b2.txt", false);
    common::settle_until(&mut harness, "`inner` to lose its triangle", |h| {
        shown(h)
            .tree
            .shared()
            .rows
            .iter()
            .find(|row| row.key == "beta/inner")
            .is_some_and(|row| !row.has_children)
    });
    let tab = shown(&harness);
    let inner = tab.tree.kids("beta/inner").expect("still an opened node");
    assert!(
        inner.entries.is_empty(),
        "listed, and empty: the honest answer, and the one only a re-read can give (§5.4)"
    );
}

#[test]
#[cfg(unix)]
fn a_failed_re_read_keeps_the_opened_grandchild_listing() {
    // A re-read that **fails** is not the engine's report of what the directory contains — so it
    // must not forget the listings of opened grandchildren. `beta` loses its READ bit but keeps
    // write+exec (0300): the node can no longer be listed, and the delete inside it still works,
    // which is the transient-`EACCES` shape (the same rule as the size cache's §8.2 “prune only
    // on a clean row”, at the listing layer).
    let mut harness = tree_harness("refold-eacces");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let fold = twisty_centre(&harness, "inner", 2);
    click_at(&mut harness, fold);
    assert!(
        shown(&harness).tree.kids("beta/inner").is_some(),
        "`beta/inner` is an opened node now — the listing the failed re-read must not discard"
    );
    let inner_before = listed_entries(&harness, "beta/inner");
    // Take `beta`'s read bit, then change what it contains through the product's own verb.
    let beta = common::nested_tree_path("refold-eacces").join("beta");
    let mode = common::FixtureMode::claim(&beta);
    mode.restrict(0o300);
    let at = node_rect(&harness, "b1.txt").center();
    click_at(&mut harness, at);
    let dir = shown_dir(&harness);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    common::settle_until(&mut harness, "the delete to reach the disk", |_| {
        !dir.join("beta").join("b1.txt").exists()
    });
    // The re-read has *landed* when the node's listing is the empty one §B.4 writes on a failure
    // — that empty listing is the shell's rendering of “could not read”, and the assertion below
    // is about what it must NOT do on the way in.
    common::settle_until(&mut harness, "the failed re-read to land", |h| {
        shown(h)
            .tree
            .kids("beta")
            .is_some_and(|kids| kids.entries.is_empty())
    });
    let tab = shown(&harness);
    let inner = tab
        .tree
        .kids("beta/inner")
        .expect("a failed re-read of `beta` must not discard `beta/inner`'s listing");
    assert!(
        std::sync::Arc::ptr_eq(&inner_before, &inner.entries),
        "the opened grandchild's listing is the SAME `Arc` it was: the disk never disputed it"
    );
    // The selection half of the rule keeps its side of the bargain: the empty listing really did
    // take the rows off the screen, so a selection holding one of them has to go.
    assert!(
        !tab.sel.contains("beta/b1.txt"),
        "and the selection lost the row the written listing lost: {:?}",
        tab.sel.keys()
    );
}

#[test]
fn a_paste_into_an_open_node_lands_its_row() {
    // Sweep a pasted name an earlier failed run left behind, or the paste is a collision.
    let _ = std::fs::remove_file(
        common::nested_tree("refold-paste")
            .join("beta")
            .join("top.txt"),
    );
    // The other direction: `Paste inside` a selected directory is the shell's own verb for putting
    // a file *into* an opened node, and the paste job invalidates that node — so the new row has
    // to arrive on its own. The paste is a job, so the fixture is waited for on the disk and the
    // row on the state, each with the stepping `settle_until` (a live job repaints on purpose).
    let mut harness = tree_harness("refold-paste");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let dir = shown_dir(&harness);
    // Copy the page's `top.txt`…
    let at = node_rect(&harness, "top.txt").center();
    click_at(&mut harness, at);
    dispatch(&mut harness, zenman_ui::keymap::Command::Copy);
    // …and paste it inside `beta`, the open node.
    let at = node_rect(&harness, "beta").center();
    click_at(&mut harness, at);
    dispatch(&mut harness, zenman_ui::keymap::Command::PasteInside);
    common::settle_until(&mut harness, "the paste to reach the disk", |_| {
        dir.join("beta").join("top.txt").exists()
    });
    wait_for_row(&mut harness, "beta/top.txt", true);
    let tab = shown(&harness);
    let names: Vec<String> = tab
        .tree
        .kids("beta")
        .expect("beta is open")
        .entries
        .iter()
        .map(|e| e.name.clone())
        .collect();
    assert!(
        names.iter().any(|n| n == "top.txt"),
        "the pasted file is in the node's listing: {names:?}"
    );
    assert_eq!(
        label_count(&harness, "top.txt"),
        2,
        "and it is painted twice — once as the root child it also is, once as the deep row"
    );
    let _ = std::fs::remove_file(dir.join("beta").join("top.txt"));
}

#[test]
fn a_renamed_deep_row_updates_its_row() {
    let _ = std::fs::remove_file(
        common::nested_tree("refold-rename")
            .join("beta")
            .join("renamed.txt"),
    );
    // Rename is the third mutation, and the one whose absence was written into Step 4's test as a
    // fact about the mode ("the node's listing still holds the old name until the next fold-out").
    // It was a fact about the gap. Now the re-read makes the row say the new name.
    let mut harness = tree_harness("refold-rename");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let dir = shown_dir(&harness);
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::CommitRenameKey {
            key: "beta/b1.txt".into(),
            name: "renamed.txt".into(),
        },
    );
    common::settle_until(&mut harness, "the rename to reach the disk", |_| {
        dir.join("beta").join("renamed.txt").exists()
    });
    wait_for_row(&mut harness, "beta/renamed.txt", true);
    let tab = shown(&harness);
    assert!(
        !has_row(tab, "beta/b1.txt"),
        "the old name leaves the order, so the old key stops naming a row"
    );
    assert_eq!(label_count(&harness, "renamed.txt"), 1);
    assert_eq!(label_count(&harness, "b1.txt"), 0);
    // Leave the fixture as the next run of this tag expects it.
    let _ = std::fs::rename(
        dir.join("beta").join("renamed.txt"),
        dir.join("beta").join("b1.txt"),
    );
}

#[test]
fn a_change_in_a_node_nobody_opened_starts_no_listing() {
    let _ = std::fs::remove_dir(
        common::nested_tree("refold-closed")
            .join("alpha")
            .join("deeper"),
    );
    // The rule's negative half, and the reason the pass is not "re-read everything on a change":
    // `beta` is open, `alpha` is not, and a change inside `alpha` corrects no row anyone can see.
    // `beta`'s listing is not re-read either — the event does not name it.
    let mut harness = tree_harness("refold-closed");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let before = listed_entries(&harness, "beta");
    let rows = cached_rows(shown(&harness));
    let dir = shown_dir(&harness);
    let alpha = abs(&dir.join("alpha"));
    let origin = harness.state().session.next_origin();
    harness
        .state_mut()
        .session
        .mkdir(
            &zenman_core::ops::mkdir::MkdirReq::new(alpha, "deeper"),
            origin,
        )
        .expect("the mkdir succeeds");
    common::settle_until(&mut harness, "the new directory to reach the disk", |_| {
        dir.join("alpha").join("deeper").exists()
    });
    // A frame past the event, and the tree answers the same both ways: no node for `alpha`, and
    // the same `Arc` for `beta`.
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.tree.kids("alpha").is_none(),
        "a directory nobody opened is not listed by a change inside it"
    );
    assert_eq!(
        tab.tree.shared().kids.len(),
        1,
        "one opened node before, one after: the pass opened nothing"
    );
    assert!(
        std::sync::Arc::ptr_eq(&before, &tab.tree.kids("beta").expect("beta").entries),
        "and the node that *is* open was not re-read for a change it has no row of"
    );
    assert_eq!(cached_rows(tab), rows, "and the painted order is unchanged");
    let _ = std::fs::remove_dir(dir.join("alpha").join("deeper"));
}

#[test]
fn a_delete_under_a_measured_tree_gets_the_new_number_back() {
    // §2's promise and §1's loop, in the shape that needs no latch: every directory is readable,
    // so the first walk *satisfies* the gate. What the build does with the delete is now the
    // delta, not the re-walk (`size-tree` §8.5's credit path): the ancestor rows are subtracted
    // **in place** — `beta` goes 6 to 3 with no second `DirSize` job, the map never blanks for a
    // credited ancestor, and the painted root row moves with it. This pins all three halves.
    let mut harness = tree_harness("rearm-plain");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let dir = shown_dir(&harness);
    let root = root_abs(shown(&harness));
    let beta_abs = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .expect("`beta` is a row of the fixture");
        tab.row_abs(entry).expect("a host row")
    };
    let before = shown(&harness)
        .sizes
        .get(&beta_abs)
        .unwrap_or_else(|| panic!("`beta` reads a number from the one root walk"))
        .bytes;
    let root_before = shown(&harness).sizes[&root].bytes;
    assert_eq!(before, 6, "b1.txt (3 B) and inner/b2.txt (3 B)");
    assert!(
        !shown(&harness).tree.walk_failed,
        "and the tab is NOT latched: a readable tree can satisfy the gate"
    );
    assert_eq!(walks(&harness), 1, "one walk so far");
    let at = node_rect(&harness, "b1.txt").center();
    click_at(&mut harness, at);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    // Frame by frame: `beta`'s key must never leave the map (the delta credits the ancestor, so
    // the refresh pass keeps getting an answer), and the totals that land are the disk's.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        // One frame per iteration: a batching runner would swallow a blank frame if one ever
        // came back, and "never" is half the assertion.
        harness.step();
        {
            let tab = shown(&harness);
            assert!(
                tab.sizes.contains_key(&beta_abs),
                "the delta must never blank the ancestor it credits"
            );
            if tab
                .sizes
                .get(&beta_abs)
                .is_some_and(|s| s.bytes == before - 3)
                && tab
                    .sizes
                    .get(&root)
                    .is_some_and(|s| s.bytes == root_before - 3)
            {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the credited numbers never arrived: beta {:?}, root {:?}",
            shown(&harness).sizes.get(&beta_abs),
            shown(&harness).sizes.get(&root)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let tab = shown(&harness);
    assert_eq!(
        tab.sizes[&beta_abs].bytes, 3,
        "the ancestor row came down to the bytes that are still there, credited by the mode and \
         not asked for by the user (§1's loop: see a hog, delete it, see the new totals)"
    );
    let root_row = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.is_root)
        .expect("the root row");
    assert_eq!(
        root_row.bytes,
        Some(root_before - 3),
        "and the root row, the other ancestor, moved with it: 3 B left the tree"
    );
    assert_eq!(
        walks(&harness),
        1,
        "no second `DirSize` job for one deletion: the delta keeps the gate shut (product rule D1)"
    );
    let _ = std::fs::write(dir.join("beta").join("b1.txt"), b"b1\n");
}

#[test]
fn a_delta_delete_never_rearms_the_gate() {
    // The gate half of the delta, on the case a file hint cannot cover: a **directory** row
    // (`inner`, with its own cached row) goes, its parent's row is subtracted from the service's
    // own numbers, and the re-arm's `held` snapshot cannot fire because `delete_req` dropped the
    // subject key the moment the delete was asked. No walk, no latch move.
    let mut harness = tree_harness("delta-dir");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let dir = shown_dir(&harness);
    let inner_abs = {
        let tab = shown(&harness);
        let kids = tab.tree.kids("beta").expect("`beta` is open");
        tab.row_abs(
            kids.entries
                .iter()
                .find(|e| e.name == "inner")
                .expect("`inner` is a row of `beta`"),
        )
        .expect("a host row")
    };
    let beta_abs = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .expect("`beta` is a root row");
        tab.row_abs(entry).expect("a host row")
    };
    let inner_before = shown(&harness).sizes[&inner_abs].bytes;
    let beta_before = shown(&harness).sizes[&beta_abs].bytes;
    assert_eq!(inner_before, 3, "`inner` holds b2.txt (3 B)");
    assert_eq!(beta_before, 6, "`beta` holds b1.txt and `inner`");
    assert_eq!(walks(&harness), 1, "one walk so far");
    let at = node_rect(&harness, "inner").center();
    click_at(&mut harness, at);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        harness.step();
        {
            let tab = shown(&harness);
            if tab
                .sizes
                .get(&beta_abs)
                .is_some_and(|s| s.bytes == beta_before - 3)
            {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the parent's credited total never arrived: {:?}",
            shown(&harness).sizes.get(&beta_abs)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let tab = shown(&harness);
    assert!(
        !tab.sizes.contains_key(&inner_abs),
        "the subject key stays out of the map — its own deletion must not re-arm the gate"
    );
    assert_eq!(
        tab.sizes[&beta_abs].bytes,
        beta_before - 3,
        "the parent row came down by `inner`'s total, asked by nobody"
    );
    assert_eq!(walks(&harness), 1, "and still no second walk");
    assert!(!tab.tree.walk_failed, "the latch never moved");
    let _ = std::fs::write(dir.join("beta").join("inner").join("b2.txt"), b"b2\n");
}

#[test]
fn entering_the_size_tree_again_reshadows_even_a_complete_cache() {
    // Product rule D2: the delta-maintained cache is trusted until the next **entry**, and an
    // entry is a full re-seed (`dir_size_fresh` semantics, `size-cache` §11.3's two-step). A
    // complete, satisfying cache no longer stops the second entry from asking — today it asked
    // zero times, which is exactly the hole the delta opens and re-entry must close.
    let mut harness = tree_harness("reentry");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    assert_eq!(walks(&harness), 1, "the first entry: one walk");
    let root = root_abs(shown(&harness));
    assert!(
        shown(&harness).sizes.contains_key(&root),
        "and the cache is complete"
    );
    assert!(
        harness.state().session.size_subtree_known(&root),
        "complete enough that the OLD gate would have asked nothing"
    );
    choose_flat(&mut harness, "This folder");
    choose_flat(&mut harness, "Size Tree");
    assert_eq!(
        walks(&harness),
        2,
        "re-entry asks again despite the complete cache — one fresh scan per entry"
    );
    wait_for_walk(&mut harness);
    assert!(
        shown(&harness).sizes.contains_key(&root),
        "and the numbers come back after the rescan"
    );
    settle(&mut harness);
    assert_eq!(
        walks(&harness),
        2,
        "one scan per entry, never one per frame"
    );
}

// ============================================================ the root's own re-list, and the tree
//
// §15 step 5 was written for a **node** re-fetch, and the root has a re-fetch of its own — the
// re-list every `DirChanged` in the tab's folder drives. Two doors the pass never walked: the
// root's children are `Tab::entries` and never a `kids` key, so the "forget what the fresh listing
// no longer names" rule had nothing to read; and the queue is drained once for the whole app, so a
// pass that asked only the *shown* tab threw the answer away for every tab behind it.

#[test]
fn deleting_an_open_folder_takes_its_opened_children_off_the_tree() {
    // B2. `beta` is an OPENED node when it goes. The root re-lists, `beta` stops being a shown row,
    // and the order builder's orphan rule — which is written for a page that *truncated*, where
    // the missing row is still a row — re-attached `beta/b1.txt` at depth 1. The pane then paints
    // a row for a file whose parent is gone, `row_by_key` still resolves it, and `row_abs` names a
    // path that exists nowhere. The fix is the root's half of the same rule, on the page.
    let mut harness = tree_harness("root-forget");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    // `beta/inner` is opened too, so the drop has to prove it takes a node's SUBTREE and not just
    // the key the listing lost.
    let fold = twisty_centre(&harness, "inner", 2);
    click_at(&mut harness, fold);
    assert!(
        shown(&harness).tree.kids("beta/inner").is_some(),
        "`beta/inner` is an opened node before the delete"
    );
    // `alpha` is opened as well, and stays: the rule drops the node the fresh listing lost, not the
    // rest of the tree.
    let fold = twisty_centre(&harness, "alpha", 1);
    click_at(&mut harness, fold);
    let alpha_before = listed_entries(&harness, "alpha");
    let dir = shown_dir(&harness);
    // The product's own verb, on the open folder's row.
    let at = node_rect(&harness, "beta").center();
    click_at(&mut harness, at);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .dispatch(PaneSlot::Left, zenman_ui::keymap::Command::Delete, &ctx);
    common::settle_until(&mut harness, "`beta` to leave the disk", |_| {
        !dir.join("beta").exists()
    });
    // Wait for the thing that DOES happen on its own — the root's re-list — and then ask the
    // question the re-list is supposed to answer. Nothing re-reads `beta`'s listing (there is
    // nothing left to read), so the only witness the rows can have is the root's own fresh page
    // dropping the opened nodes it no longer names.
    common::settle_until(
        &mut harness,
        "the root's re-list to lose the `beta` row",
        |h| !shown(h).entries.entries.iter().any(|e| e.name == "beta"),
    );
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        !has_row(tab, "beta/b1.txt"),
        "`beta` is off the disk and off the page, so the node that was open under it is not a row \
         any more — and its children are not rows either: {:?}",
        tab.tree
            .shared()
            .rows
            .iter()
            .map(|r| (r.depth, r.key.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        tab.tree.kids("beta").is_none(),
        "`beta` is not an opened node of a folder the page lost"
    );
    assert!(
        tab.tree.kids("beta/inner").is_none(),
        "and its subtree went with it: {:?}",
        tab.tree.shared().kids.keys().collect::<Vec<_>>()
    );
    assert!(
        tab.row_by_key("beta/b1.txt").is_none(),
        "the deep key stops naming a row"
    );
    assert_eq!(
        label_count(&harness, "b1.txt"),
        0,
        "no widget-tree row is painted for the file whose parent is gone"
    );
    assert_eq!(
        label_count(&harness, "b2.txt"),
        0,
        "…nor for its grandchild"
    );
    // The rest of the tab is untouched: the node the fresh listing DOES name keeps its listing, the
    // same `Arc` and all, and the rows that are still true are still there.
    assert!(
        tab.tree.kids("alpha").is_some(),
        "`alpha` is still an opened node"
    );
    assert!(
        std::sync::Arc::ptr_eq(
            &alpha_before,
            &tab.tree.kids("alpha").expect("alpha is open").entries
        ),
        "and it was not re-read for a change it has no row of"
    );
    let keys: Vec<&str> = tab
        .tree
        .shared()
        .rows
        .iter()
        .map(|r| r.key.as_str())
        .collect();
    assert!(
        keys.contains(&"alpha") && keys.contains(&"top.txt"),
        "the rows the page still names are still painted: {keys:?}"
    );
    assert!(
        !keys.iter().any(|k| k.starts_with("beta")),
        "and nothing spelled for the folder that left: {keys:?}"
    );
}

/// A single-pane shell on a folder whose two branches share a **name**, which is the shape the
/// history buttons punish: `/back-root/a/b/` and `/back-root/b/` are different folders, and a key
/// spelled `b` means whichever one the tab is standing in.
fn back_harness(tag: &str) -> Harness<'static, ZenApp> {
    let session = common::session(tag);
    let root = fixture_dir(tag).join("back-root");
    std::fs::create_dir_all(root.join("a").join("b")).expect("the deep folder");
    std::fs::create_dir_all(root.join("b")).expect("the root's own `b`");
    std::fs::write(
        root.join("a").join("b").join("deep-in-a.txt"),
        vec![b'd'; 100],
    )
    .expect("a file in the deep `b`");
    std::fs::write(root.join("b").join("shallow.txt"), b"shallow\n")
        .expect("a file in the root's `b`");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    app.open_tab(PaneSlot::Left, fixture_path(&root));
    build(app)
}

#[test]
fn back_returns_the_folder_and_not_its_tree() {
    // B3. `Tab::navigate_to` resets the tree, and the history buttons do not go through it: the
    // Back/Forward arm of `run_command` assigns `tab.path` and calls `list()` itself. So Back used
    // to bring the previous folder's `kids` along — keys spelled against the root the tab had just
    // left — and any row they name is painted under the new root's same-named folder.
    //
    // The fixture is deliberately the hard case. §15 step 5's *root* rule (B2, and the reason this
    // is not simply caught by the re-list) can only drop a key the fresh page proves is gone; here
    // the new root really does have a `b`, so a stale `b` survives it wearing the right name and
    // the wrong children. `row_abs("b/deep-in-a.txt")` then names `/back-root/b/deep-in-a.txt`,
    // which exists nowhere.
    let mut harness = back_harness("back-reset");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    // Down into `a` through the tree's own door (a deep row's Enter): the history is root → a.
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::OpenKey { key: "a".into() });
    settle(&mut harness);
    // …where the one folder is `b`, and open it. Its key is `b` — spelled for `/back-root/a/b`.
    let fold = twisty_centre(&harness, "b", 1);
    click_at(&mut harness, fold);
    assert!(
        shown(&harness).tree.kids("b").is_some(),
        "`b` is an opened node of the `a` tab"
    );
    // …and Back, through the command the breadcrumb's history button raises.
    harness
        .state_mut()
        .run_command(PaneSlot::Left, PaneCommand::Back);
    settle(&mut harness);
    let tab = shown(&harness);
    assert!(
        tab.path.to_string().ends_with("/back-root"),
        "Back moved the tab: {}",
        tab.path
    );
    assert!(
        tab.tree.shared().kids.is_empty(),
        "a new root is a new tree (§12): the opened nodes go with the folder they were spelled for, \
         not into it: {:?}",
        tab.tree.shared().kids.keys().collect::<Vec<_>>()
    );
    assert!(
        tab.row_by_key("b/deep-in-a.txt").is_none(),
        "the old key names nothing in the new coordinates"
    );
    assert_eq!(
        label_count(&harness, "deep-in-a.txt"),
        0,
        "and no row of the folder the tab left is painted in the one it arrived at: {:?}",
        painted_rows(tab)
    );
    // The new root's own rows are the point of the reset, not a casualty of it.
    let names: Vec<String> = tab.entries.entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(
        names,
        vec!["a".to_string(), "b".to_string()],
        "the tab lists the folder it came back to"
    );
}

#[test]
fn a_change_under_a_background_size_tree_tab_still_gets_its_row_back() {
    // B4. `take_tree_stale` empties the queue for the whole app, and the pass then asked the
    // **shown** tab of each pane — so a Size Tree tab sitting behind another tab in its pane never
    // got to answer for a directory it shows as an open node, and the drained path was gone. The
    // rows kept a file the engine had already deleted, which is §2's forbidden state with a tab
    // switch as the only way out.
    let session = common::session("bg-stale");
    let dir = common::nested_tree("bg-stale");
    let mut app = ZenApp::new(session, Vec::new());
    app.set_layout(panes_for(LayoutMode::Single));
    // Tab 0: the Size Tree, with `beta` open — made while it is the shown tab, the way a user
    // would. Tab 1: an ordinary tab on the same folder, shown on top of it.
    let tree_tab = app.open_tab(PaneSlot::Left, fixture_path(&dir));
    let mut harness = build(app);
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    unfold_beta(&mut harness);
    let beta_before = listed_entries(&harness, "beta");
    harness
        .state_mut()
        .open_tab(PaneSlot::Left, fixture_path(&dir));
    settle(&mut harness);
    assert_ne!(
        shown(&harness).flat,
        FlatMode::SizeTree,
        "the SHOWN tab is the plain one: the tree is the background tab the pass used to skip"
    );
    let tree = harness
        .state()
        .model
        .tab_at((PaneSlot::Left, 0))
        .expect("the tree tab is tab 0");
    assert_eq!(
        tree.flat,
        FlatMode::SizeTree,
        "…and the background tab is the tree"
    );
    assert!(
        tree.tree.kids("beta").is_some(),
        "…with `beta` open, which is the node the delete lands in"
    );
    // The engine's own delete, inside the background tab's open node, while that tab is not shown.
    let victim = abs(&dir.join("beta").join("b1.txt"));
    let origin = harness.state().session.next_origin();
    harness
        .state_mut()
        .session
        .delete(&DeleteReq::permanent(vec![victim]), origin)
        .expect("the delete is accepted");
    common::settle_until(&mut harness, "the delete to reach the disk", |_| {
        !dir.join("beta").join("b1.txt").exists()
    });
    // The re-read, or its absence: the pass drains the queue whether or not any tab claimed it,
    // so the evidence is the node's listing and not the queue. Before the fix the background tab
    // is never asked and `beta` keeps the row the disk lost, forever.
    common::settle_until(
        &mut harness,
        "the BACKGROUND tab's open node to be re-read",
        |h| {
            h.state()
                .model
                .tab_at((PaneSlot::Left, 0))
                .and_then(|t| t.tree.kids("beta"))
                .is_some_and(|kids| !kids.entries.iter().any(|e| e.name == "b1.txt"))
        },
    );
    let tab = harness
        .state()
        .model
        .tab_at((PaneSlot::Left, 0))
        .expect("tab 0");
    assert!(
        !std::sync::Arc::ptr_eq(&beta_before, &tab.tree.kids("beta").expect("beta").entries),
        "the listing was replaced, not merely re-read into the same `Arc`"
    );
    assert!(
        harness.state().model.tree_stale.is_empty(),
        "and the queue is drained by the pass that used it, not left to grow"
    );
    // Show the tab: the row it would have painted is gone from the order and from the pane.
    harness.state_mut().run_command(
        PaneSlot::Left,
        PaneCommand::SelectTab {
            id: tree_tab,
            kind: TabSelKind::Replace,
        },
    );
    settle(&mut harness);
    let tab = shown(&harness);
    assert_eq!(tab.flat, FlatMode::SizeTree, "the tree tab is on screen");
    assert!(
        !has_row(tab, "beta/b1.txt"),
        "the row left with the file, without a fold and a refold to force it"
    );
    assert_eq!(label_count(&harness, "b1.txt"), 0);
    assert!(tab.row_by_key("beta/b1.txt").is_none());
    // Leave the fixture as the next run of this tag expects it.
    let _ = std::fs::write(dir.join("beta").join("b1.txt"), b"b1\n");
}

#[test]
fn a_press_in_an_unpainted_twisty_slot_selects_its_row() {
    // F3. The painter asks `has_children` before it draws a triangle; the hit test asked only the
    // rect. For every row with no triangle — a file, or a folder listed and found empty — the
    // `tree_twisty_width` px at its indent were therefore *painted nothing* and *read as a fold*:
    // a press there returned `NodeToggle` for a node that cannot toggle, and selected nothing.
    let mut harness = tree_harness("twisty-dead");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    let tab = shown(&harness);
    let row = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.key == "top.txt")
        .expect("top.txt is a row");
    assert!(
        !row.has_children,
        "`top.txt` is a file: the painter draws no triangle there"
    );
    // The exact centre of the rect the painter leaves empty — the painter's own geometry, not a
    // guess beside it.
    let at = twisty_centre(&harness, "top.txt", 1);
    click_at(&mut harness, at);
    assert!(
        shown(&harness).sel.contains("top.txt"),
        "a press in an unpainted triangle slot belongs to the row: {:?}",
        shown(&harness).sel.keys()
    );
    // And the fold still folds: the gate is `has_children`, not "never".
    let fold = twisty_centre(&harness, "beta", 1);
    click_at(&mut harness, fold);
    assert!(
        shown(&harness).tree.kids("beta").is_some(),
        "a row that DOES have a triangle still answers its triangle"
    );
}

#[test]
fn the_tree_size_cell_prints_the_file_count_the_entry_carries() {
    // F9, and `size-cache` §19 rev-2.2's item 2: `files_count` is the ONLY thing `tree_size_cell`
    // reads from its entry, and every case in this file handed the function `None` — so neither
    // the count itself nor the `bytes: None, files: Some(_)` arm (the count from the engine's page,
    // the bytes from `Tab::sizes`, resolved at two different moments) was pinned here at all.
    let mut harness = tree_harness("count-cell");
    choose_flat(&mut harness, "Size Tree");
    wait_for_walk(&mut harness);
    let alpha = {
        let tab = shown(&harness);
        let entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "alpha")
            .expect("alpha is a row of the nested listing");
        tab.row_abs(entry).expect("a host row has an absolute path")
    };
    let measured = FileSizes {
        bytes: 13_314_398_618,
        files: None,
    };
    {
        let tab = shown_mut(&mut harness);
        tab.sizes.insert(alpha.clone(), measured);
        // Take `beta`'s number away: the row that has no bytes is the arm under test.
        tab.sizes
            .retain(|path, _| path == &alpha || Some(path) == tab.path.host_abs().as_ref());
        tab.note_sizes_changed();
    }
    settle(&mut harness);
    let tab = shown(&harness);
    // A page entry with a count on it, which is what the engine fills from the same cache.
    let counted = {
        let mut entry = tab
            .entries
            .entries
            .iter()
            .find(|e| e.name == "alpha")
            .expect("alpha is still a page row")
            .clone();
        entry.files_count = Some(318);
        entry
    };
    let row = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.key == "alpha")
        .expect("alpha is a row");
    assert_eq!(
        row.bytes,
        Some(measured.bytes),
        "the bytes came from the map"
    );
    assert_eq!(
        entry_row::tree_size_cell(row, Some(&counted)),
        "13.3 GB (318 files)",
        "the count is the entry's to give, and the cell prints it"
    );
    assert_eq!(
        entry_row::tree_size_cell(row, Some(&counted)),
        entry_row::size_cell(
            &counted,
            Some(FileSizes {
                bytes: measured.bytes,
                files: Some(318),
            })
        ),
        "and the listing's own cell says the same words for the same pair"
    );
    // §19 rev-2.2's arm: count known, bytes unknown. Honest ("count known, bytes unknown"), and
    // the change this pins is the one that would make it read `0 B (318 files)`.
    let unmeasured = tab
        .tree
        .shared()
        .rows
        .iter()
        .find(|row| row.key == "beta")
        .expect("beta is a row");
    assert_eq!(unmeasured.bytes, None, "its number was taken away");
    let mut counted_beta = page_entry(tab, "beta").expect("beta is a page row");
    counted_beta.files_count = Some(318);
    assert_eq!(
        entry_row::tree_size_cell(unmeasured, Some(&counted_beta)),
        "-- (318 files)",
        "`-- (n files)` and not `0 B (n files)`"
    );
    assert_eq!(
        entry_row::tree_size_cell(unmeasured, None),
        "--",
        "…and a count nobody has is still a bare `--`"
    );
}

/// The page's entry for a name, cloned so a test can put a `files_count` on it — the field the
/// engine fills from the same cache the walk writes, and the only thing the size cell reads from
/// an entry.
fn page_entry(tab: &Tab, name: &str) -> Option<FileEntry> {
    tab.entries
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .cloned()
}

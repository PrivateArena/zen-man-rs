//! One directory row, in list and grid form (plan §5.8 `entry_row.rs` row).
//!
//! The row is a *paint*, not a widget: [`virtual_list`](super::virtual_list) owns the rect and the
//! interaction, this module owns the pixels inside it. That is what lets the list, the grid and
//! (step 11) the search results share one row drawing.
//!
//! # The `(undefined files)` bug, and what replaced it
//!
//! Go's size cell read
//!
//! ```javascript
//! if (entry.size > 0 || (entry.files_count !== undefined && entry.files_count > 0)) {
//!     sizeStr = formatSize(entry.size) + ` (${entry.files_count} file${…})`;
//! }
//! ```
//!
//! (`frontend/js/file-list.js:159-165`). `files_count` is `omitempty` on the wire
//! (`api/dir.go:250-257`), so an un-warmed directory row had `size > 0` — the directory's own
//! `st_size`, 40 bytes on tmpfs — and `files_count === undefined`, and the cell said **`40 B
//! (undefined files)`**. The port fixes it in two places: the DTO keeps `Option<u64>` and always
//! serialises it (see the module docs of `zenman_core::entry`), and [`size_cell`] renders `--` for
//! an unknown count and never the word `undefined`.
//!
//! A directory's byte total is never its `st_size` either: that is the inode/table size, which is
//! the number Go printed. It comes from the `dir_size` walk, cached in `DirService` and pushed as
//! `EngineEvent::DirSizeReady` (decision D11) — hence [`SizeLookup`].

use egui::{Align, Align2, Color32, Pos2, Rect, Ui};

use zenman_core::entry::FileEntry;
use zenman_core::metrics::FileSizes;
use zenman_core::path::AbsPath;

use crate::icons;
use crate::state::TreeRow;
use crate::theme::Tokens;
use crate::widgets::disk_meter::format_size;
use crate::widgets::virtual_list::{RowColumns, RowHit};

/// How a row paints. `Cut` is the `opacity: .5` of `.cut-state` (`frontend/css/file-list.css:41-43`)
/// — a class Go shipped and never applied; here it is wired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionState {
    /// Ordinary row.
    Normal,
    /// In the selection: `rgba(88,101,242,0.15)` fill, accent hairline (`file-list.css:38-42`).
    Selected,
    /// In the clipboard as a *move*: half opacity.
    Cut,
    /// Both selected and cut.
    SelectedCut,
}

impl SelectionState {
    /// The state a selection of `selected`/`cut` produces.
    #[must_use]
    pub const fn of(selected: bool, cut: bool) -> Self {
        match (selected, cut) {
            (true, true) => Self::SelectedCut,
            (true, false) => Self::Selected,
            (false, true) => Self::Cut,
            (false, false) => Self::Normal,
        }
    }

    /// The row's fill (`--bg-hover` under the pointer, the accent tint when selected).
    #[must_use]
    pub const fn fill(self, hovered: bool) -> RowFill {
        match self {
            Self::Normal => RowFill::Hover(hovered),
            Self::Selected | Self::SelectedCut => RowFill::Selected,
            Self::Cut => RowFill::Hover(hovered),
        }
    }

    /// The row's bottom border: the CSS swaps the hairline to the accent tint when selected.
    #[must_use]
    pub const fn border(self, tokens: &Tokens) -> Color32 {
        match self {
            Self::Selected | Self::SelectedCut => tokens.selected_row_border,
            Self::Normal | Self::Cut => tokens.border,
        }
    }

    /// The label colour: `--text-active` when selected, `--text-main` otherwise, dimmed by half
    /// when cut (the `opacity: .5` the dead CSS class describes).
    #[must_use]
    pub fn text(self, tokens: &Tokens) -> Color32 {
        let base = match self {
            Self::Selected | Self::SelectedCut => tokens.text_active,
            Self::Normal | Self::Cut => tokens.text_main,
        };
        match self {
            Self::Cut | Self::SelectedCut => tokens.dimmed(base),
            _ => base,
        }
    }

    /// The row's glyph colour — the whole row dims, not just its name. CSS's `opacity` covered the
    /// icon too (`file-list.css:41-43`), so the class's own tint ([`icon_tint`]) goes through the
    /// same [`Tokens::dimmed`] mix the label does.
    #[must_use]
    pub fn icon(self, entry: &FileEntry, tokens: &Tokens) -> Color32 {
        let base = icon_tint(entry, tokens);
        match self {
            Self::Cut | Self::SelectedCut => tokens.dimmed(base),
            _ => base,
        }
    }

    /// The muted cell colour (the size, the date, a flat row's rel path): `--text-muted`, dimmed on a
    /// cut row exactly as [`Self::text`] dims the name. The list row's three right-hand cells used to
    /// read `tokens.text_muted` straight, which left a cut row's size and date at full strength.
    #[must_use]
    pub fn muted(self, tokens: &Tokens) -> Color32 {
        match self {
            Self::Cut | Self::SelectedCut => tokens.dimmed(tokens.text_muted),
            _ => tokens.text_muted,
        }
    }

    /// `true` when the row is part of the selection.
    #[must_use]
    pub const fn is_selected(self) -> bool {
        matches!(self, Self::Selected | Self::SelectedCut)
    }
}

/// Which fill a row asks for, kept as an enum so the *colour* literals stay in `theme.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowFill {
    /// Nothing, unless the pointer is over the row.
    Hover(bool),
    /// The accent selection tint.
    Selected,
}

/// The size answers the rows paint from (plan row: `SizeLookup … backed by
/// `Session::dir_sizes`; rows repaint on `EngineEvent::DirSizeReady`).
///
/// A lookup rather than a map so the widget crate never learns where the answers came from. Since
/// design §10.2 the closure behind it is a read of [`crate::state::Tab::sizes`] — the tab's own
/// page map, refreshed once per landing by the shell — and not an engine call per row per frame.
/// The second closure reads [`crate::state::Tab::sizes_partial`] beside it, so a `F_PARTIAL`
/// total reads as one in the plain list too, not only in the Size Tree (§10's `~`).
#[derive(Clone, Copy)]
pub struct SizeLookup<'a>(
    pub &'a dyn Fn(&AbsPath) -> Option<FileSizes>,
    pub &'a dyn Fn(&AbsPath) -> bool,
);

impl SizeLookup<'_> {
    /// The size of one path, `None` when the walk has not run — the `--` case.
    #[must_use]
    pub fn get(&self, path: &AbsPath) -> Option<FileSizes> {
        (self.0)(path)
    }

    /// `true` when this path's cached total is a lower bound (`F_PARTIAL`) — the `~` case.
    #[must_use]
    pub fn partial(&self, path: &AbsPath) -> bool {
        (self.1)(path)
    }

    /// A lookup that knows nothing: every directory row renders `--`.
    pub const UNKNOWN: SizeLookup<'static> = SizeLookup(&|_| None, &|_| false);
}

/// The placeholder a size cell shows when nobody has read a size: the `--` of [`size_cell`]'s unknown
/// cases, and the same two characters the status bar's popup prints for a directory it has not walked
/// (plan §2.4: an unreadable size is not a size of zero, and it is not nothing to say either).
pub const UNKNOWN_SIZE: &str = "--";

/// The marker in front of a size that is a **lower bound** — a partial walk's total, which is the
/// bytes it saw and not the bytes there are. The properties card's wording for the same fact
/// (`dialogs/properties.rs`), and ASCII `~` rather than `≈` because the installed stack is guarded
/// glyph by glyph (`theme::fonts::tests`) and this character is already in it.
pub const PARTIAL_SIZE: &str = "~";

/// The one formatter behind every size cell in the crate: [`size_cell`]'s, the tree row's
/// ([`tree_size_cell`] for the caller's numbers) and the status bar's, so the three can never
/// disagree about what "bytes known, count unknown" reads as.
///
/// * a file: its byte count, formatted — and `--` when nobody read one;
/// * a directory whose walk finished: `"<bytes> (<n> files)"`, Go's wording with a count that is
///   always a number;
/// * a directory whose walk finished but whose count is unknown: `"<bytes> (-- files)"`;
/// * a directory nobody has walked: `--` — never `0 files`, never `undefined`.
///
/// `bytes` is `None` for "no number", never for "zero": §2's rule that a painted number is a
/// believed number, and `Some(0)` is a claim about the disk.
#[must_use]
pub fn size_text(is_dir: bool, bytes: Option<u64>, files: Option<u64>) -> String {
    if !is_dir {
        return bytes.map_or_else(|| UNKNOWN_SIZE.to_string(), format_size);
    }
    match (bytes, files) {
        (Some(bytes), Some(files)) => {
            format!("{} ({} file{})", format_size(bytes), files, plural(files))
        }
        (Some(bytes), None) => format!("{} (-- files)", format_size(bytes)),
        (None, Some(files)) => format!("-- ({} file{})", files, plural(files)),
        (None, None) => UNKNOWN_SIZE.to_string(),
    }
}

/// The size cell's text — see the module docs for the bug this is the fix of.
///
/// A file's `st_size` (a `0` is a fact, plan F20's degraded row — and so, by the same rule the
/// Size Tree's [`crate::panels::size_tree::row_size`] follows, is a **negative** one: the wire's
/// "no size" clamps to a zero-byte file here and everywhere else in this workspace, never to
/// `--`), a directory's cached total and count from [`SizeLookup`], and `--` for the half nobody
/// measured. The rendering itself is [`size_text`], shared with the size tree's rows so the two
/// modes cannot diverge.
#[must_use]
pub fn size_cell(entry: &FileEntry, sizes: Option<FileSizes>) -> String {
    size_cell_marked(entry, sizes, false)
}

/// [`size_cell`], with the Size Tree's lower-bound rule (§10): a `partial` total gets
/// [`PARTIAL_SIZE`] in front of the whole cell, and the marker only rides along when there is a
/// number to qualify — `~`-prefixed `--` would be a claim about a number that does not exist.
#[must_use]
pub fn size_cell_marked(entry: &FileEntry, sizes: Option<FileSizes>, partial: bool) -> String {
    let text = size_cell_text(entry, sizes);
    if partial && sizes.is_some() {
        format!("{PARTIAL_SIZE}{text}")
    } else {
        text
    }
}

fn size_cell_text(entry: &FileEntry, sizes: Option<FileSizes>) -> String {
    if !entry.is_dir {
        let bytes = u64::try_from(entry.size.max(0)).unwrap_or(u64::MAX);
        return size_text(false, Some(bytes), None);
    }
    // The count's two sources, in the order that believes the walk first: the cache's, then the
    // page's (`entry.files_count`, filled from the same cache when the page was materialised).
    size_text(
        true,
        sizes.map(|s| s.bytes),
        sizes.and_then(|s| s.files).or(entry.files_count),
    )
}

/// The size cell of a Size Tree row: the same [`size_text`] rules, over the numbers the row
/// carries (§7's "a row is data, not a question" — the painter never touches [`Tab::sizes`]).
///
/// The file count is the *entry's*, when the row has an entry: `TreeRow` carries bytes and not a
/// count (Step 1's shape), and `FileEntry::files_count` is the engine's cached recursive count for
/// a directory (`size-cache` §10.1), which is the same number the plain list shows. The synthetic
/// root row has no entry, so it reads `"<total> (-- files)"` — honest, and the one cell the mode
/// cannot do better on until the count rides the row.
///
/// A `partial` total gets [`PARTIAL_SIZE`] in front of the whole cell: a lower bound must not read as
/// an exact one, and `~`-prefixed `--` would be a claim about a number that does not exist, so the
/// marker only rides along when there is a number to qualify.
#[must_use]
pub fn tree_size_cell(row: &TreeRow, entry: Option<&FileEntry>) -> String {
    let files = entry.filter(|e| e.is_dir).and_then(|e| e.files_count);
    let text = size_text(row.is_dir, row.bytes, files);
    if row.partial && row.bytes.is_some() {
        format!("{PARTIAL_SIZE}{text}")
    } else {
        text
    }
}

/// The English plural `s` after a numeric count.
fn plural(count: u64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The date cell: Go's `formatDate` (`frontend/js/utils.js:9-18`) — short month, day, year,
/// `HH:MM` — and `--` for the mtime Go's zero `time.Time` produced (plan F20).
#[must_use]
pub fn date_cell(entry: &FileEntry) -> String {
    let Some(mtime) = entry.mtime_secs() else {
        return "--".to_string();
    };
    if zenman_core::metrics::is_go_zero_time(mtime) {
        return "--".to_string();
    }
    format_mtime(mtime)
}

/// `YYYY MMM D, HH:MM` (plan §5.8's `format_mtime`), in UTC — the one place the port formats a
/// date, which is why the list and the search manager can never disagree (Go had one function too,
/// and no other).
#[must_use]
pub fn format_mtime(secs: i64) -> String {
    zenman_core::metrics::format_mtime(Some(secs))
}

/// The mode cell — the `fs.FileMode.String()` text, typed back through
/// [`ModeKind`](zenman_core::mode::ModeKind) so an unreadable row says `unknown` rather than the
/// empty string the index endpoint emitted (`docs/contracts.md` §2.4).
#[must_use]
pub fn mode_cell(entry: &FileEntry) -> String {
    entry.mode_kind().to_string()
}

/// The four column rects of a list row, given the row rect and the flex ratios.
#[must_use]
pub fn column_rects(rect: Rect, columns: &RowColumns, tokens: &Tokens) -> [Rect; 4] {
    let pad = tokens.row_pad_x;
    let inner = Rect::from_min_size(
        rect.min + egui::vec2(pad, 0.0),
        egui::vec2((rect.width() - pad * 2.0).max(0.0), rect.height()),
    );
    let widths = columns.widths(inner.width());
    let mut x = inner.min.x;
    let mut out = [Rect::NOTHING; 4];
    for (slot, width) in out.iter_mut().zip(widths) {
        *slot = Rect::from_min_size(
            egui::pos2(x, inner.min.y),
            egui::vec2(width.max(0.0), inner.height()),
        );
        x += width;
    }
    out
}

/// The name cell's two boxes: the row's icon square and the text box the name is painted in.
///
/// The split is the design's: the icon and the label share one flex cell with the gap between them
/// (`file-list.css:20-22`), so the label starts one icon-width and one gap from the cell's left
/// edge. [`paint_cells`] and [`rename_rects`] both come through here — that is the whole point:
/// the in-cell editor has to put its caret on the pixel this function's glyph started on.
///
/// `indent_in_name` is how far right of the cell's own edge the glyph box starts: `0.0` for every
/// list row, [`tree_name_offset`] for a Size Tree row, whose indent is measured inside this cell
/// (§10's "indent grows inside the name cell").
fn name_cells(name: Rect, indent_in_name: f32, tokens: &Tokens) -> (Rect, Rect) {
    let side = tokens.row_icon_size;
    let x = name.min.x + indent_in_name;
    let icon = Rect::from_min_size(
        egui::pos2(x, name.center().y - side / 2.0),
        egui::vec2(side, side),
    );
    let text_x = icon.max.x + tokens.row_icon_gap;
    let text = Rect::from_min_size(
        egui::pos2(text_x, name.min.y),
        egui::vec2((name.max.x - text_x).max(0.0), name.height()),
    );
    (icon, text)
}

/// The breathing room the rename frame leaves between its stroke and the glyph it wraps, in px.
///
/// The frame hugs the text, so the gap must be small enough that the box still reads as *this name,
/// being edited* and large enough that the stroke never touches a letter. It is the frame's own
/// inset, not one of the design's measurements, so there is no token for it.
const RENAME_FRAME_INSET: f32 = 2.0;

/// Where the in-cell rename editor goes in one list row ([`rename_rects`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenameCells {
    /// The rect the accent stroke is painted on. It starts to the right of the icon, so the icon of
    /// the row being renamed stays visible the whole time.
    pub frame: Rect,
    /// The rect to hand the `TextEdit` — with [`egui::Frame::NONE`] (no inset, no background over
    /// the row's selection fill) and [`egui::Align2::LEFT_CENTER`] — whose first glyph then lands on
    /// the pixel the static name's first glyph occupied.
    pub edit: Rect,
}

/// The geometry of the in-cell rename editor over one list row.
///
/// The editor *replaces* the name text, so it has to be the name text: [`RenameCells::edit`] is
/// exactly the rect [`paint_list_row`] paints the name into, and [`RenameCells::frame`] is that
/// box's line height — the row's icon square is the design's measure of one line
/// (`file-list.css:110-112`) — plus [`RENAME_FRAME_INSET`], with the icon left outside.
///
/// `indent_in_name` is the row's own name-cell indent — `0.0` for every list row,
/// [`tree_name_offset`] for a Size Tree row (§10's "indent grows inside the name cell"): the field
/// must land **on** the name, not under the indent, and it reaches there through the same
/// [`name_cells`] walk the painter uses, so the two cannot drift.
///
/// The vertical claim is not arithmetic on font metrics but a shared construction: egui centres a
/// `LEFT_CENTER` text edit's galley in the rect it is given (the atom block in the frame's inner
/// rect, the galley in the block — centring twice is centring once), and [`paint_text`] centres the
/// static galley in the same rect. Same font, same rect, same baseline.
pub fn rename_rects(
    row: Rect,
    columns: &RowColumns,
    indent_in_name: f32,
    tokens: &Tokens,
) -> RenameCells {
    let (_, text) = name_cells(
        column_rects(row, columns, tokens)[0],
        indent_in_name,
        tokens,
    );
    let height = tokens.row_icon_size + 2.0 * RENAME_FRAME_INSET;
    let frame = Rect::from_min_max(
        egui::pos2(
            text.min.x - RENAME_FRAME_INSET,
            text.center().y - height / 2.0,
        ),
        egui::pos2(text.max.x, text.center().y + height / 2.0),
    );
    RenameCells { frame, edit: text }
}

/// One row's content: the wire entry, its absolute path when it has one (the size key), and how
/// it should paint.
#[derive(Clone, Copy, Debug)]
pub struct RowSpec<'a> {
    /// The wire row.
    pub entry: &'a FileEntry,
    /// Its absolute path, `None` for an archive member (whose size nobody has walked).
    pub path: Option<&'a AbsPath>,
    /// Selection/cut state.
    pub sel: SelectionState,
    /// `true` while the in-cell rename editor owns the name cell. The icon and the other cells still
    /// paint; the *name* does not, because the editor draws it over this very rect
    /// ([`rename_rects`]) and a second copy behind it would read as the old name bleeding through
    /// every keystroke.
    pub renaming: bool,
    /// The **target text** of a symlink row: the absolute target's display string, painted muted after the name as `name > target` and ellipsised to the rest of the name cell.
    ///
    /// `None` for every row that is not a list row of a link whose target resolved — the pane fills it from [`Tab::link_targets`](crate::state::Tab::link_targets), and the grid and the archive members never do.
    pub link_target: Option<&'a str>,
}

/// Paint one list row into `hit.rect`.
///
/// `path` is the entry's absolute path when it has one (an archive member does not), and is the
/// [`SizeLookup`] key. The four cells are the CSS flex columns: icon + name, the flat-mode rel path
/// (zero width in the plain list, so it vanishes exactly as `display:none` did), size and date —
/// the last two right-aligned and muted (`file-list.css:57-62`).
///
/// The signature and the pixels are the extraction's contract: [`paint_cells`] draws, and the Size
/// Tree row goes through the same walk, so the two modes cannot drift (`tests/snapshots.rs`'s
/// `02-file-list.png` and `tests/file_pane.rs`'s grouped walk are the guards).
pub fn paint_list_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    row: RowSpec<'_>,
    columns: &RowColumns,
    sizes: &SizeLookup<'_>,
    tokens: &Tokens,
) {
    let RowSpec {
        entry,
        path,
        sel,
        renaming,
        link_target,
    } = row;
    let rect = hit.rect;
    let [name, rel, size, date] = column_rects(rect, columns, tokens);
    let (icon, name_text) = name_cells(name, 0.0, tokens);
    let size_text = size_cell_marked(
        entry,
        path.and_then(|p| sizes.get(p)),
        path.is_some_and(|p| sizes.partial(p)),
    );
    let date_text = date_cell(entry);
    paint_cells(
        ui,
        hit,
        &Cells {
            rect,
            icon,
            name: name_text,
            rel,
            size,
            date,
        },
        &RowText {
            icon: Some(icons::icon_for(entry)),
            icon_colour: sel.icon(entry, tokens),
            name: &entry.name,
            rel: &entry.rel_path,
            size: size_text,
            date: date_text,
            sel,
            renaming,
            link_target,
            share: 0.0,
        },
        tokens,
    );
}

/// The four cells of one row, laid out by the mode that owns the geometry and drawn by
/// [`paint_cells`]: the list row indents by nothing, the tree row indents inside the name cell.
#[derive(Clone, Copy, Debug)]
struct Cells {
    /// The row's own rect: the background, the hover fill, the hairline.
    rect: Rect,
    /// The name cell's icon box.
    icon: Rect,
    /// The box the name is painted in.
    name: Rect,
    /// The rel-path cell — zero width in the plain list *and* in the tree, where the indentation is
    /// what the column said (§10).
    rel: Rect,
    /// The size cell, which is also the share bar's track (§10).
    size: Rect,
    /// The date cell.
    date: Rect,
}

/// One row's text and state, resolved by whoever owns the numbers: the list row asks the entry and
/// the [`SizeLookup`], the tree row reads its cached [`TreeRow`] (§7's "a row is data, not a
/// question", and the reason the two cannot print different numbers for one file).
struct RowText<'a> {
    /// The glyph for the icon box, `None` for a row that paints none.
    icon: Option<&'a str>,
    /// …and its colour, dimmed for a cut row by whoever resolved it ([`SelectionState::icon']).
    icon_colour: Color32,
    name: &'a str,
    rel: &'a str,
    size: String,
    date: String,
    sel: SelectionState,
    renaming: bool,
    /// The symlink target text (`RowSpec::link_target`), `None` for every row that does not paint one — which is every tree row: the target is a list-row affordance.
    link_target: Option<&'a str>,
    /// The share bar behind the size text, as a fraction of the cell: `0.0` paints none — every
    /// list row, and every tree row with no number (§2's rule that an unmeasured row shows no bar).
    share: f32,
}

/// The cell walk one list row and one size-tree row share: background, glyph, name, rel path, size,
/// date — in that order, which *is* the paint order, and therefore the snapshot.
fn paint_cells(ui: &mut Ui, hit: &RowHit<'_>, cells: &Cells, row: &RowText<'_>, tokens: &Tokens) {
    paint_row_background(ui, cells.rect, row.sel, hit.response.hovered(), tokens);
    paint_share_bar(ui, cells.size, row.share, tokens);
    if let Some(icon) = row.icon {
        icons::paint(ui, cells.icon, icon, tokens.row_icon_size, row.icon_colour);
    }
    // The icon of a row that is being renamed keeps painting: the editor's frame is laid out to
    // start right of it, so there is nothing to hide (`rename_rects`).
    if !row.renaming {
        cell(
            ui,
            cells.name,
            row.name,
            row.sel.text(tokens),
            Align::LEFT,
            tokens,
        );
        if let Some(target) = row.link_target {
            paint_link_target(
                ui,
                cells.name,
                row.name,
                target,
                row.sel.muted(tokens),
                tokens,
            );
        }
    }
    if cells.rel.width() > 0.0 {
        cell(
            ui,
            cells.rel,
            row.rel,
            row.sel.muted(tokens),
            Align::LEFT,
            tokens,
        );
    }
    cell(
        ui,
        pad_left(cells.size, tokens.cell_padding),
        &row.size,
        row.sel.muted(tokens),
        Align::RIGHT,
        tokens,
    );
    cell(
        ui,
        pad_left(cells.date, tokens.cell_padding),
        &row.date,
        row.sel.muted(tokens),
        Align::RIGHT,
        tokens,
    );
}

/// How far a Size Tree row's glyph and name sit right of the name cell's own edge: `depth` indent
/// steps, plus the fold triangle's width — which is reserved whether or not this row has a triangle,
/// because a row whose siblings have one must not jitter (§10).
#[must_use]
pub fn tree_name_offset(depth: u32, tokens: &Tokens) -> f32 {
    depth as f32 * tokens.tree_indent + tokens.tree_twisty_width
}

/// The rect of one tree row's fold triangle: the `tokens.tree_twisty_width` points that sit
/// immediately left of the row's icon, at the row's own indent level.
///
/// Public because the *pane* needs it to decide what a click meant ([`crate::panels::file_pane`]
/// decodes the press position out of the row's own response rather than allocating a second rect —
/// "decoration that allocates a rect over an interactive one steals the click"), and because a test
/// that clicks a triangle must click the one the painter drew. It takes the **row** rect, not the
/// name cell's: the first column always starts at `row.min.x + row_pad_x`, so the triangle's x is
/// the same answer for any flex table, which is what lets the hit-test and the paint agree by
/// construction.
#[must_use]
pub fn twisty_rect(row: Rect, depth: u32, tokens: &Tokens) -> Rect {
    let left = row.min.x + tokens.row_pad_x + depth as f32 * tokens.tree_indent;
    Rect::from_min_max(
        Pos2::new(left, row.min.y),
        Pos2::new(left + tokens.tree_twisty_width, row.max.y),
    )
}

/// What [`paint_tree_row`] draws: the cached row, and the two things a `TreeRow` does not carry.
#[derive(Clone, Copy, Debug)]
pub struct TreeSpec<'a> {
    /// The row, borrowed out of the tab's cached order.
    pub row: &'a TreeRow,
    /// The entry behind the row, `None` for the synthetic root row (which has none, §6). It is here
    /// for the two cells a `TreeRow` cannot answer: a file's per-extension glyph and any row's
    /// mtime — both would otherwise read `"file"` and `--` for a listing whose entries the pane is
    /// holding anyway.
    pub entry: Option<&'a FileEntry>,
    /// Selection / cut state, as for a list row: a tree row is selectable through
    /// [`crate::panels::file_pane::RowOrder::key_at`], so it paints selected.
    pub sel: SelectionState,
    /// `true` when the pointer is on this row's fold triangle — the hover affordance (§10). The pane
    /// already measured the rect to decide what the click meant, so it says so rather than having
    /// the painter ask the input state a second time per row.
    pub twisty_hot: bool,
    /// `true` while the in-cell rename editor owns this row's name cell (Step 4's keyed rename): the
    /// same deal [`RowSpec::renaming`] is — the editor draws the name on [`rename_rects`]' rect with
    /// the same indent, so painting it here too would show the old name behind every keystroke.
    pub renaming: bool,
}

/// Paint one `… and N more items in <name>` row (§11): the indent of its parent's children, the
/// label in [`Tokens::text_muted`], and **nothing else** — no icon, no triangle, no bar, no size, no
/// date. It is a button shaped like a row: the row's own click fetches the node's next page, and the
/// only thing that makes it a *row* rather than a banner is that it sits where the missing children
/// would have sat.
///
/// Its background is the ordinary one (hover answers the pointer, which is how a control reads as a
/// control), and it is never painted selected because [`crate::panels::file_pane::RowOrder`] answers
/// no key for it.
pub fn paint_more_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    row: &TreeRow,
    columns: &RowColumns,
    tokens: &Tokens,
) {
    let rect = hit.rect;
    paint_row_background(
        ui,
        rect,
        SelectionState::Normal,
        hit.response.hovered(),
        tokens,
    );
    let [name, _rel, _size, _date] = column_rects(rect, columns, tokens);
    // The same offset a real child of this node would get, so the label lines up with its siblings.
    let (_icon, text) = name_cells(name, tree_name_offset(row.depth, tokens), tokens);
    cell(ui, text, &row.name, tokens.text_muted, Align::LEFT, tokens);
}

/// Paint one Size Tree row (`docs/size-tree-design.md` §10):
///
/// ```text
/// [◀─ depth × tree_indent ─▶][▶/▼][icon] name…………………… [ ▓▓▓▓▓░░░ 13.3 GB (318 files) ] [date]
///                            twisty        indent grows inside the name cell
/// ```
///
/// The background, name, size and date are [`paint_cells`]' — the same walk the list row uses, so
/// the two modes agree on padding, ellipsis and colour by construction. What is the tree's own: the
/// indent, the triangle, and the share bar behind the size text.
///
/// A `TreeRow::is_more` row (§11) is **not** drawn here: it has no entry, no triangle and no bar, so
/// it wants none of this function's cells. [`paint_more_row`] is that row's whole painter, and the
/// pane picks between the two on `TreeRow::is_more`.
pub fn paint_tree_row(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    row: TreeSpec<'_>,
    columns: &RowColumns,
    tokens: &Tokens,
) {
    let TreeSpec {
        row: node,
        entry,
        sel,
        twisty_hot,
        renaming,
    } = row;
    let rect = hit.rect;
    let [name, rel, size, date] = column_rects(rect, columns, tokens);
    let (icon, name_text) = name_cells(name, tree_name_offset(node.depth, tokens), tokens);
    // The bar is a *measured* row's share, and nothing else: an unmeasured node has `bytes == None`
    // and would otherwise paint a `share` left over from a number the tree no longer believes.
    let share = if node.bytes.is_some() {
        node.share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let size_text = tree_size_cell(node, entry);
    // The date is the entry's; the synthetic root row has none, and `--` is the same "nobody read
    // it" the size cell uses rather than a blank that looks like a rendering bug.
    let date_text = entry.map_or_else(|| UNKNOWN_SIZE.to_string(), date_cell);
    // The root row gets the same `"folder"` glyph and `warning` amber [`paint_group_header`] puts on
    // every group: the root row *is* a group header's equivalent (the pane's own folder, with the
    // subtree under it), and a row with no glyph next to a triangle reads as a missing icon rather
    // than as the folder itself.
    let glyph = entry.map_or(if node.is_dir { "folder" } else { "file" }, icons::icon_for);
    let icon_colour = entry.map_or_else(
        || {
            let base = if node.is_dir {
                tokens.warning
            } else {
                tokens.text_muted
            };
            match sel {
                SelectionState::Cut | SelectionState::SelectedCut => tokens.dimmed(base),
                _ => base,
            }
        },
        |e| sel.icon(e, tokens),
    );
    paint_cells(
        ui,
        hit,
        &Cells {
            rect,
            icon,
            name: name_text,
            rel,
            size,
            date,
        },
        &RowText {
            icon: Some(glyph),
            icon_colour,
            name: &node.name,
            // A tree row has no rel path: the indent is the answer the column used to give (§10).
            rel: "",
            size: size_text,
            date: date_text,
            sel,
            // Step 4's keyed rename: the editor is drawn over this row's own name rect, indent and
            // all (`rename_rects(_, _, tree_name_offset(..), _)`), so the static name stands down.
            renaming,
            // The target text is a list-row affordance: a tree row never paints one.
            link_target: None,
            share,
        },
        tokens,
    );
    paint_twisty(ui, rect, node, twisty_hot, tokens);
}

/// The fold triangle: the same `▶`/`▼` pair [`paint_group_header`] uses, in the same `accent`, at
/// the node's own indent level. A row with no children paints nothing but has already paid for the
/// space ([`tree_name_offset`]), so the glyphs of a folder's rows all start on one column.
///
/// The hover affordance is the *brighter* [`Tokens::text_main`] rather than a new token: it is the
/// palette's highest-contrast ink in **both** themes (white on the dark shell, near-black on the
/// light one), so the triangle answers the pointer without inventing a colour the guards would have
/// to keep honest in two palettes.
fn paint_twisty(ui: &mut Ui, rect: Rect, row: &TreeRow, hot: bool, tokens: &Tokens) {
    if !row.has_children || !ui.is_rect_visible(rect) {
        return;
    }
    let twisty = twisty_rect(rect, row.depth, tokens);
    ui.painter().text(
        twisty.center(),
        Align2::CENTER_CENTER,
        if row.folded { "▶" } else { "▼" },
        tokens.font(),
        if hot { tokens.text_main } else { tokens.accent },
    );
}

/// The share bar behind a size cell (§10): [`Tokens::tree_bar_bg`] across the whole cell, and
/// [`Tokens::tree_bar`] across `share` of its width, painted **before** the text so the number reads
/// on top of its own bar. `0.0` paints nothing at all.
fn paint_share_bar(ui: &mut Ui, cell: Rect, share: f32, tokens: &Tokens) {
    if share <= 0.0 || cell.width() <= 0.0 {
        return;
    }
    let filled = share.clamp(0.0, 1.0) * cell.width();
    ui.painter().rect_filled(cell, 0.0, tokens.tree_bar_bg);
    ui.painter().rect_filled(
        Rect::from_min_max(cell.min, Pos2::new(cell.min.x + filled, cell.max.y)),
        0.0,
        tokens.tree_bar,
    );
}

/// Paint one grid tile into `hit.rect` (`file-list.css:66-96`: a centred glyph over a
/// two-line-clamped label, `border-radius: 8px`, the same selection fill and border).
pub fn paint_grid_tile(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    entry: &FileEntry,
    sel: SelectionState,
    tokens: &Tokens,
) {
    let rect = hit.rect;
    if ui.is_rect_visible(rect) {
        let radius = egui::CornerRadius::same(tokens.corner_radius);
        match sel.fill(hit.response.hovered()) {
            RowFill::Hover(true) => {
                ui.painter().rect_filled(rect, radius, tokens.bg_hover);
            }
            RowFill::Selected => {
                ui.painter()
                    .rect_filled(rect, radius, tokens.selected_row_bg);
                ui.painter().rect_stroke(
                    rect,
                    radius,
                    egui::Stroke::new(1.0, tokens.selected_row_border),
                    egui::StrokeKind::Inside,
                );
            }
            RowFill::Hover(false) => {}
        }
    }
    let glyph_side = (rect.width() * tokens.grid_glyph_fraction)
        .min(rect.height() * tokens.grid_glyph_height_fraction);
    let label_height = rect.height() * tokens.grid_label_height_fraction;
    let icon_rect = Rect::from_min_size(
        egui::pos2(
            rect.center().x - glyph_side / 2.0,
            rect.center().y - glyph_side / 2.0 - label_height / 2.0,
        ),
        egui::vec2(glyph_side, glyph_side),
    );
    icons::paint(
        ui,
        icon_rect,
        icons::icon_for(entry),
        glyph_side,
        sel.icon(entry, tokens),
    );
    let label_rect = egui::Rect::from_min_size(
        egui::pos2(
            rect.min.x + tokens.cell_padding,
            icon_rect.max.y + tokens.grid_label_gap,
        ),
        egui::vec2(
            (rect.width() - 2.0 * tokens.cell_padding).max(0.0),
            label_height,
        ),
    );
    paint_text(
        ui,
        label_rect,
        &entry.name,
        tokens.grid_font_size,
        sel.text(tokens),
        Align::Center,
        tokens,
    );
}

/// The group header of a grouped flat listing (`file-list.css:228-262`): the `▶`/`▼` toggle, the
/// folder glyph, the group path and its item count.
pub fn paint_group_header(
    ui: &mut Ui,
    hit: &RowHit<'_>,
    label: &str,
    count: usize,
    collapsed: bool,
    tokens: &Tokens,
) {
    let rect = hit.rect;
    if !ui.is_rect_visible(rect) {
        return;
    }
    let fill = if hit.response.hovered() {
        tokens.bg_hover
    } else {
        tokens.group_header_bg
    };
    ui.painter().rect_filled(rect, 0.0, fill);
    let centre = rect.center().y;
    let arrow = if collapsed { "▶" } else { "▼" };
    let mut x = rect.min.x + tokens.cell_padding;
    ui.painter().text(
        egui::pos2(x + tokens.group_arrow_width / 2.0, centre),
        egui::Align2::CENTER_CENTER,
        arrow,
        tokens.font(),
        tokens.accent,
    );
    x += tokens.group_arrow_width;
    let icon_rect = Rect::from_min_size(
        egui::pos2(x, centre - tokens.row_icon_size / 2.0),
        egui::vec2(tokens.row_icon_size, tokens.row_icon_size),
    );
    icons::paint(
        ui,
        icon_rect,
        "folder",
        tokens.row_icon_size,
        tokens.warning,
    );
    x += tokens.row_icon_size + tokens.row_icon_gap;
    ui.painter().text(
        egui::pos2(x, centre),
        egui::Align2::LEFT_CENTER,
        label,
        tokens.font(),
        tokens.text_main,
    );
    ui.painter().text(
        egui::pos2(rect.max.x - tokens.cell_padding, centre),
        egui::Align2::RIGHT_CENTER,
        format!("{count} item{}", if count == 1 { "" } else { "s" }),
        tokens.font(),
        tokens.text_muted,
    );
}

/// The row background: the hover/selection fill and the bottom hairline.
fn paint_row_background(
    ui: &mut Ui,
    rect: Rect,
    sel: SelectionState,
    hovered: bool,
    tokens: &Tokens,
) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    match sel.fill(hovered) {
        RowFill::Hover(true) => {
            ui.painter().rect_filled(rect, 0.0, tokens.bg_hover);
        }
        RowFill::Selected => {
            ui.painter().rect_filled(rect, 0.0, tokens.selected_row_bg);
        }
        RowFill::Hover(false) => {}
    }
    ui.painter().hline(
        rect.x_range(),
        rect.max.y - 1.0,
        egui::Stroke::new(1.0, sel.border(tokens)),
    );
}

/// The glyph colour: `#f0b232` for a folder, `--text-muted` for a file (`file-list.css:110-112`,
/// `.icon-folder`/`.icon-file`), the accent for a link (Go used a third emoji, `🔗`).
#[must_use]
pub fn icon_tint(entry: &FileEntry, tokens: &Tokens) -> Color32 {
    if entry.is_symlink {
        tokens.accent
    } else if entry.is_dir {
        tokens.warning
    } else {
        tokens.text_muted
    }
}

/// A single-line, ellipsised cell of text — **paint-only** (plan §9.2 step 8: allocating a
/// `Label` rect over a row's `ui.interact` rect steals its hover/click in this egui fork, the
/// last-allocated overlapping rect wins). Elision goes through [`egui::TextWrapping`] with
/// `max_rows: 1` and `overflow_character: Some('…')`, which is what `Label::truncate` did internally.
fn cell(ui: &mut Ui, rect: Rect, text: &str, colour: Color32, align: Align, tokens: &Tokens) {
    paint_text(ui, rect, text, tokens.font_size, colour, align, tokens);
}

/// The paint-only text primitive behind [`cell`] and the grid tile label.
fn paint_text(
    ui: &mut Ui,
    rect: Rect,
    text: &str,
    font_size: f32,
    colour: Color32,
    align: Align,
    _tokens: &Tokens,
) {
    if rect.width() <= 0.0 || text.is_empty() {
        return;
    }
    let galley = text_galley(ui.painter(), rect, text, font_size, colour);
    let width = galley.size().x;
    let x = match align {
        Align::RIGHT => rect.max.x - width,
        Align::Center => rect.center().x - width / 2.0,
        _ => rect.min.x,
    };
    let y = rect.center().y - galley.size().y / 2.0;
    ui.painter().galley(egui::pos2(x, y), galley, colour);
}

/// The galley [`paint_text`] lays out for `text` in `rect`: one row, break-anywhere, `…` overflow.
///
/// The single place the wrapping config lives, which is what lets the hit-test's measurement ([`link_target_span`]) and the painted pixels agree by construction: the same text in the same rect at the same font size lays out to the same galley on either side of the call.
///
/// It takes a [`Painter`](egui::Painter) and not a [`Ui`] so a test holding only a [`Context`](egui::Context) can measure through it too — layout reads the context's fonts and nothing else.
fn text_galley(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font_size: f32,
    colour: Color32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        egui::FontId::proportional(font_size),
        colour,
        rect.width(),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: rect.width(),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    painter.layout_job(job)
}

/// How far right of the name's last glyph the target text starts.
const LINK_TARGET_GAP: f32 = 6.0;

/// The least room the target text may have and still be drawn: below it the **name** wins and nothing is painted — a two-pixel sliver of an ellipsis reads as a rendering bug, not a target.
const LINK_TARGET_MIN_ROOM: f32 = 24.0;

/// The name cell's **text** box of a list row: [`column_rects`]' first column minus the icon box.
///
/// The pane needs it to hit-test the target text against the rect the painter drew it into, and it comes from the same [`name_cells`] walk [`paint_list_row`] uses, so the two cannot drift.
#[must_use]
pub fn list_name_rect(row: Rect, columns: &RowColumns, tokens: &Tokens) -> Rect {
    let [name, ..] = column_rects(row, columns, tokens);
    name_cells(name, 0.0, tokens).1
}

/// Where the `> {target}` text of a symlink row lands, or `None` when it would **not** be drawn.
///
/// The hit-test twin of the pixels [`paint_cells`] paints: the same name galley ([`text_galley`]), the same gap ([`LINK_TARGET_GAP`]) and the same minimum room ([`LINK_TARGET_MIN_ROOM`]), so a press inside the returned rect is a press on the target text and the painter is the only other reader of this geometry.
///
/// `name_rect` is the name cell's text box ([`list_name_rect`] answers it for a list row) and `font_size` the size the name is painted at — [`Tokens::font_size`].
#[must_use]
pub fn link_target_span(
    ctx: &egui::Context,
    name_rect: Rect,
    name: &str,
    target: &str,
    font_size: f32,
) -> Option<Rect> {
    if target.is_empty() || name_rect.width() <= 0.0 {
        return None;
    }
    let painter = egui::Painter::new(
        ctx.clone(),
        egui::LayerId::new(egui::Order::Middle, egui::Id::unique("link-target-span")),
        Rect::EVERYTHING,
    );
    // This galley only **measures** — it never paints — so it takes the type's default colour
    // rather than a literal (plan §5.7: the theme owns every colour, and a measurement colour is
    // nobody's theme decision).
    let name_width = text_galley(&painter, name_rect, name, font_size, Default::default())
        .size()
        .x;
    let x = name_rect.min.x + name_width + LINK_TARGET_GAP;
    let room = name_rect.max.x - x;
    if room < LINK_TARGET_MIN_ROOM {
        return None;
    }
    Some(Rect::from_min_max(
        Pos2::new(x, name_rect.min.y),
        Pos2::new(name_rect.max.x, name_rect.max.y),
    ))
}

/// The `> {target}` text a symlink row paints after its name: muted, ellipsised to the rest of the name cell, and **never** painted where [`link_target_span`] answers `None` — the span is the one geometry both this function and the pane's hit-test read, so the pixels and the click cannot disagree.
fn paint_link_target(
    ui: &mut Ui,
    name_rect: Rect,
    name: &str,
    target: &str,
    colour: Color32,
    tokens: &Tokens,
) {
    let Some(span) = link_target_span(ui.ctx(), name_rect, name, target, tokens.font_size) else {
        return;
    };
    let mut job = egui::text::LayoutJob::simple(
        format!("> {target}"),
        egui::FontId::proportional(tokens.font_size),
        colour,
        span.width(),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: span.width(),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    let y = span.center().y - galley.size().y / 2.0;
    ui.painter()
        .galley(egui::pos2(span.min.x, y), galley, colour);
}

/// Leave `pad` points at the right edge of a right-aligned cell.
fn pad_left(rect: Rect, pad: f32) -> Rect {
    Rect::from_min_size(
        rect.min,
        egui::vec2((rect.width() - pad).max(0.0), rect.height()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::virtual_list::RowMetrics;
    use zenman_core::metrics::GO_ZERO_TIME_UNIX;

    /// A wire row. `mod_time` is a `chrono` type, so it is built by core's own constructor rather
    /// than by naming the type here (the UI crate does not depend on chrono).
    fn entry(name: &str, is_dir: bool, size: i64, files_count: Option<u64>) -> FileEntry {
        FileEntry {
            name: name.into(),
            is_dir,
            is_symlink: false,
            size,
            mod_time: zenman_core::entry::unix_to_datetime(zenman_core::metrics::GO_ZERO_TIME_UNIX),
            mode: if is_dir { "drwxr-xr-x" } else { "-rw-r--r--" }.into(),
            rel_path: String::new(),
            depth: 0,
            files_count,
        }
    }

    /// The same row with a real mtime.
    fn with_mtime(mut e: FileEntry, secs: i64) -> FileEntry {
        e.mod_time = zenman_core::entry::unix_to_datetime(secs);
        e
    }

    #[test]
    fn an_unwarmed_directory_is_dashes_and_never_undefined() {
        // The Go bug (`file-list.js:159-165`): a 40-byte tmpfs directory with no `files_count`
        // rendered `40 B (undefined files)`.
        let dir = entry("many", true, 40, None);
        let cell = size_cell(&dir, None);
        assert_eq!(cell, "--", "{cell}");
        assert!(!cell.contains("undefined"), "{cell}");
        assert!(
            !cell.contains("0 file"),
            "{cell} must not read as a real count of zero"
        );
    }

    #[test]
    fn a_warmed_directory_shows_bytes_and_count() {
        let dir = entry("many", true, 40, Some(1200));
        assert_eq!(size_cell(&dir, None), "-- (1200 files)");
        let warmed = FileSizes {
            bytes: 4096,
            files: Some(3),
        };
        assert_eq!(size_cell(&dir, Some(warmed)), "4.1 KB (3 files)");
        let one = FileSizes {
            bytes: 10,
            files: Some(1),
        };
        assert_eq!(size_cell(&dir, Some(one)), "10 B (1 file)");
    }

    /// The case design §19 rev 2.2 item 2 owes: since step 3 the two halves of a directory cell are
    /// resolved at **different moments**. The count arrives on the engine's page (a row's
    /// `files_count` is filled from the cache when the page is materialised, §10.1); the bytes
    /// arrive in [`crate::state::Tab::sizes`], which only a landing walk or a page resolve fills
    /// (§10.2). A row whose page is cached but whose bytes are not therefore reaches
    /// `size_cell`'s `(bytes: None, files: Some(_))` arm for the first time in the port's history —
    /// and it must read `-- (N files)`, never `0 B (N files)`.
    ///
    /// That is D11 in its second direction. The legacy bug this file exists to fix printed
    /// `40 B (undefined files)` by believing the *inode* size was a content total (`file-list.js:159-165`,
    /// plan §2.4); a `0 B` here would be the same mistake wearing the opposite face — a byte count
    /// nobody measured, painted as a fact. The `40` in the row below is the tmpfs inode's `st_size`,
    /// which the cell must keep refusing to print for a directory.
    #[test]
    fn a_directory_count_without_bytes_is_dashes_and_never_zero_bytes() {
        // The engine's page knows the count; the tab's size map does not (yet) know the bytes.
        let counted = entry("docs", true, 40, Some(3));
        let cell = size_cell(&counted, None);
        assert_eq!(cell, "-- (3 files)", "{cell}");
        assert!(
            !cell.starts_with("0 B"),
            "an un-measured total is not a total of zero: {cell}"
        );
        assert!(!cell.contains("undefined"), "{cell}");
        // The mirror-image arm, so the two cannot be confused for each other: bytes known, count
        // known from *neither* place. (`Some(measured)` on the row above would still read the page's
        // count — the fallback in `size_cell` is `sizes.files.or(entry.files_count)`, which is why
        // the arm below needs a row with no count of its own.)
        let measured = FileSizes {
            bytes: 4096,
            files: None,
        };
        assert_eq!(size_cell(&counted, Some(measured)), "4.1 KB (3 files)");
        assert_eq!(
            size_cell(&entry("d", true, 0, None), Some(measured)),
            "4.1 KB (-- files)"
        );
    }

    #[test]
    fn a_size_without_a_count_is_dashes_for_the_count_not_zero() {
        // Decision D11: `FileSizes{bytes:4096, files:None}` is "bytes known, count unknown", and the
        // plan's Done-when is that it renders `--` and never `undefined`.
        let dir = entry("d", true, 0, None);
        let sizes = FileSizes {
            bytes: 4096,
            files: None,
        };
        let cell = size_cell(&dir, Some(sizes));
        assert_eq!(cell, "4.1 KB (-- files)");
        assert!(!cell.contains("undefined"), "{cell}");
    }

    /// §10's lower-bound marker in the **plain list**, not only in the Size Tree: a `F_PARTIAL`
    /// total must never read as an exact one, and `~` on a `--` must never claim to bound a
    /// number that does not exist.
    #[test]
    fn a_partial_total_is_marked_in_the_plain_cell_too() {
        let dir = entry("d", true, 0, None);
        let measured = FileSizes {
            bytes: 4096,
            files: Some(3),
        };
        assert_eq!(
            size_cell_marked(&dir, Some(measured), true),
            "~4.1 KB (3 files)"
        );
        assert_eq!(
            size_cell_marked(&dir, Some(measured), false),
            "4.1 KB (3 files)"
        );
        assert_eq!(
            size_cell_marked(&dir, None, true),
            "--",
            "a bound nobody measured stays a bare `--`"
        );
        // The lookup's own half: `partial` answers through the second closure.
        let known = |p: &AbsPath| {
            (p.as_path().to_str() == Some("/d")).then_some(FileSizes {
                bytes: 4096,
                files: Some(3),
            })
        };
        let partial = |p: &AbsPath| p.as_path().to_str() == Some("/d");
        let sizes = SizeLookup(&known, &partial);
        let d = AbsPath::from_path("/d").expect("abs");
        assert!(sizes.partial(&d) && sizes.get(&d).is_some());
    }

    #[test]
    fn a_file_shows_its_own_size_even_when_zero() {
        // Size 0 is a *fact* for a file and must look different from the unknown of a directory.
        assert_eq!(size_cell(&entry("empty", false, 0, None), None), "0 B");
        assert_eq!(size_cell(&entry("a", false, 1536, None), None), "1.5 KB");
        // The degraded row (`dir-perm-noexec.json`) has `size: 0` and no count.
        let degraded = entry("noexec.bin", false, 0, None);
        assert_eq!(size_cell(&degraded, None), "0 B");
    }

    #[test]
    fn the_date_cell_covers_go_zero_time_and_the_missing_mtime() {
        let known = with_mtime(entry("a", false, 1, None), 1_767_225_600);
        assert_eq!(date_cell(&known), "2026 Jan 1, 00:00");
        let zeroed = with_mtime(entry("b", false, 1, None), GO_ZERO_TIME_UNIX);
        assert_eq!(date_cell(&zeroed), "--", "plan F20's degraded row");
        assert_eq!(date_cell(&entry("c", false, 1, None)), "--");
        assert_eq!(format_mtime(1_767_225_600), "2026 Jan 1, 00:00");
    }

    #[test]
    fn the_mode_cell_round_trips_the_golden_inventory() {
        // `docs/contracts.md` §fileMode strings — every distinct value the captures contain.
        for (mode, expect) in [
            ("-rw-r--r--", "-rw-r--r--"),
            ("-rwxr-xr-x", "-rwxr-xr-x"),
            ("----------", "----------"),
            ("drwxr-xr-x", "drwxr-xr-x"),
            ("dr--r--r--", "dr--r--r--"),
            ("d---------", "d---------"),
            ("Lrwxrwxrwx", "Lrwxrwxrwx"),
            ("prw-r--r--", "prw-r--r--"),
            ("-r--r--r--", "-r--r--r--"),
            ("unknown", "unknown"),
        ] {
            let mut e = entry("x", mode.starts_with('d'), 0, None);
            e.mode = mode.into();
            assert_eq!(mode_cell(&e), expect, "{mode} did not survive ModeKind");
        }
    }

    #[test]
    fn selection_states_map_to_the_css_colours() {
        let tokens = Tokens::dark();
        assert_eq!(
            SelectionState::Selected.border(&tokens),
            tokens.selected_row_border
        );
        assert_eq!(SelectionState::Normal.border(&tokens), tokens.border);
        assert_eq!(SelectionState::Selected.text(&tokens), tokens.text_active);
        assert_eq!(SelectionState::Normal.text(&tokens), tokens.text_main);
        // The cut row's `opacity: .5` is a real colour now, and it is *between* the two.
        let cut = SelectionState::Cut.text(&tokens);
        assert_ne!(cut, tokens.text_main, "a cut row must look dimmer");
        assert!(!SelectionState::Cut.is_selected());
        assert!(SelectionState::SelectedCut.is_selected());
        assert_eq!(SelectionState::of(true, false), SelectionState::Selected);
        assert_eq!(SelectionState::of(true, true), SelectionState::SelectedCut);
        assert_eq!(SelectionState::of(false, false), SelectionState::Normal);
    }

    #[test]
    fn a_cut_row_dims_every_colour_the_row_paints() {
        // The CSS `opacity: .5` covered the glyph and the muted cells as much as the name
        // (`file-list.css:41-43`), so no cell may read a token straight while the row is queued.
        let tokens = Tokens::dark();
        let file = entry("a", false, 1, None);
        let dir = entry("docs", true, 0, None);
        assert_eq!(SelectionState::Normal.icon(&dir, &tokens), tokens.warning);
        assert_eq!(SelectionState::Normal.muted(&tokens), tokens.text_muted);
        assert_ne!(
            SelectionState::Cut.icon(&dir, &tokens),
            tokens.warning,
            "a cut row's folder glyph dims"
        );
        assert_ne!(
            SelectionState::SelectedCut.icon(&dir, &tokens),
            tokens.warning,
            "and so does a cut row that is selected as well"
        );
        assert_eq!(
            SelectionState::Cut.icon(&file, &tokens),
            tokens.dimmed(tokens.text_muted),
            "a file's glyph is the muted tint, dimmed"
        );
        assert_eq!(
            SelectionState::Cut.muted(&tokens),
            tokens.dimmed(tokens.text_muted)
        );
        assert_ne!(
            SelectionState::Selected.muted(&tokens),
            tokens.dimmed(tokens.text_muted),
            "a plain selection dims nothing"
        );
    }

    #[test]
    fn column_rects_tile_the_row_and_drop_a_zero_flex_column() {
        let tokens = Tokens::dark();
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, 40.0));
        let [name, rel, size, date] = column_rects(row, &RowColumns::LIST, &tokens);
        assert_eq!(rel.width(), 0.0, "no rel column in the plain list");
        assert_eq!(name.min.x, tokens.row_pad_x, "the CSS row padding");
        assert!(
            (date.max.x - (620.0 - tokens.row_pad_x)).abs() < 0.01,
            "{date:?}"
        );
        assert!(name.max.x <= rel.min.x.max(name.max.x));
        let _ = size;
        let flat = column_rects(row, &RowColumns::FLAT, &tokens);
        assert!(
            flat[1].width() > 0.0,
            "the flat listing shows the rel column"
        );
        // The Size Tree's table (§10): no rel column — the indentation is the answer — and a size
        // cell wide enough to hold the share bar behind the total. `header_row` reads the zero and
        // leaves the "Relative Path" label unpainted, which is why the column can be 0 without a
        // header that points at nothing.
        let tree = column_rects(row, &RowColumns::TREE, &tokens);
        assert_eq!(
            tree[1].width(),
            0.0,
            "the tree indents instead of showing a rel path"
        );
        assert!(
            tree[2].width() > size.width(),
            "the tree's size cell is wider than the plain list's: {:?} vs {size:?}",
            tree[2]
        );
        assert!(
            (tree.iter().map(|c| c.width()).sum::<f32>() - (620.0 - 2.0 * tokens.row_pad_x)).abs()
                < 0.01,
            "and the four cells still tile the row: {tree:?}"
        );
    }

    /// The size cell's four arms, spelled once for **both** callers: the list row's [`size_cell`]
    /// and the tree row's [`tree_size_cell`] must never disagree about the same numbers, because two
    /// modes printing two strings for one file is the `(undefined files)` bug wearing new clothes.
    #[test]
    fn the_two_size_cells_agree_over_the_formatter_and_the_tree_adds_only_the_lower_bound() {
        let dir = entry("many", true, 40, None);
        let file = entry("one", false, 1536, None);
        let measured = FileSizes {
            bytes: 4096,
            files: Some(318),
        };
        // Bytes and a count: the wording §1 promises, from both painters.
        let counted = entry("many", true, 40, Some(318));
        assert_eq!(size_cell(&counted, Some(measured)), "4.1 KB (318 files)");
        assert_eq!(
            tree_size_cell(&tree_row(true, Some(4096), false), Some(&counted),),
            size_cell(&counted, Some(measured)),
            "the count rides the entry, so the tree says it too"
        );
        // Bytes, no count: `-- files`, never `0 files`.
        let bytes_only = FileSizes {
            bytes: 4096,
            files: None,
        };
        assert_eq!(size_cell(&dir, Some(bytes_only)), "4.1 KB (-- files)");
        assert_eq!(
            tree_size_cell(&tree_row(true, Some(4096), false), None),
            size_cell(&dir, Some(bytes_only))
        );
        // No bytes at all: `--`, from both, and no `~` on a bound nobody measured.
        assert_eq!(size_cell(&dir, None), "--");
        assert_eq!(tree_size_cell(&tree_row(true, None, true), None), "--");
        // A file is its own bytes, and a tree row's file is the number the builder resolved.
        assert_eq!(size_cell(&file, None), "1.5 KB");
        assert_eq!(
            tree_size_cell(&tree_row(false, Some(1536), false), None),
            "1.5 KB"
        );
        // §1's row, `~`-prefixed: a lower bound reads like the properties card's, and the `~` sits
        // in front of the *whole* cell — Step 3's flag, arriving in the string the pane paints.
        let huge = FileSizes {
            bytes: 13_314_398_618,
            files: Some(318),
        };
        assert_eq!(size_cell(&counted, Some(huge)), "13.3 GB (318 files)");
        assert_eq!(
            tree_size_cell(&tree_row(true, Some(huge.bytes), true), Some(&counted)),
            "~13.3 GB (318 files)",
            "a partial directory shows `~` before the total and keeps the count after it"
        );
        // The lower-bound marker belongs to the tree alone, and only in front of a number.
        assert_eq!(
            tree_size_cell(&tree_row(true, Some(4096), true), None),
            "~4.1 KB (-- files)",
            "a partial total says so before the digits, not after"
        );
        // The count's precedence is the cache's, then the page's — and the tree reads the same pair.
        assert_eq!(
            tree_size_cell(&tree_row(true, Some(4096), false), Some(&dir)),
            "4.1 KB (-- files)"
        );
    }

    /// A [`TreeRow`] for the cell tests: only the three fields the size cell reads ever matter.
    fn tree_row(is_dir: bool, bytes: Option<u64>, partial: bool) -> TreeRow {
        TreeRow {
            key: "many".into(),
            name: "many".into(),
            parent: String::new(),
            src: crate::state::TreeSrc::Root,
            depth: 1,
            is_root: false,
            is_dir,
            folded: false,
            has_children: is_dir,
            is_more: false,
            bytes,
            share: 0.0,
            partial,
        }
    }

    /// One tree row, painted through a real [`RowHit`] in a real frame, and the shapes it left:
    /// the §10 layout proven as pixels rather than as a reading of the code. Three claims, in one
    /// test because they are one row: the name starts after `depth` indents and the reserved
    /// triangle; the triangle itself is the folded glyph in its own rect; and the share bar is two
    /// filled rects in the size cell, painted **before** the size text and no wider than its share.
    #[test]
    fn a_tree_row_indents_its_name_and_paints_its_bar_behind_the_size_text() {
        let tokens = Tokens::dark();
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
        let mut node = tree_row(true, Some(4096), false);
        node.name = "old logs directory here and further.txt".into();
        node.share = 0.5;
        node.depth = 2;
        node.folded = true;
        let shapes = paint_one_row(&tokens, row, &node);
        // Where the name's first glyph sits: one row pad, two indents, one triangle, one icon,
        // one gap. Stated as arithmetic on the tokens, which is the point of the tokens.
        let name = shapes
            .iter()
            .find(|s| s.text == node.name)
            .expect("the row painted its name");
        assert_eq!(
            name.pos.x,
            row.min.x
                + tokens.row_pad_x
                + tree_name_offset(node.depth, &tokens)
                + tokens.row_icon_size
                + tokens.row_icon_gap,
            "the indent moved the name, and the triangle's width is reserved before it"
        );
        // The triangle: the *folded* glyph, centred in the rect the hit-test uses.
        let twisty = twisty_rect(row, node.depth, &tokens);
        let arrow = shapes
            .iter()
            .find(|s| s.text == "▶")
            .expect("a folded node paints the right-pointing triangle");
        assert!(
            twisty.contains(egui::pos2(arrow.pos.x, twisty.center().y)),
            "the glyph is the one the click is measured against: {arrow:?} vs {twisty:?}"
        );
        // The size cell's bar: the whole cell as track, half of it as fill, both under the text.
        let [_, _, size, _] = column_rects(row, &RowColumns::TREE, &tokens);
        let text = shapes
            .iter()
            .find(|s| s.text == "4.1 KB (-- files)")
            .expect("the row painted its size");
        let track = shapes
            .iter()
            .find(|s| s.fill == Some(tokens.tree_bar_bg))
            .expect("the size cell got a track");
        let fill = shapes
            .iter()
            .find(|s| s.fill == Some(tokens.tree_bar))
            .expect("and a filled share");
        assert_eq!(track.rect, size, "the track is the whole size cell (§10)");
        assert!(
            (fill.rect.width() - size.width() * 0.5).abs() < 0.01,
            "half the cell for half the parent's bytes: {:?}",
            fill.rect
        );
        assert!(
            track.order < text.order && fill.order < text.order,
            "the bar is *behind* the text"
        );
    }

    /// The same row with no number: **no bar at all** (§2's rule that an unmeasured node paints
    /// `--` and nothing that could be read as a measurement), and no selection-sized surprise.
    #[test]
    fn an_unmeasured_tree_row_paints_no_bar_at_all() {
        let tokens = Tokens::dark();
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
        let mut node = tree_row(true, None, false);
        node.share = 0.7; // a stale fraction must not survive the missing number
        let shapes = paint_one_row(&tokens, row, &node);
        assert!(
            !shapes
                .iter()
                .any(|s| s.fill == Some(tokens.tree_bar) || s.fill == Some(tokens.tree_bar_bg)),
            "a `--` row paints no track and no fill"
        );
        assert!(
            shapes.iter().any(|s| s.text == "--"),
            "and says `--` instead"
        );
    }

    /// One painted shape, in the order it was drawn: enough to say *where* a glyph is and *what*
    /// a rect was filled with, which is the whole of what these tests claim.
    #[derive(Debug)]
    struct Painted {
        order: usize,
        pos: egui::Pos2,
        rect: Rect,
        text: String,
        fill: Option<Color32>,
    }

    /// Paint one tree row in a real context, and return its shapes. The `RowHit` is built the way
    /// the scroller builds one — a rect, a response, the metrics — so the painter is tested through
    /// the same arguments the pane hands it.
    fn paint_one_row(tokens: &Tokens, row: Rect, node: &TreeRow) -> Vec<Painted> {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, zenman_core::store::config::ThemeMode::Dark);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let metrics = RowMetrics {
            height: tokens.row_height,
            overscan: 0,
            columns: RowColumns::TREE,
        };
        let out = ctx.run_ui(input, |ui| {
            let response = ui.interact(row, ui.scope_id().with("row"), egui::Sense::click());
            let hit = RowHit {
                rect: row,
                response: &response,
                metrics: &metrics,
                modifiers: egui::Modifiers::default(),
            };
            paint_tree_row(
                ui,
                &hit,
                TreeSpec {
                    row: node,
                    entry: None,
                    sel: SelectionState::Normal,
                    twisty_hot: false,
                    renaming: false,
                },
                &RowColumns::TREE,
                tokens,
            );
        });
        let painted: Vec<Painted> = out
            .shapes
            .iter()
            .enumerate()
            .filter_map(|(order, clipped)| match &clipped.shape {
                egui::Shape::Text(text) => Some(Painted {
                    order,
                    pos: text.pos,
                    rect: text.galley.rect,
                    text: text.galley.text().to_string(),
                    fill: None,
                }),
                egui::Shape::Rect(rect) => Some(Painted {
                    order,
                    pos: rect.rect.min,
                    fill: Some(rect.fill),
                    rect: rect.rect,
                    text: String::new(),
                }),
                _ => None,
            })
            .collect();
        out.drop_without_applying_deltas();
        painted
    }

    #[test]
    fn the_rename_frame_hugs_the_name_and_leaves_the_icon_alone() {
        let tokens = Tokens::dark();
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
        // Both flex tables, because the editor opens in the flat listing too.
        for columns in [RowColumns::LIST, RowColumns::FLAT] {
            let [name, ..] = column_rects(row, &columns, &tokens);
            let icon_right = name.min.x + tokens.row_icon_size;
            let cells = rename_rects(row, &columns, 0.0, &tokens);
            // The glyph box is the text box `name_cells` hands the static name, so the first letter
            // cannot jump when F2 opens the editor.
            assert_eq!(
                cells.edit.min.x,
                icon_right + tokens.row_icon_gap,
                "the editor's text starts one icon and one gap into the name cell"
            );
            assert_eq!(cells.edit.max.x, name.max.x, "and owns the rest of it");
            assert_eq!(cells.edit.min.y, name.min.y, "the full row height");
            assert_eq!(cells.edit.max.y, name.max.y);
            // The frame hugs the glyph box, and its stroke stops short of the first letter by the
            // inset — never further left than the icon's right edge, which is the bug this rect is.
            assert_eq!(cells.frame.min.x, cells.edit.min.x - RENAME_FRAME_INSET);
            assert!(
                cells.frame.min.x >= icon_right,
                "the frame must not cover the icon: {:?} vs the icon ending at {icon_right}",
                cells.frame
            );
            assert_eq!(
                cells.frame.max.x, name.max.x,
                "the frame ends at the name cell's right edge"
            );
            assert!(
                cells.frame.height() <= row.height(),
                "a frame taller than the row would paint over its neighbours: {:?}",
                cells.frame
            );
        }
    }

    /// The rename field over a **tree** row: Step 4 lets the keyed editor open on one, and the
    /// field is handed the row's own `tree_name_offset` — measured here against the *painted*
    /// name, so "the field lands on the glyph, not under the indent" is pixels and not a
    /// parameter name.
    #[test]
    fn the_rename_field_lands_on_an_indented_tree_name() {
        let tokens = Tokens::dark();
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
        for depth in [0u32, 1, 3] {
            let mut node = tree_row(true, Some(4096), false);
            node.depth = depth;
            let shapes = paint_one_row(&tokens, row, &node);
            let name = shapes
                .iter()
                .find(|s| s.text == node.name)
                .expect("the row painted its name");
            let cells = rename_rects(
                row,
                &RowColumns::TREE,
                tree_name_offset(depth, &tokens),
                &tokens,
            );
            assert_eq!(
                name.pos.x, cells.edit.min.x,
                "depth {depth}: the field's first glyph is exactly the name's first glyph"
            );
        }
    }

    /// The row's name painted the way [`paint_list_row`] paints it, and the same string in the
    /// editor laid out the way [`crate::panels::file_pane`] adds it, in one frame — and then the two
    /// text shapes must agree on every pixel, because a transition into rename mode that moves the
    /// glyphs by a point is a transition the user sees.
    ///
    /// This is the test that makes the geometry claim in [`rename_rects`] a fact rather than a
    /// reading of egui's layout code: the font's row height, the frame's inset and the atom layout's
    /// centring are all egui's, and here they are measured rather than assumed.
    #[test]
    fn entering_rename_mode_does_not_move_a_single_glyph() {
        let tokens = Tokens::dark();
        let name = "report.pdf";
        let row = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(620.0, tokens.row_height));
        let cells = rename_rects(row, &RowColumns::LIST, 0.0, &tokens);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, zenman_core::store::config::ThemeMode::Dark);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            cell(ui, cells.edit, name, tokens.text_main, Align::LEFT, &tokens);
            let mut buf = name.to_owned();
            ui.put(
                cells.edit,
                egui::TextEdit::singleline(&mut buf)
                    .font(tokens.font())
                    .align(egui::Align2::LEFT_CENTER)
                    .frame(egui::Frame::NONE)
                    .desired_width(cells.edit.width()),
            );
        });
        let painted: Vec<(egui::Pos2, Rect)> = out
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == name => {
                    Some((text.pos, text.galley.rect))
                }
                _ => None,
            })
            .collect();
        out.drop_without_applying_deltas();
        assert_eq!(painted.len(), 2, "the row's name and the editor's text");
        // Same font, same rect, one line: the two galleys are one box, so agreeing on the origin
        // means agreeing on the baseline.
        assert_eq!(
            painted[0].1, painted[1].1,
            "the editor laid the same text out at a different height"
        );
        assert_eq!(
            painted[0].0, painted[1].0,
            "the glyphs jumped on entering rename mode"
        );
        // And where that is, spelled out: the name cell's text x, one icon and one gap in.
        assert_eq!(
            painted[0].0.x,
            tokens.row_pad_x + tokens.row_icon_size + tokens.row_icon_gap,
            "the first glyph must sit where the row painted it"
        );
    }
}

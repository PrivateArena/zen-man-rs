# Quick Launch in the places drawer — implementation plan

Feature: a `QUICK LAUNCH` section in the left places drawer, between `PLACES` and `BOOKMARKS`.
Each row launches an application on click and reveals `edit` + `×` on hover. Sections become
collapsible because the drawer's vertical estate is finite.

Evidence base: two explore surveys (file:line cited below came from them and were re-checked).

---

## 1. Data model — `zenman-core`

`crates/zenman-core/src/store/config.rs`:

```rust
/// One Quick Launch row: a name, the program to run, and an optional stored user-icon name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QuickLaunch {
    pub name: String,
    pub path: String,      // absolute path to the program (a .desktop file counts)
    pub icon: String,      // stored user-icon name, extension included; "" = draw the default glyph
}
```

* `ZenConfig::quick_launch: Vec<QuickLaunch>` next to `bookmarks` (`:598`); wire it in `impl Default`
  (`:654`). Serde name `"quickLaunch"` — a port-only key, camelCase like every other port key
  (`zoomPercent`, `autoHide`, `migratedAt`). No `deny_unknown_fields` anywhere in ZenConfig, and the
  Go-parity key walks only iterate Go keys, so nothing in `xtask contracts` / `legacy.rs` is affected.
* `validate()`: reject an entry with an empty `name` or empty `path` (a row we cannot draw or run).

`crates/zenman-core/src/services/places.rs`: `Places::build(env, home, favourites, quick)` gains the
quick list, `Places { user, favourites, quick, disks }`. Rationale: the drawer already clones the
whole config once per frame through `Session::places()`; a second per-frame clone for quick launch
would be a regression. `Session::places()` (`session.rs:657`) passes `config.quick_launch`.

`crates/zenman-core/src/session.rs` — writers modelled on `write_bookmarks` (`:704`) /
`set_custom_actions` (`:3999`):

```rust
pub fn quick_launch(&self) -> Vec<QuickLaunch>;
pub fn add_quick_launch(&self, entry: QuickLaunch) -> Result<usize, CoreError>;   // index of the new row
pub fn update_quick_launch(&self, at: usize, entry: QuickLaunch) -> Result<(), CoreError>;
pub fn remove_quick_launch(&self, at: usize) -> Result<Option<QuickLaunch>, CoreError>;
```

All three validate through `ZenConfig::validate()`, `save()` to `paths.config`, then adopt the
candidate into the config mutex, exactly like `write_bookmarks`. Out-of-range `at` → `CoreError`
(a caller bug, not user input). Add unit tests beside the bookmark ones in `store/config.rs`'s test
module and `session.rs`'s tests (round trip through `save`/`load`, and that an old config file
without the key loads with an empty list).

## 2. Collapse — `zenman-ui` shell view state

Collapse state is *shell view state*, same class as the drawer modes, so it belongs in
`persist.rs`/`config.toml` (craft-settings), **not** `config.json` (the Go-parity contract, and
`zenman-core` must not gain a craft-settings dependency — `cargo xtask deps` gate).

`crates/zenman-ui/src/state.rs`, next to `SidebarMode`:

```rust
/// The left drawer's sections, in the order they are drawn.
pub enum DrawerSection { Places, QuickLaunch, Bookmarks, Drives }
impl DrawerSection { pub const ALL: [Self; 4]; pub fn title(self) -> &'static str; }   // "Places" | "Quick Launch" | "Bookmarks" | "Mounted Drives"
impl std::fmt::Display for DrawerSection { /* title */ }                                // a11y label is title().to_uppercase()

/// Which of the drawer's sections are folded away. `true` = collapsed; nobody is collapsed by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SectionFold { pub places: bool, pub quick_launch: bool, pub bookmarks: bool, pub drives: bool }
impl SectionFold { pub fn is_folded(self, s: DrawerSection) -> bool; pub fn toggle(&mut self, s: DrawerSection); pub fn set_folded(&mut self, s: DrawerSection, on: bool); }
```

Store it on `AppModel` as `left_sections: SectionFold` (do **not** widen `DrawerState`, whose doc
limits it to "its place in the frame's cycle").

`crates/zenman-ui/src/persist.rs`: add `left_sections: SectionFold` to `ShellSnapshot` (`:26`) and to
`ShellSettings` (`:55`, `#[serde(default)]` covers the file written before this field existed → all
expanded). Restore in `Persisted::restore` (`:167`); the snapshot is built in
`ZenApp::snapshot()` (`app.rs:1583`) and saved by the existing `autosave` path (`app.rs:1107`), so a
toggle persists with no new plumbing beyond the two struct fields.

## 3. Drawer rendering — `crates/zenman-ui/src/panels/side_panel.rs`

* `section(app, ui, tokens, DrawerSection, add: Option<(SidePanelCommand, &str /*tooltip*/)>, has_items: bool, out)` —
  draw the title from `DrawerSection::title()`, preceded by a `chevron-down` / `chevron-right` glyph
  (`icons::paint`, both already in `KNOWN_ICONS`), and make the whole header row a click target that
  toggles the fold. The header must expose an a11y node whose `label` is `title().to_uppercase()`
  (tests at `tests/sidebars.rs:81`, `tests/shell.rs:297`, `tests/snapshots.rs:972` resolve sections
  by that exact string) plus a second, distinct a11y node for the `+` button that keeps today's
  `"Add Current to Bookmarks"` name for bookmarks.
* A folded section draws the header and nothing else; an empty section still draws its header
  (`empty_note` when not folded).
* `RowSpec` gains `edit: Option<SidePanelCommand>`; `RowColumns` gains `edit: Rect`, planned exactly
  like `remove` (`:474`), one `side + drawer_trailing_gap` further left, and the `×` slot moves left
  by the same amount. Clarifying the final order: `remove` is the *outer* slot — it keeps the exact
  rect a bookmark's `×` gets, at the row's content right edge, so the delete glyphs line up across
  sections — and `edit` is the *inner* one, one `side + drawer_trailing_gap` to its left; the row
  reads `name ✎ ×`. Both glyphs are hover-revealed while their slot is always reserved;
  `edit` draws `icons::paint(..., "edit", ...)` — a name that exists in `KNOWN_ICONS`.
  Give the two interactions distinct ids: `response.id.with("zenman-row-edit")`,
  `...with("zenman-row-remove")`, and a11y labels `edit <name>` / `remove <name>`.
* `SidePanelCommand` gains:

  ```rust
  AddQuickLaunch,
  EditQuickLaunch { at: usize, entry: QuickLaunch },
  RemoveQuickLaunch(usize),
  RunQuickLaunch(usize),
  ```

  Quick-launch rows: `activate: RunQuickLaunch(at)`, `edit: EditQuickLaunch{at,entry}`,
  `remove: RemoveQuickLaunch(at)`, `hover: Some(path)`, glyph
  `icons::Glyph::User(name)` when `entry.icon` is a primed user icon, else `Builtin("terminal")`
  — mirror `icons::glyph_for_action` (`icons.rs:364`) in a `fn glyph_for_quick_launch(&QuickLaunch)`
  rather than duplicating the `is_user_icon` dance at the call site.
* Default state stays expanded, and the section is empty until the user adds one, so the existing
  `06-left-drawer.png` / `20-autohide-floating.png` scenes change only by one more header row;
  `cargo xtask snapshots` may re-render them, and `check_snapshot_artefacts` compares dimensions only.

## 4. Actions — `crates/zenman-ui/src/app.rs`

* `run_side_panel_command` (`:722`) handles the four new commands.
* `run_quick_launch(&mut self, at: usize)` — resolve `session.quick_launch()[at].path` to an
  `AbsPath`, then `self.session.launch(&[abs], false)` (`session.rs:1649`, detached, `cwd = parent`);
  for every `(path, err)` in `LaunchReport::failed`, fall back to `self.session.open_paths(&[path])`
  (the desktop opener, which takes `.desktop` files and things with no exec bit that
  `launch::classify` refuses), and toast `Level::Error` with `e.detail()` only when *both* fail.
  Match the existing toast phrasing in `run_launch` (`app.rs:4382`).
* `open_quick_launch_editor(at: Option<usize>, entry: QuickLaunch)` — opens the card
  (`Dialog::QuickLaunchEditor`).
* Icon priming: extend the action-icon prime pass (`prime_action_icons`, `app.rs:1303`) so a
  quick-launch `icon` is primed too; keep `mark_icons_stale` (`app.rs:1323`) correct for it.

## 5. The card — `crates/zenman-ui/src/dialogs/quick_launch_editor.rs`

Modelled on `dialogs/action_editor.rs` but small: three fields, two `Browse…` buttons, `Save`/`Cancel`,
the shell `close_button`.

```rust
pub struct QuickLaunchEditor { pub slot: PaneSlot, pub at: Option<usize>, pub draft: QuickLaunch,
                               pub origin: QuickLaunch, pub saved: bool, /* focus, requests */ }
pub enum QuickLaunchRequest { Save(QuickLaunch), BrowsePath, BrowseIcon }
pub fn drain(app: &mut ZenApp, ctx: &egui::Context);
```

Layout: `Name` text box (`zenman-quick-launch-name`), `Path` text box + `Browse…`
(`zenman-quick-launch-path`), `Icon` text box showing the stored icon name + `Browse…` + a live glyph
preview of the same kind the drawer draws. `Save` is enabled when name and path are both non-empty;
Enter saves, Escape closes. The card stays open over its own Save (same rule as the action editor),
and closing reports `Answer::Button { kind: DialogKind::QuickLaunch, choice: Choice::Cancel }` — no
new `Answer` variant is needed because dismissal is the only answer.

Wiring a new kind: `DialogKind::QuickLaunch { slot: PaneSlot }`, `Dialog::QuickLaunchEditor(Box<_>)`,
the `Dialog::show` arm (`dialogs/mod.rs:272`), an arm in `ZenApp::answer`'s big `match kind`
(`app.rs:3245`, exhaustive), and `quick_launch_editor::drain(self, ui.ctx())` next to the three
existing drains (`app.rs:1696-1702`).

## 6. Picker reuse — Path and Icon `Browse…`

Reuse the picker card added in `95fbfbe..b9ceab0`; do not fork a second browser.

* `app.rs` `PickOwner` (`:261`) gains `QuickLaunchPath` and `QuickLaunchIcon` next to `ActionIcon`.
* `deliver_picks` (`:1396`) becomes a `match` on the owner instead of a `matches!(…ActionIcon)`
  short-circuit: `ActionIcon` and `QuickLaunchIcon` share one path that installs the file and hands
  back the stored name; `QuickLaunchPath` writes `draft.path`; `QuickLaunchIcon` writes
  `draft.icon`. Factor `install_picked_icon` (`:1429`) into
  `fn install_picked_icon(&mut self, picked: &Picked, owner: PickOwner) -> Option<String>` —
  `install_icon` → `read_icon` → `icons::remember` → return the stored name — and let each owner
  write the name where it belongs. The toast prefix comes from the owner
  (`"action: "` / `"quick launch: "`), so add `PickOwner::label(self) -> &'static str` and use it.
* Path browse: `open_file_picker(Some(PickOwner::QuickLaunchPath), PickerTarget::Files { exts: &[] },
  parent_of(draft.path))` — any file is a legitimate program, so no extension filter.
* Icon browse: `PickerTarget::Files { exts: ICON_EXTS }` (`action_editor.rs:107`, `["svg","png"]`),
  `initial = None`, identical to the action editor's behaviour (`action_editor.rs:1666`).
* The picked path lands as a string in the draft: `picked_host_path` (`app.rs:1470`) already refuses
  archive stores; for a path pick, write `host.as_path().display().to_string()` — the config field is
  a plain path string, like `Bookmark::path`.

## 7. Verification

Per stage: `cargo test -p zenman-core` for §1; `cargo test -p zenman-ui --test side_panel --test
sidebars` for §2-3; `cargo test -p zenman-ui --test quick_launch --test file_picker --test
action_editor` for §4-6. Then `cargo fmt --all`, `cargo clippy --workspace --all-targets --
-D warnings`, `cargo xtask snapshots` (re-render the two drawer scenes if the GPU is available),
`cargo xtask ci`.

New test suite `crates/zenman-ui/tests/quick_launch.rs`, reusing `tests/common/mod.rs::session` /
`session_with_launcher` and the drawer harness shape of `tests/side_panel.rs:346-406`:

1. the four section headers draw in order and `QUICK LAUNCH` sits between `PLACES` and `BOOKMARKS`;
2. clicking a header folds the section (its rows lose their a11y nodes) and clicking again restores them;
3. the fold survives `ShellSnapshot` → `ShellSettings` → `restore`;
4. `+` on `QUICK LAUNCH` opens the card; `Save` appends to `config.quick_launch` and the drawer draws the row;
5. `edit` re-opens the card seeded with the entry and `Save` replaces it in place;
6. `×` removes the row;
7. clicking a row runs the program through the harness's recording launcher;
8. both `Browse…` buttons open the picker addressed to the right `PickOwner`, and the answer lands in the draft;
9. an invalid entry (empty name or path) cannot be saved.

## 8. Files touched

| File | Change |
|---|---|
| crates/zenman-core/src/store/config.rs | `QuickLaunch`, `ZenConfig::quick_launch`, Default, validate, tests |
| crates/zenman-core/src/services/places.rs | `Places::quick`, `build` gains the list |
| crates/zenman-core/src/session.rs | accessors + three writers, `places()` passes the list, tests |
| crates/zenman-ui/src/state.rs | `DrawerSection`, `SectionFold`, `AppModel::left_sections` |
| crates/zenman-ui/src/persist.rs | `left_sections` in `ShellSnapshot` + `ShellSettings` + `restore` |
| crates/zenman-ui/src/panels/side_panel.rs | clickable headers, chevrons, quick rows, edit slot, commands |
| crates/zenman-ui/src/icons.rs | `glyph_for_quick_launch` |
| crates/zenman-ui/src/dialogs/mod.rs | `DialogKind::QuickLaunch`, `Dialog::QuickLaunchEditor` |
| crates/zenman-ui/src/dialogs/quick_launch_editor.rs | the card (new) |
| crates/zenman-ui/src/app.rs | commands, `run_quick_launch`, editor open, `PickOwner` + `deliver_picks`, prime |
| crates/zenman-ui/src/lib.rs | `pub mod dialogs` already public — add the new module to `dialogs/mod.rs`'s `mod` list |
| crates/zenman-ui/tests/quick_launch.rs | new suite |
| crates/zenman-ui/tests/snapshots.rs | `QUICK LAUNCH` in the left-drawer label assertion |
| PROJECT_OVERVIEW.md | new file in the tree, Read Triggers row, component table rows |

---

# Part 2 — reorder by drag, stable ids, bare program names

Part 1 shipped Quick Launch as an append-only list whose rows were addressed by position. This part
removes the position addressing, adds a grip handle that reorders rows, lets a row be dropped into
the *other* user list of the same drawer, and lets `path` name a program found on `PATH`.

## 9. Stable ids — `QuickLaunch::id`

`services/actions.rs:668` already mints the 16-hex id Go used, with the splitmix64-over-clock-and-pid
rule and the "ids are never a secret and never an authority" note. That generator is not an
action-only idea, so move it to `crates/zenman-core/src/store/ids.rs` (`pub fn generate_id() -> String`)
and update its two callers (`services::actions::insert`, `dialogs/action_editor.rs`).

* `QuickLaunch` gains `pub id: String` (first field, camelCase serde unchanged).
* **Mint at the read door**: `ZenConfig::load` (`store/config.rs:718`) fills an empty `id` with
  `generate_id()`. `load` is the only place a row enters the process, so every row the UI can see is
  addressable — no `""` keys, no second identity scheme. Consequence to document in the code: a
  config whose rows predate the field gains its ids on the first `save`, and the ids of an unmigrated
  file are not stable across runs until then. `validate()` must NOT require a non-empty id
  (`save()` validates, and a legacy file must stay writable).
  *Departure, and the half this text missed:* the same pass also re-mints a row whose id is
  **already taken by an earlier row** (`mint_quick_launch_ids` — named for both jobs). A row copied in
  a text editor brings the id along with the name and the path, and two rows under one id are *one*
  row to the engine's `find`/`position`: the second row's click ran the first row's program, its `×`
  deleted the first row, its `edit` overwrote it — all silently. The **later** row is the one that
  re-mints, because the first is what every handle in a live session already points at.
* Rows are then addressed by id everywhere: `update_quick_launch(&str id, ..)`,
  `remove_quick_launch(&str id)`, `run_quick_launch(&str id)`,
  `reorder_quick_launch(&[String /*ids*/]) -> Result<usize, CoreError>` — the reorder rule copied from
  `services::actions::reorder` (`actions.rs:727`: the given ids first in order, then anything the list
  forgot, so a drag that ends without naming every row cannot lose one). Unknown id → `NotFound`,
  the same answer `action_update` gives.
  *Departure:* `add_quick_launch` answers **the id it stored** (`Result<String, CoreError>`), not the
  index it appended at. This section's own words concede that the index "is not how it is addressed",
  and the caller that wanted the id was reading it back out of the list by position — a fallback that
  can only end in an empty string, which is the one key no row may have.
* `SidePanelCommand::{EditQuickLaunch, RemoveQuickLaunch, RunQuickLaunch}` carry `id: String` instead
  of `at: usize`, which retires the `origin` guard and the index-retarget hack from part 1 §Fix 1 —
  the card keeps `id: Option<String>` and a stale card can now only overwrite the row it was opened
  on. `save_quick_launch(id: Option<&str>, draft)` matches that.
* Bookmarks keep the Go shape (`Vec<Bookmark>`, keyed by normalised path, deduped) — no id is added,
  because `config.json`'s `bookmarks` is a Go-parity key.

## 10. Reorder the two user lists and the action list — engine side

* `Session::reorder_quick_launch(ids)` — as above.
* `Session::reorder_bookmarks(paths: &[String]) -> Result<Vec<Bookmark>, CoreError>` — same
  "given order first, forgotten rows after" rule, keyed by `Bookmark::path`, written through
  `write_bookmarks`. Bookmarks have no id and must not gain one.
* Custom actions already have `Session::action_reorder(ids)` (`session.rs:4204`) — reuse, add nothing.

## 11. `PATH` lookup for a bare program name

`Env::has_program` (`platform/mod.rs:503`, unix `linux.rs:440`, windows `windows.rs:486`) answers
"would this run?" but never says where. Add the sibling that answers where:

```rust
// platform/mod.rs, on Env, with a default that answers Ok(None) the way has_program's default does
fn which(&self, name: &str) -> Result<Option<AbsPath>, CoreError>;
```

* unix: the `has_program` walk verbatim (`std::env::split_paths`, skip empty entries, `is_executable`),
  returning the first `dir.join(name)` that passes; a `name` containing `/` is not a PATH lookup.
* windows: the `PATHEXT` walk, returning the candidate *with* the extension that matched.
* the test/stub env in `platform/stub.rs` (or wherever `Unsupported` lives): `Ok(None)`.

Then on `Session`, the one rule the UI should not have to re-derive:

```rust
/// The program a Quick Launch row means: an absolute path, a `~`-relative path, or a bare name
/// looked up on PATH. A value containing a separator but not absolute ("../x", "bin/x") is refused —
/// it has no honest answer, and silently trying it relative to the pane would be a lie.
pub fn resolve_program(&self, raw: &str) -> Result<AbsPath, CoreError>;
```

Order: trim → `~` prefix expands through `AbsPath::resolve` → `AbsPath::from_path` succeeds → use it →
else the value has no separator → `env.which()` → else `CoreError::InvalidPath`.
`run_quick_launch` calls `resolve_program` instead of `AbsPath::from_path` (`app.rs:1516`); the
launch-then-open-with fallback of part 1 §4 is unchanged, because a resolved ELF classifies `Binary`
and a `.desktop` still falls through to the opener.
The card's own validation gains the matching rule: absolute, `~`-prefixed, or a bare word — and an
inline rejection for anything else, so the mistake is caught before Save rather than on click.
*As written* — `quick_launch_editor.rs`'s `validate()` refuses anything else inline (the line under
the fields that disables Save), and the test is a **shape** test: `has_root`, a `~` prefix, a
separator (`program_shape_is_legal`). It is deliberately not a call into `resolve_program`: the
resolver is the authority at click time, its bare-name arm walks `PATH`, and a card that asked it
would call `firefox` a mistake on a machine that has it two directories away — or on one that has it
not yet (`resolve_program`'s own step 3 refuses to `stat` a stored row for exactly that reason).
The row's hover text shows the stored text; do not `stat` or `which` in the draw path.

## 12. Grip handle and drag mechanics — `zenman-ui`

The tab strip already has the whole mechanism and the drawer is missing only its half. **Shipped**,
with the departures from this text marked; §13 (cross-list) is deliberately *not* built, so the
targets below are gaps inside one list and nothing else.

* **Reuse**: `Sense::click_and_drag()` + `response.drag_started()` → shell `Option<RowDrag>` → a
  `show_drag` pass drawn *after* the body that reads `ui.input(|i| i.pointer.interact_pos())` and
  `any_released()` (not `drag_update`/`drag_end`), a half-the-rect before/after rule
  (`tab_bar.rs:166`), an indicator painted with `tokens.group_drop_bar` (`theme.rs:488`, 3 px) and
  `tokens.accent`, and a `take()` on release. `drag_drop.rs`' `DragPayload` is file-specific — do not
  stretch it; the module doc there also records why `egui::DragAndDrop` was rejected, and those
  reasons hold here. *As written, and `drag_drop::paint_drop_target` was left alone: it outlines the
  rect that would take a file drop, and a gap is a filled bar, so `side_panel::paint_drop_bar`
  paints it the way the strip's own helper does.*
* **New**: the drawer keeps the rects it draws. `RowColumns` exists per row and is dropped; collect
  the frame's rects into a `RowSlots` layout value (a `RowKey` per list: `Bookmark(String)` path,
  `Quick(String)` id, `Action(String)` id) and hit-test that in `show_drag`. *Departures: the type is
  `RowSlots` (not `DrawerRows`) and — at this stage — held no section entry at all: an
  un-drawable, un-acceptable variant is dead code the gates cannot police, so §13 added the second
  `Vec` of section **bands** when it could draw and accept them (and `DropSlot::Into`, not
  `Section(DrawerSection)`, is what a drop on one means). The rects
  are collected **only while a drag is in flight**, so an ordinary frame pays nothing for them.*
  `RowSlots::target(&RowKey, Pos2) -> Option<DropSlot>` takes the **dragged row** as well as the
  pointer, because "the same list" is half the question: a pointer over another list's row is not a
  target at all (it is §13), and the pointer *below the tail* is `DropSlot::End` only within
  `DROP_END_REACH` row-heights of it — further than that the pointer has left the list, and a
  cancelled drag is an honest answer where a guessed position is not. *Departure: that multiple is a
  **ceiling**, not the answer. `RowSlots::end_reach` cuts it at the line where the section below
  starts to answer a conversion (§13), so the pixels between the tail and the other list's first row
  belong to the list the user is actually holding a row of.*
* `show_row`'s `Sense::click()` at `side_panel.rs:537` becomes `click_and_drag()` **on the grip rect
  only** — a row that launches on click must not start a drag from its body. Grip on the LEFT,
  hover-revealed like `edit`/`×`, reserved out of the label budget when the row can move, new a11y
  node labelled `move <name>` (unique per row), tooltip `"Drag to reorder · drop on the other list to
  move it there"`. *Departures: the grip is the **first** column of `RowColumns::plan` — the icon box
  and `text_x` shift right by `GRIP_SIZE + GRIP_GAP` for a row that can move, and Places / Mounted
  Drives keep Go's own 50 px text column — and the tooltip said just `"Drag to reorder"`, because a
  promise about the other list was a promise §13 had not kept yet; §13 has kept it, and the sentence
  above is what the grip says now. The a11y node is the drag's start
  point for a screen reader and for `tests/row_drag.rs`, and it exists in every frame like `edit`
  and `×`: the *paint* is what hover changes, which is what the pixel probe measures.*
* New asset `assets/icons/grip.svg` (six dots, 24×24, `currentColor`, same stroke style as the set),
  one literal-path `MIT OR Apache-2.0` row in `ATTRIBUTION.md`, plus the `ICONS` entry and
  `KNOWN_ICONS` name (the `every_known_icon_resolves` test is the enforcement). *As written, except
  that the six dots are `fill="currentColor"` circles — a 1.75-unit stroke rewritten by
  `SvgStyle` would render a dot under two pixels wide at the drawer's glyph size.*
* Drag state on `ZenApp`: `pub row_drag: Option<RowDrag>` mirroring `TabDrag` (`app.rs:104`) — the
  target is NOT stored, it is recomputed from the layout each frame. *As written.*
* Commands: `MoveRow { moved: RowKey, target: DropSlot }` (reorder) and
  `ConvertRow { from: RowKey, into: DrawerSection }` (cross-list). Handlers live in
  `run_side_panel_command`; the drag itself is driven by two new commands
  `BeginRowDrag(RowKey)` / `EndRowDrag(Option<DrawerRowTarget>)` so kittest can drive it through
  `run_command` the way `tests/tab_groups.rs:740` drives the tab drag. *Departures: `EndRowDrag` is
  **not implemented** — the release is read from the raw pointer in `show_drag` instead, and §13's
  `ConvertRow` is the answer it was written to carry. The panel emits `BeginRowDrag(RowKey)` from the grip and
  `MoveRow { moved, target }` on a release that named a gap, and a release that named nothing emits
  nothing. The shell lets go of an unanswered drag at the end of `ZenApp::ui`, not in a `logic` pass:
  `logic` runs **before** the draw of the frame whose release it is, so clearing there drops the row
  one step before the drawer gets to name the gap it was released in (the file drag's payload is
  cleared on the same line for the same reason). `MoveRow` is still drivable through
  `run_side_panel_command`, which is where the before/after/`End` splice is tested.*
* *Added on top of this text:* a drop whose order equals the list's current order writes nothing
  (`reorder_*` saves `config.json` whatever the fold produced, and a jitter of the pointer is not a
  save), and a drop whose neighbour has left the list is refused rather than re-aimed — the bar was
  drawn from a frame that still had the row, and inventing an order for a row nobody is holding is
  the mistake this whole stage exists to stop making.

## 13. Cross-list conversion rules (the left drawer's two user lists only)

**Shipped**, with the departures from this text marked.

* Bookmark → QUICK LAUNCH header/body: `QuickLaunch { id: generate_id(), name: the bookmark's label
  or `places::bookmark_label(path)`, path, icon: String::new() }`; then `add_quick_launch`, then
  `remove_favourite(path)`. Nothing is lost. *Departures: the draft carries `id: String::new()` and
  `add_quick_launch` mints through `generate_id()` — the same mint at the write door every other
  caller uses, rather than a second caller holding the minter. A stored label of only spaces is no
  label, so it takes the derivation like an absent one. And the destination is written **before** the
  source is cleared: a conversion that fails on the second write has then cost the user nothing, and
  the half-done pair is said in the toast (`moved to Quick Launch — but the bookmark stayed: …`)
  rather than swallowed. *And `Ok` is not that sentence's other half: `remove_favourite` normalises
  what it is handed and compares that against the stored key, so a row the migration (or a hand-edit)
  wrote as `/x/` outlives `remove_favourite("/x/")` with an `Ok` and no byte changed. The fact is the
  length of `favourites()` before and after — the same reading the launcher → bookmark direction
  already made of the dedup — and `a_bookmark_the_engine_cannot_match_is_said_to_have_stayed` is the
  row that ends up in both lists and hears about it.*
* Quick Launch → BOOKMARKS: `add_favourite(path)` (which dedupes and keeps Go's label-less shape),
  then `remove_quick_launch(id)`. The custom icon is dropped — that is the one lossy direction, and the
  toast says so (`moved to Bookmarks — its icon was left behind` or, if the path is already a
  bookmark, refuse and leave the row, because removing it would take the user's row away for nothing).
  *Departures: `add_favourite` answers the list whether or not it added anything, so "did the
  bookmark list grow?" is a length compared before and after — no change to `zenman-core` was needed
  or made. The refusal is `not moved — that path is already bookmarked`, and it writes nothing to
  either list. A row whose path the engine will not accept as a bookmark — a bare `firefox` looked up
  on `PATH` is the ordinary one — gets the engine's refusal and keeps its row, which is the same
  answer in a different sentence.*
* PLACES and MOUNTED DRIVES are fixed lists: they highlight nothing and accept nothing. *As written,
  and enforced by which rects exist: `RowSlots` records a band for the two user sections only, so a
  fixed list has nothing for the hit-test to answer from.*
* The right drawer's Custom Actions list reorders by grip only. A drop from the left drawer into the
  right one is not implemented: the two drawers can be docked/auto-hidden independently, and an
  action is a command line plus role pattern rather than a program path, so the conversion would
  invent a `command` the user did not write. *As written, and the refusal is geometric: `RowKey::Action`
  has no `section()`, so the left drawer draws no target for a row in flight from the right one even
  when both are docked (`RowKey::section` is the one mapping that answers both "may this row leave"
  and "may it land here").*
* A quick-launch row pointing at a directory converts to a bookmark happily (a folder bookmark is
  what it is); a bookmark of a file converts to a quick launch that opens with the desktop.

*Added on top of this text:*

* **The target is a `DropSlot`, not a new type**: `DropSlot::Into(DrawerSection)`, so the one value
  that already means "where the release landed" carries both kinds of answer, and `MoveRow` gains a
  target it refuses (`ConvertRow` is the command that means it). The hit-test's priority is *a gap in
  the dragged row's own list*, then *the other section's band*, then `End`, then nothing.
  *Departure, and it is the difference between a reorder and a lost row:* the band is **two rects**,
  not one — `SectionBand { paint, hit }`. `paint` is the rect this text described (header top to the
  last thing drawn), because the picture a user aims at is the list they can see, title and all;
  `hit` starts at the header's **bottom**, because a header is §2's fold control and the strip of
  drawer between one and the list above it is where "drop it at the end of *my* list" is aimed.
  `RowSlots::end_reach` cuts `End`'s 1.5 rows (60 px) at that same line, so the two areas are
  disjoint and the order of the rules only decides the boundary pixel. Once, in the shipped tokens
  (`row_height` 40, `drawer_row_gap` 5, `drawer_section_top` 15, `section_height` 23): a Quick Launch
  list whose last row ends at **y = 429** with BOOKMARKS below it puts that section's header at
  429 + 5 + 15 = 449, running to 449 + 23 = **472** — so `End` answers **429…472 (43 px)** and the
  conversion starts at 472, where the other list's *rows* start. Before the cut the band began at the
  header's top (449), `End` was left with 20 px, and a release 21 px past the tail rebuilt the
  launcher as a bookmark and threw away the name and the icon the user had chosen. A list with
  nothing recorded under its tail — the bookmarks, with MOUNTED DRIVES below them — keeps the whole
  60 px, and so does a list the drawer never draws a band for at all.
  `a_drop_well_past_the_tail_still_ends_the_list_it_left` (+25, reorders, converts nothing, says
  nothing), `a_drop_one_point_past_the_end_limit_converts` (the boundary +1, converts) and
  `a_drop_past_the_last_row_moves_the_row_last` (+10, the case that always worked) are the three
  points of the line.
* **The affordance is two-state**: the candidate band wears a tinted outline (`Tokens::selected_row_border`,
  the accent at 30 %) for the whole drag and `drag_drop::paint_drop_target`'s opaque accent the moment
  the pointer is on it; the gap bar is not drawn while the pointer is inside the band. The faint state
  was kept because the pixels said so — 223 tinted points on the band's top edge against 221 opaque
  ones when aimed, and the two are distinguishable by one number (`blue_lead`, in the test).
  Snapshot `27-row-convert.png` is the aimed frame; `26-row-drag.png` stays the bar.
  *Departure, from the two rects above:* the aimed state is now won by pointing at the other list's
  **rows**, not at its title, so `27-row-convert` parks the pointer on a row. Nothing else about
  either frame moved: the outline is still painted on `paint`, which is the rect §13 always drew.
* **The destination unfolds**, exactly as the `+` and Save already do: a row the user just moved into
  a folded section is a row they meant to see.
* **The grip's tooltip grew its second verb** — `"Drag to reorder · drop on the other list to move it
  there"` — the promise §12 refused to make until now. The a11y name stays `move <label>`.

## 14. Verification (part 2)

* core: id minting on load (including that an id-less file still validates and saves, and — since
  the review — that a file whose rows were *copied* comes back with one id per row and the three
  id-addressed operations then hit the row they were aimed at), unknown-id
  refusals, `reorder_quick_launch`/`reorder_bookmarks` "forgotten rows go last", `which` on a stub PATH
  (unix + the windows `PATHEXT` injectable half, whose relative-entry case is now a test of its own),
  `resolve_program`'s four answers (absolute, `~`,
  bare name found, bare name not found, separator-but-relative refused).
* ui (the §12 half, **shipped**): a new `tests/row_drag.rs` — grip hover-revealed and *painted*
  (the pixel probe of part 1 Fix 7c, generalised into `tests/common/mod.rs` because the a11y node of a
  reserved slot exists in every frame and cannot tell revealed from reserved), a real pointer drag
  reordering the quick rows with the order surviving a re-read of `config.json`, the same for
  bookmarks and custom actions, a `End` drop, a release outside the row list cancelling with the
  shell letting go of the row, a place row proven to have no grip and no `move` node, a drop pointed
  at another list moving nothing, and `MoveRow`/`BeginRowDrag` through `run_side_panel_command` for
  the target-math cases. Snapshots: `25-quick-launch.png` re-rendered (the hovered row now shows the
  grip) and a new `26-row-drag.png` — the pointer *held* on a grip over the gap under its neighbour,
  with the drop bar painted (`Harness::render()` paints the pass the last frame produced and runs no
  frame of its own, so a held button survives the render). `06`/`07` re-rendered byte-identical:
  those scenes' sessions hold no bookmarks and no custom actions, so nothing in them is draggable.
* ui (the §13 half, **shipped**): real-pointer drags of a bookmark onto QUICK LAUNCH (the bookmark
  leaves, the launcher arrives named and pathed, the folded destination unfolds, and the pair survives
  a re-read of `config.json`) and of a quick row onto BOOKMARKS (the reverse, the launcher's own path in
  the bookmark); the already-bookmarked refusal, proven to leave **both** lists and the file untouched;
  the icon wording, both ways; a labelled bookmark keeping its label and an unlabelled one taking
  `bookmark_label`; PLACES and MOUNTED DRIVES proven to accept nothing; an action row dropped into the
  left drawer from the docked right one proven to move nothing; a drop on a row of the dragged row's own
  list proven to reorder rather than convert; `ConvertRow` through `run_side_panel_command` for the
  write-order, the gone-row and the label cases; and one pixel probe of the target outline — aimed, and
  the same band holding the faint hint while the pointer is elsewhere. Snapshots: `27-row-convert.png`,
  the bookmark held over the outlined section (`26-row-drag.png` still holds the bar, and the two
  artefacts are distinguishable by where their accent pixels are: one 3 px line at y 473-475, one box
  enclosing y 361-433).
* gates: `cargo test -p zenman-core`, `cargo test -p zenman-ui`, `cargo xtask assets`, then
  `cargo xtask ci`.
* *Added after the review of the §12/§13 half*, the cases it found untested: the band under a list,
  from both sides (`a_drop_well_past_the_tail_still_ends_the_list_it_left` releases 25 px past the
  tail and asserts the reorder, both lists and the silence; `a_drop_one_point_past_the_end_limit_converts`
  releases one point past the line and asserts the conversion); the grip click proven not to launch,
  not to hand the path to the desktop, not to move the pane and not to fold a section; the
  gone-row drop played in the order the frame can produce it (grip down, row removed, release); a
  bookmark stored under a spelling `normalize` rewrites, proven to be *said* rather than announced as
  a clean move; a `config.json` with two rows sharing an id, booted through the file, clicking the
  second row and launching the second program; and the card's program shapes (`bin/x` inline and
  refused, `/usr/bin/x`, `~/bin/tool` and `firefox` saved).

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

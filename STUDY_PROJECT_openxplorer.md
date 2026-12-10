# STUDY: OpenXplorer (AKolenda/openxplorer) vs zen-man-rs

Analyzed at `github.com/AKolenda/openxplorer` HEAD (version 2.1.1, changelog head 2026-12-09), cloned to `/tmp/openxplorer`.
Screenshots reviewed: `.scratch/study_openxplorer/{main_ui,settings,context_menu,context_menu_extended,detail-preview_bar}.png`.
Classifications below are grounded in three read-only sweeps: their docs (`docs/*.md`, 23 files), their native Rust source (`native/crates/{ox-app,ox-core}`, ~516 kLOC incl. tests), and our own source (`crates/`, `apps/`) verified line-by-line rather than from `PROJECT_OVERVIEW.md` alone.

---

## 1. What OpenXplorer is

OpenXplorer is a **Windows 11 File Explorer reproduction for Linux**, not a general file manager with a Windows skin. Version 2.x is a native GTK 4 / Rust application (`ox-app` UI crate + `ox-core` engine crate, 25 modules) that replaced a Python/WebKitGTK 1.x app; `apps/web` is only the Next.js marketing and documentation site and carries no product logic. Its scope is broad and deliberately deep: local files plus SMB/SFTP/FTP/WebDAV/NFS/MTP/GNOME-Online-Accounts locations, ZIP/TAR/7z/RAR/ISO browse **and** edit, a Windows-shaped transfer engine with pause / throttle / verify / crash-journaled resume, Previous Versions from NAS snapshots, undo, a real Recycle Bin, thumbnails and previews executed in sandboxed child processes, an SQLite FTS5 filename index, and a nine-category searchable Settings page that opens as a tab. Quality signals are unusually high: 824 machine-checked feature-parity items, 749 of them marked covered by real tests, published benchmarks with disclosed methodology, and documentation that repeatedly cites "measured in Windows 11 build 26200" instead of guessing. The cost of that posture is visible too — 516 kLOC with roughly 40 % tests, and their own `native/BACKLOG.md` still lists 70 open parity items plus an unpaid bill of real-hardware acceptance tests (non-maintainer SMB servers, MTP phones, fractional scaling, Orca).

**Framing for us:** it is a *desktop-integration* product with a Windows-shaped feature surface; we are a *paned workbench* whose currency is tabs, tab groups, workspaces and measured folder sizes. Most of their headline breadth (network protocols, file-dialog hijack, Recycle Bin UI) is the wrong shape for us. What is genuinely worth taking is a small set of well-specified mechanics — the settings-page data model, the searchable/rebindable command registry, the compact context-menu command row, the group-by bucket tables, and the throttle/verify/pause primitives — plus one **process** idea (the parity ledger discipline) that we are 80 % of the way to already.

---

## 2. Architecture comparison

```mermaid
graph LR
  subgraph OX [OpenXplorer]
    direction TB
    OXC[ox-core engine<br/>settings ops transfer search<br/>archive network versions sizes] --> OXM[(SQLite index<br/>+ settings.json<br/>+ transfer journal)]
    OXA[ox-app GTK4<br/>window/ 174 files<br/>folder_view/ settings_page/<br/>thumbnails/ picture_guard/] --> OXC
    OXA -.bwrap child proc.-> TH[thumbnailers /<br/>picture decoders /<br/>LibreOffice]
    OXR[parity/features.toml<br/>824 items, checked by check.py]
  end

  subgraph ZM [zen-man-rs]
    direction TB
    ZC[zenman-core headless<br/>dirs ops archive index<br/>history jobs platform] --> ZDB[(SQLite index<br/>+ ZenConfig JSON<br/>+ ZMLG action.log)]
    ZU[zenman-ui egui immediate<br/>app.rs 5.1k LOC state.rs 3.1k<br/>panels/ dialogs/ menus/] --> ZC
    ZB[apps/zenman<br/>GPU ladder, single instance,<br/>portable mode, i18n build] --> ZU
    ZX[xtask ci<br/>Go-golden contracts, parity ledger,<br/>source guards, kittest snapshots]
  end

  OX -. same problem shape .- ZM
  style TH fill:#333,color:#fff
```

Immediate-mode vs retained is the single biggest portability question, and it cuts both ways. Their widget-tree assumptions (`shown_text()` walking child labels to build the search index, `TreeListStore` sections, `GtkPopover` submenu triangles) do not transfer at all; but their *pure layers* — `ox-core/src/grouping.rs`, `transfer/throttle.rs`, `transfer/journal.rs`, `settings/windows_mode.rs`, `versions/snapshot_date.rs`, `parity/` — are ordinary data and arithmetic and port almost 1:1. Everything I recommend below is drawn from that pure half or from a spec that can be re-implemented in egui without importing their architecture.

```mermaid
graph TD
  A[Their 516 kLOC] --> B{Pure Rust<br/>portable?}
  B -->|yes| C[grouping buckets, throttle,<br/>journal schema, verify rules,<br/>snapshot-name parser,<br/>settings registry, parity ledger]
  B -->|no| D[GtkPopover geometry, CSS,<br/>ListModel/TreeListStore,<br/>Gio action groups, .ui templates]
  C --> E[Take the spec, write egui]
  D --> F[Leave alone]
```

---

## 3. Feature comparison

Legend — **OURS-BETTER** we have it and it is stronger; **COMPARABLE** we have it at parity; **THEIRS-BETTER** we have something but theirs is concretely better; **LACKING** we do not have it; **REJECT** they have it, we should not.

### 3.1 Navigation, panes, tabs, windows

| Their feature | Ours | Class |
|---|---|---|
| Split view (2 panes/tab), toggleable off | Real docking tree, 2/3/4 panes, persistent (`dock.rs`, `dock_content.rs`) | **OURS-BETTER** |
| Tabs: reorder, duplicate, close-other/right, reopen last closed, overflow arrows, lazy load | Tab strip with scroll viewport, reveal, hover-path tooltips, duplicate/close (`tab_bar.rs`) | COMPARABLE |
| Tab drag **out to a new window** and **into another window**, acknowledged handshake, payload validation | Drag reorders within a pane and moves between groups only; `TabDrag {slot,id}` and `end_tab_drag` returns when `drag.slot != slot` (`app.rs`) | LACKING |
| Named **tab sessions** (≤50, `tab-sessions.json`) + "Reopen my tabs" | Named workspaces saving panes, tabs, groups, colours, folds, layout, dock snapshot, with autosave and boot restore (`header.rs`, `services/workspaces.rs`) | **OURS-BETTER** |
| Breadcrumb per-ancestor popup, `«` folding, F4 history dropdown, address edit accepting UNC/URI/relative/web | Width-aware crumb planning for host *and* archive paths (`breadcrumb.rs`) | COMPARABLE |
| Folder **tree** in the nav pane (F7), hidden-folder option, follows active folder | None — left drawer is Places / Quick Launch / Bookmarks / Drives (`state.rs` `DrawerSection`) | LACKING |
| Per-tab Back/Forward naming the target, scroll + current item restored | Back/Forward present (`GoUp`, history) | COMPARABLE [UNCERTAIN whether scroll position and the selected row are restored on Back] |
| Nav pane shows Recent files / Recent locations / Recycle Bin as places | Not present | REJECT (desktop-owned history; see §5) |
| Drives with capacity bar in the tree, This PC page with tiles | `widgets/disk_meter.rs` bars in the Mounted Drives drawer section + header + dock content | COMPARABLE |
| Middle-click folder → background tab | Not found | LACKING (small) |
| "Drive disappears / becomes read-only while you are in it" notices | Tab whose store vanished falls back; read-only notice not verified | THEIRS-BETTER (edge case they documented and handled; ours unverified) |

### 3.2 Views, columns, density

| Their feature | Ours | Class |
|---|---|---|
| Details, List, 4 icon sizes, Tiles, Content (`Ctrl+Shift+1..8`) | List (columned) + Grid, F3 toggle; recursive FlatMode off/mixed/no-folders/grouped/SizeTree | COMPARABLE for the modes that matter |
| Column resize (drag, auto-fit, "Size all columns"), show/hide columns, Choose Details dialog | `ColumnWidths` exists in config but has **no UI**; 4 fixed columns, no resize, no toggle (`file_pane.rs`) | THEIRS-BETTER |
| **Group by** Name ranges / Date / Type / Size / "Same as sort", collapsible headings, separate from sort, per-folder persisted | None — `FlatMode::Grouped` groups a recursive listing by *parent folder*, which is a different thing; tab groups organize tabs, not files | LACKING |
| Compact view (measured 21 px rows etc.) | No density option | LACKING (cheap) |
| Per-folder view memory + Apply to Folders | View mode is per *tab* (`Tab.view`) | REJECT as theirs is framed — our workspaces are the answer (§5) |
| Text size 80–200 %, `Ctrl +/-/0`, live in all windows | `zoom.rs` 20–500 %, chords, persisted, app-menu row | **OURS-BETTER** |
| Status bar: counts, type-ahead echo, "Not updated live" | counts + size, job progress, Saved pill, amber "N items in action" | COMPARABLE (theirs has the live-update warning) |
| Gallery view: justified photo rows, EXIF-dated, month heading, **date scrubber**, live insert/delete | Nothing | REJECT (§5) |
| Trash view with Original location / Date deleted columns | We write to the OS trash (`DeleteStrategy::Trash`) but never list it | LACKING, partially worth it (§4.7) |
| Colour tags, item check boxes, Git status/branch badges | None | see §5 — Git badges are the only keeper of the three |

### 3.3 Selection, renaming, creation

| Their feature | Ours | Class |
|---|---|---|
| Click / Ctrl / Shift+click with anchor, invert, select-all/none, "Select items matching…" | `SelKind::{Single,Add,Drop,Range,RangeAdd}` (`virtual_list.rs`), Select All/None/Invert commands | COMPARABLE (pattern-select missing) |
| **Rubber-band** drag-select, including from a Details row's empty tail and from Date/Type/Size cells | None — grep `rubber|marquee|box_select` finds nothing; the "band" in `file_pane.rs` is the context-menu background band | LACKING |
| Type-ahead 1 s prefix, Unicode-normalised, wraps, status-bar echo, reveals off-screen rows | `typing.rs`: bare letters, three tiers prefix → word-start → substring, cyclic from cursor, timeout | **OURS-BETTER** (three tiers beat prefix-only) |
| Filter bar (their "search filter bar" is a different, weaker thing) | `Ctrl+I` filter over loaded rows, two Escape rungs | COMPARABLE |
| Inline rename with base name selected, illegal-char balloon, extension-change confirm, taken-name numbered suggestion, Tab to next row's rename, slow second-click renames | Inline `RenameEditor`, F2, in-cell | THEIRS-BETTER: no extension-change confirm, no illegal-char guard, no collision suggestion |
| Multi-select F2 → numbered rename + "Rename items…" with `#` padding + Bulk Rename dialog `{name} {ext} {n} {n:03} {date:fmt}`, find/replace literal or regex, 5 case modes, live conflict marking, one Undo | `dialogs/batch_rename.rs` + `ops/batch_rename.rs`: literal/regex find-replace, ignore case, `[n]`/`[n:W]` counter with start/step, include-ext toggle, live preview table with `RowStatus` collisions | COMPARABLE; theirs adds `{date}` tokens and case modes, ours has no per-rule live invalid marking verified |
| New: Folder, Shortcut (wizard), Bitmap, Text Document, Zip folder, office types when installed, `~/Templates` with subfolder submenus | New File, New Folder | THEIRS-BETTER (small) |
| Duplicate in place ("- Copy"), Create shortcut, Show target, "Problem with Shortcut" | None found (Windows `create_shortcut` returns `Unsupported`) | LACKING (small) |
| Undoable journal covering copy/move/rename/batch-rename/new/duplicate/trash/drops, redo (`Ctrl+Shift+Z`) | `history/revert.rs` reverts paste-copy, paste-move, rename, mkdir, paste-link, touch. **No redo.** Delete/trash is *not* in `revert.rs` (grep found no Delete/Trash arm) | THEIRS-BETTER |

### 3.4 Context menus and command bar

| Their feature | Ours | Class |
|---|---|---|
| Windows 11 **compact menu**: top icon strip Cut/Copy/(Paste)/Rename/Share/Delete with labels under the glyphs, sits nearest the pointer, flips to the bottom when the menu opens upward, tri-state setting | Grouped list `Vec<Vec<MenuSpec>>` with per-row icons, separators between groups (`menus/mod.rs`) | LACKING — the geometry idea is good, see §4.4 |
| Classic menu behind "Show more options", styled like Win11 (Open bold, no shortcut text, glyphs only where Windows shows them), `Shift+right-click` = classic | One menu shape; chord hints always shown; `MenuSpec::paired` puts `Execute` beside `Execute (sandbox)` | COMPARABLE, arguably **OURS-BETTER** (chord hints on-screen beat Win11's hidden keys) |
| Submenus on 400 ms hover with the "pointer heading toward the open submenu keeps it open" triangle rule; flip side at screen edge | No submenus at all in the context menu (`menus/mod.rs` is flat groups; nav bar has an overflow button) | LACKING (needed *if* we grow menus) |
| Service actions: import KDE `.desktop` service menus + Nautilus scripts, with a Configure dialog | **Custom Actions**: typed editor, `{token}` substitution, role/glob predicates, live per-row verdicts, own icon, appears in menus *and* right drawer (`services/actions.rs`, `dialogs/action_editor.rs`) | **OURS-BETTER** as a feature; they win only on importing an existing ecosystem |
| Command bar: New/Cut/Copy/Paste/Rename/Share/Delete + Sort + View + `…` overflow that folds right-to-left at narrow widths, context-aware rows ("Set as background", "Rotate left/right") | Ribbon of icon buttons in `nav_bar.rs` folded behind one overflow button when narrow | COMPARABLE |
| Menu command list is a **live enabled-action registry** shared by menus, palette and shortcut window | `Command` enum (61 variants) with `label()`, chords, and `MenuSpec::enabled(&MenuContext)` predicate — already the same shape | COMPARABLE — this is the asset the palette would sit on |

### 3.5 Keyboard, palette, discoverability

| Their feature | Ours | Class |
|---|---|---|
| **Command palette** `Ctrl+Shift+P`: fuzzy over every currently-enabled command + recent folders + pins, path completion, Tab completes, Enter runs | None. `switcher.rs` cycles tabs/groups; `quick_find.rs` searches names | LACKING — §4.3 |
| **Rebindable shortcuts**: per-command Change…/Reset/Reset all, conflict refusal, text-editor keys protected, live across windows, ≤200 stored | `keymap.rs` builds from a `const TABLE`; doc at `keymap.rs:686` explicitly notes "user-editable bindings are not on the plan's menu" | LACKING — §4.2 |
| Keyboard-shortcuts window (`Ctrl+?`) searchable by name **or by keys typed any way** | None | LACKING — §4.2 |
| Exhaustive Windows key set (F6 region cycling, `Ctrl+1..9`, keypad `+ - *`, `Alt+P`, `Ctrl+E/D`, F11) | ~60 chords covering browse/edit/view/tabs/jobs | COMPARABLE |
| Toggle to strip all non-Windows extra keys | n/a | REJECT (we are not a Windows clone) |

### 3.6 Settings

| Their feature | Ours | Class |
|---|---|---|
| **Settings as a tab** (`ox:settings`), reused if open, file keys inert inside it, "Back to files" closes or navigates home | None. No settings dialog, page, or menu entry exists; every tunable is hand-edited in `config.json` (`rg settings` in `panels/app_menu.rs` finds only the craft-settings store) | LACKING — **§4.1, top gap** |
| 9 categories + 4 subpages, folded groups, row = title + description + control | n/a | LACKING |
| **Search across every setting**: tokenised, one-word synonyms grouped and stemmed as phrases, two-pass (names-only then with details), match count, Enter jumps and focuses, accent bar on hits | n/a | LACKING |
| ~141 rows, each carrying hidden `keywords` for search | `ZenConfig` has ~14 tunables + bookmarks/quick-launch/workspaces/custom-actions, of which only zoom has UI | LACKING |
| "Pure Windows mode": a **78-line registry** (`like_windows!`) + snapshot/restore so turning it off gives you your own values back verbatim; tri-state On/Off/Custom | n/a | REJECT the Windows preset, **KEEP the mechanism** (§4.1 note) |
| Settings concurrency: `flock` + per-key merge so two windows never clobber each other; whitelist-only bounded keys; corrupt/symlinked/oversized file degrades to defaults with a toast | `config_boot.rs` already does repair-or-preserve + corrupt-file handling; `craft-settings` backs dock/tab state | COMPARABLE, theirs adds cross-window merge |
| Export / Import settings file | None | LACKING (small) |

### 3.7 Search

| Their feature | Ours | Class |
|---|---|---|
| Three engines: current-listing filter, live recursive walk, SQLite FTS5 filename index (trigram + substring fallback) | Filter bar (`Ctrl+I`), live budgeted walk (`search_live.rs`), FTS5 index (`search_index.rs`), Search Manager dialog for index control | **OURS-BETTER / COMPARABLE** — same shape, ours is uncapped-live vs their 500-result cap |
| **Content search** (names + contents, ≤16 MiB text files sniffed by NUL in first 8 KiB, local only, live, no content index) | None — both our engines index/scan **names only** (`rg content.search|full.text` in `services/`: no hits) | LACKING — §4.8 |
| Windows AQS: `kind:` `datemodified:` `size:` `ext:` `name:` operators, quoted phrases, `AND/OR/NOT`, parens, date ranges | `ext:`, `in:`, `type:` only, rendered as pills in Search Manager | THEIRS-BETTER (but the Boolean half is not worth it — §4.9) |
| Matched words highlighted yellow in results | Search Manager result rows: not verified | THEIRS-BETTER (trivial fix) |
| Index hygiene: one index-owner process across windows, WAL so scans never block queries, 1 M entries/root, 500 shown with a setting to lift, tags Pinned/Frequent, auto-index of pins and of frequently-opened folders (7-day decay) | Index exists with rebuild controls; no auto-indexing heuristics found | COMPARABLE core, THEIRS-BETTER ergonomics |
| Measured numbers published: full walk of 100 000 files for a never-matching word 1 376 ms; "report" first-500 in 330 ms; **3.9 ms from the cache** | We have perf frame tests but no published search benchmark | LACKING (process, see §4.10) |

### 3.8 Archives

| Their feature | Ours | Class |
|---|---|---|
| Browse ZIP / TAR(+gz/bz2/xz/zst) / 7z / RAR / ISO like folders | ZIP, 7z, RAR(feature-gated no-op) via `archive/vfs.rs` manifest; **no TAR, no ISO** | THEIRS-BETTER |
| **Create** archives: Compress to ZIP/7z/TAR + level options | None — extraction is the only write path (`archive/extract.rs:1`) | LACKING — §4.6 |
| Edit in place: add/rename/remove members (2.1.0) | None | LACKING |
| Extract all dialog with de-nesting, password prompt, path-traversal + link/device/FIFO refusal, file-count ⓘ | `dialogs/extract.rs` with progress + cancel; safety checks present | COMPARABLE |
| Password prompt on encrypted ZIP / 7z | Detection only: `ArchiveError::Encrypted` returned, no prompt UI | THEIRS-BETTER |
| Archive listing cap 5 000, unsafe members hidden and counted | Cap present via `limits.rs` (value not verified) | COMPARABLE |

### 3.9 File operations, jobs, safety

| Their feature | Ours | Class |
|---|---|---|
| Progress window per job group with clickable folder links, title "44% complete", appears after 1 s | Job progress routed to toasts + status bar (`jobs_ui.rs`) — no dedicated window | COMPARABLE (theirs is nicer; a modeless job drawer would be better for us) |
| **Pause/Resume** per job, caution-coloured repaint, cancel wins over pause | `CancelToken` only; grep `pause|resume` in `jobs.rs`: nothing | LACKING — §4.5 |
| **Speed graph** (72 px, gridlines, done shading, current-speed line), 3 s rate window, 250 ms settle | Rate shown as a text fraction; no graph | LACKING (small) |
| **Bandwidth throttle** 10/25/50/100/250 MB/s, token bucket shared across concurrent copies, ¼ s burst cap, negative-token debt, 50 ms wait slices | None | LACKING — §4.5 |
| **Verification**: Quick (size + mtime within 2 s for FAT) / Full (BLAKE3 source vs read-back), failed copy never published | None | LACKING — §4.5 |
| **Transfer journal** with `flock` liveness proof + `.part` byte-offset resume across reboot; resume gated on a 64 KiB pre-offset BLAKE3 match in *both* files | None | REJECT (§5) — the honest version of this is a lot of staging machinery our ops layer does not have |
| Conflict: Replace / Skip / **Compare info for both files** side-by-side window with thumbnails and per-side "check all", keep-both numbering, folder merges silent, replaced file routed through Recycle Bin so Undo restores it | `dialogs/confirm.rs` Skip/Rename/Overwrite/Cancel with a per-operation apply-to-all decision (`app.rs:4621`) | THEIRS-BETTER |
| Per-item failure dialog: Access Denied / Destination Denied / In Use / Not Found / inside-source, Try Again / Skip / Cancel / "Do this for all", disk-full with bytes needed, one unreadable file no longer aborts a paste | Per-item outcomes exist in core (`DeleteOutcome::Failed`, `PasteOutcome`); recovery UI not present | THEIRS-BETTER |
| Concurrent job cap | 8 (`limits.rs:68`) vs their 4 | COMPARABLE |
| Free-space pre-check + mid-copy notice | Not verified | THEIRS-BETTER [UNCERTAIN — I did not find a `statvfs` call on the paste path] |
| Refuses copy into own descendant, whole-drive copy becomes a shortcut, symlinks as links, special files skipped | Descendant refusal present; special-file handling in ops | COMPARABLE |
| Clipboard publishes **file URIs + plain-text paths** so paste-into-terminal works; KDE cut format; survives last window; paste an image → new file | `ops/clipboard.rs` publishes `file://` URI list for host paths only; archive members never published; no text fallback | THEIRS-BETTER (the plain-text half is a 20-line fix) |
| Cut dims rows | `SelectionState::Cut` dims text and icon | COMPARABLE |
| Drag files out to other apps with `→ Move to X` / `+ Copy to X` labels; right-button drag menu (Copy here / Move here / Create shortcuts); drop onto a program runs it | Internal drag payload, mode from modifiers, ghost painting (`drag_drop.rs`); cross-application drag not implemented | LACKING |
| Refuses to run as root, `admin://` after explicit confirm, `pkexec` delete helper walking pinned dirfds, refuses elevation when any component is group-writable | **Launch sandbox** with `unshare` namespaces and a measured capability probe; `Execute` vs `Execute (sandbox)` paired menu rows (`ops/launch.rs`) | **OURS-BETTER** for our threat model (§5 on elevation) |
| Snapshot locations write-guarded for every path including terminal cwd and Open-with | No concept of a protected path | LACKING — §4.11, cheap safety win |
| Self-update from GitHub + passwordless `apt-get` via sudoers drop-in | None | REJECT (§5) |

### 3.10 Previews, thumbnails, metadata

| Their feature | Ours | Class |
|---|---|---|
| **Thumbnails** in list/grid with freedesktop cache (`~/.cache/thumbnails`), tEXt-key validation without decoding, failure records, renames carry the thumbnail | None — `icons.rs::icon_for` returns an SVG glyph *name*; no image bytes are ever loaded | LACKING — §4.12 |
| **Details pane** (Alt+Shift+P): big preview, name, Share, metadata rows, Properties button, resizable | Right drawer shows Custom Actions only; Properties is a modal card | LACKING |
| **Preview pane** (Alt+P): text/code/PDF/office/video, in sandboxed helpers | None | LACKING (scoped version only, §4.12) |
| Quick preview with `Space` (2.1.0) | None | COMPARABLE with the scoped pane |
| EXIF / video / audio metadata in Details and Properties (read off-thread, 10 s give-up) | `dialogs/properties.rs` shows entry fields + warm size; no metadata parsing | THEIRS-BETTER |
| Properties tabs incl. Security (perms in Windows words), **Checksums MD5/SHA1/SHA256/SHA512 with copy + paste-to-verify**, Hardware, Shortcut | Properties for host + archive members, warm size, chmod command exists | THEIRS-BETTER — checksums are cheap and fit our audience (§4.13) |
| **Calculate folder size** on a worker with progress + cancel, honest incomplete-coverage reporting | `FolderSize` command + hold-right-click measurement + a *whole-tree* Size Tree view mode with incremental measurement (`panels/size_tree.rs`, `docs/size-tree-design.md`) | **OURS-BETTER** |
| "Analyze disk usage" window with list + **squarified treemap** (2.1.0) | Size Tree is the same information as a foldable biggest-first tree | COMPARABLE, treemap is a viz we could add over the same data |
| Process-isolated decoders (`--ox-decode-picture` re-exec), thumbnailers in bubblewrap with `RLIMIT_DATA`/`FSIZE`/`NPROC`, `systemd-run` CPU quota, nice 10, kill-by-group; header-only pixel cap (64 MP / 16k JPEG) before any decode | `crash_guard::guard` per logic pass, panic hook, GPU fallback ladder | see §4.12 — we need the **caps and timeouts**, not the sandbox |
| Image dimensions shown from the file header without decoding | None | LACKING (trivial, useful in Details column) |

### 3.11 Network / remote

| Their feature | Ours | Class |
|---|---|---|
| SMB, SFTP, FTP/FTPS, WebDAV, NFS, MTP/PTP, GNOME Online Accounts, `admin://` | Local FS only; `path.rs` deliberately rejects remote-host URI forms; the only `sshfs` mention is a mount-table test fixture | LACKING → **REJECT as a feature, adopt the transparency argument** (§5) |
| Map network drive with a letter, saved shares under This PC, reconnect-on-open | Mounted drives appear in the drawer from `/media` `/mnt` scan | COMPARABLE on Linux (a CIFS/NFS mount is already a directory for us) |
| Sign-in dialog with keyring storage, domain\user, per-server reuse, no prompts during discovery | No credential store | REJECT with the network layer |
| Previous Versions: SMB `FSCTL_SRV_ENUMERATE_SNAPSHOTS` via a hand-written pure-Rust client, `.snapshot`/`.zfs/snapshot`/Snapper collections, name-derived dates only, amber-marked read-only tabs | None | see §4.11 — take the *read-only guard*, skip the browser |
| Open in Terminal (14 known terminals, `xdg-terminal-exec`, literal argv/cwd, never a shell string) | `Command` has no terminal action found; `docs/quick-launch-plan.md` covers running programs | THEIRS-BETTER (small, and their "no shell evaluation" rule is exactly our `launch.rs` discipline) |

### 3.12 Platform integration, packaging, i18n, process

| Their feature | Ours | Class |
|---|---|---|
| Make itself the default file manager; FileManager1 D-Bus service; hijack other apps' Open/Save dialogs (incl. GTK3/KDE portals); Brave download-folder sync; Super+E on KDE | None | REJECT (§5) |
| `.deb` / RPM / Arch / signed Flatpak repo / AppImage + in-app update | `scripts/build.sh` (`--dist`), `--install-desktop-entry`, `make-app-bundle.sh`, portable mode (`portable.dat` → `<exe>/data`) | COMPARABLE, ours has portable mode which they lack |
| i18n: gettext, ~14 languages | Build-script catalog from `i18n/*.json`; **only `en.json` exists**; `ZenConfig.language` has no UI | THEIRS-BETTER in content, COMPARABLE in plumbing |
| Crash policy: log + run-marker + **silently skip tab restore after two abnormal starts** so a poison tab cannot loop-crash | `crash_guard.rs` panic hook + timestamped reports + per-frame guard | THEIRS-BETTER — the loop-breaker is a genuinely good idea we can copy in ~30 lines |
| Single instance with D-Bus activation, CLI `--settings --split --select --windows --restart --check --diagnose` | Unix-socket claim-or-focus forwarding targets (`single_instance.rs`, 718 LOC), CLI targets/URIs | COMPARABLE |
| Public benchmarks regenerated by `native/tools/bench.py` (first frame 203 ms, 100 000-file listing 1 198 ms / 364 MiB RSS, name search 900 ms live vs 3.9 ms cached) | `tests/perf_frame.rs` frame-time guard; no published numbers | THEIRS-BETTER (process) |
| **Parity ledger**: `native/parity/features.toml`, 824 items with permanent ids, `behaviour` written precisely enough to test, citations to source *at a git tag*, `native: done` **refused unless a real non-ignored test carries `/// parity: ID`**, `n-a` refused without a written reason, `check.py` prints a per-area status table and gates the release | `cargo xtask parity` reports which Go reference files/screens are ported from `docs/parity` baselines (currently screenshot PNGs); `cargo xtask contracts` checks 134 Go goldens | **OURS-COMPARABLE-MECHANISM, THEIRS-BETTER-DISCIPLINE** — §4.10 |
| 4 631 `parity:` marker lines covering 749 distinct ids; 724 done / 31 partial / 39 todo / 30 n-a | kittest suites assert behaviour but are not linked to a feature id | see §4.10 |
| AGPL-3.0-only | Check the licence before reading more of their code than I already have (§6 open question) | see §6 |

---

## 4. Prioritized gaps

Impact is for our users (a keyboard-first, paned, developer-leaning audience), not for parity-with-Windows. Effort is egui/our-architecture effort, not theirs.

### P1 — 4.1 Settings as a page (their strongest borrowable idea) `impact: high` `effort: M-L (~1.5-2 wks)`

Nothing else on this list unblocks as much. Today **14 config tunables have no UI at all** (`theme`, `delete_strategy`, `confirm_delete`, `store_mode`, `show_hidden`, `sort`, `column_widths`, `page_size`, `language`, `history_limit`, `limits`, `autohide`, …) and the only editor is a text file.

Take their *data model*, not their widget code:

```
Row { id, title, help, search_text: Vec<&str>,     # explicit, NOT a widget-tree walk
      group, category, control: Control, visibility: fn(&Prefs)->bool }
Control = Toggle(key) | Choice(key, [(value,label)]) | Number(key, range)
        | PathList(key) | Button(id) | Subpage(key)
Page = [Category { title, lead, icon, groups: [Group { title, folded, rows }] }]
```

Search, condensed from `settings_page/search.rs` + `navigation.rs`:

```
parse(typed): terms = words; glue 2-word synonym phrases first
row.matches(q): EVERY term satisfies
    (literal lowercase substring in title+keywords+control labels+group heading)
    OR (stemmed phrase of the term's synonyms appears in the names field)
two passes: names-only first; if that finds nothing, names+help   # no numeric ranking at all
Enter → focus the first visible row's first sensitive control
```

Their stemming is 15 lines (`ies→y`, `ing`, `ed`, `es`, `s`, drop a final silent `e`, with a `KEEP_WHOLE` blacklist) and a 30-group synonym table; a test asserts no stemmed word appears in two groups. Start with plain substring matching over `search_text` and add synonyms only when users type something we miss.

Project-specific cautions, in priority order:

1. **`config.json` is a byte-compatibility contract.** `cargo xtask contracts` compares our output to 134 Go-captured goldens and `source_guards.rs` bans `std::fs` in the UI. Do **not** add Rust-only settings to `ZenConfig`; put new ones in the `craft-settings` store `persist.rs` already owns, and let the settings page edit `ZenConfig` fields only where the Go schema already has them. This is the single biggest risk in this whole list.
2. Immediate mode makes their `showing_preferences` guard (a flag so *displaying* a value never writes it) unnecessary — the row returns a `Changed` command and `run_command` applies it. That fits our command-enum pattern for free.
3. Reusing an existing tab (their `ox:settings` scan-then-show) has no analogue until we have real multi-window; the cheapest correct answer for v1 is a full-width surface inside the active pane with a `Command::Settings`, file keystrokes suppressed by the same `dock_content` modal frame that dialogs use. Add "it is a tab" when P6 lands.
4. Their **Pure-Windows-mode mechanism** (78-line registry; snapshot current values into `behaveLikeWindows` on first on; restore on off; tri-state On/Off/Custom by diffing) is worth stealing even though the preset is not: it is exactly the shape for a future "Workbench / Minimal / Keyboard-only" profile. Also steal their guarantee test — every registry line must round-trip and change no other line.

*Might not be worth it:* a settings page invites requests for a setting for every behaviour we have hard-coded, which is how projects end up with 146 `Preferences` fields like theirs. Bound it: only expose a knob when a user asks twice, and keep "hidden `limits`" behind an advanced subpage.

### P2 — 4.2 Rebindable keybindings + a searchable shortcut list `impact: high` `effort: M (~1 wk)`

`keymap.rs` is already 80 % of the work: `enum Command` (61 variants) with `label()`, `Chord::parse`/`display`/`matches`, and a `const TABLE`. Missing: an override map `{ Command → Vec<Chord> }` persisted to `craft-settings`, conflict detection, and an editor. Their rules are the spec — `Change…` captures the next keypress, Backspace clears, a key that *types* must carry Ctrl/Alt/Super, a chord another command owns is refused until that owner is cleared, text-editing chords are protected unless the command already had them, `Reset` / `Reset all`, and the new key works everywhere at once. The shortcut window must be searchable by name *and* by keys typed in any order.

This is P2 rather than P1 because it is also the first *client* of the settings page's "Keyboard shortcuts" subpage: do the list (read-only, searchable) inside P1, then the editor on top of it.

*Might not be worth it:* our chord space is small (61 commands, no modal contexts) and our Go-parity default map is deliberate — most users will rebind once, if ever. If we skip the editor, the searchable read-only list alone is still worth half the value.

### P3 — 4.3 Command palette `impact: medium-high` `effort: M (~1 wk)`

We have the two hard ingredients and did not connect them: 61 labelled, chorded commands with an enablement predicate already used by the menus, plus `switcher.rs`, which already solves "held panel, rows, highlight, visible window, pointer answer, commit decides meaning in `app.rs`". A palette is a second driver on that panel plus a matcher.

Their matcher, which is better than substring and cheap (`matcher.rs`, 159 non-test LOC):

```
dp over query i × text j; best[i][j] = score of matching q[0..=i] ending at j
base  = MATCH(16) + bonus(j) − LEADING(1)/skipped-before-first, cap 12
bonus = START 32 at j=0 | WORD_START 24 after [ \s _ . / \ : , ( ) & +] | CAPITAL 20 on lower→Upper step
step  = CONSECUTIVE 20 if adjacent else earlier + GAP(1)/skipped + MATCH + bonus
sort  = (−score, title char count, kind, original index); detail-field hit scores −40
dedupe by target, cap 50 rows; empty query = 5 recents then all commands
```

Port the scoring constants; replace "enumerate enabled Gio actions" with "iterate `Command::ALL` filtered by the same `MenuContext` the menu uses" — that is exactly why the palette will stay honest with the menus. Path-completion branch (`/ ~ file://` prefix → split at last separator, list off-thread, `starts_with`, natural sort, folders get a trailing `/`, `Tab` completes) fits our `list_at` + pending-reveal machinery.

*Might not be worth it:* for a manager whose commands are already on chords and in menus, a palette is partly discoverability theatre, and one more modal surface is one more thing competing with `Ctrl+F`, `Ctrl+I`, `Ctrl+Tab`, `Alt+Z` for the same keys. If we build it, bind it to something we do not already use and make it a thin client — no palette-specific commands.

### P4 — 4.4 Compact context-menu command row `impact: medium` `effort: S-M (~3-4 d)`

The user's call-out, and it is a real improvement — but understand *why* before copying the pixels. The strip is not decoration: it puts the five verbs that dominate file work at a fixed, always-visible, icon-labelled position, and it shortens the eye's path in a menu we already keep growing.

Our model already fits. `menus/mod.rs` returns `Vec<Vec<MenuSpec>>` — outer vec is groups, inner is rows, `MenuSpec` has `icon: Option<Glyph>`, `enabled(&MenuContext)`, `chord(&KeyMap)`. Add a `strip: Vec<MenuSpec>` alongside, computed by the same builder from the same facts, and let the painter choose their behaviour:

```
strip(folder, single) = [Cut, Copy, Paste(shown-while-enabled), Rename, Delete]
strip(file)           = [Cut, Copy, Rename, Delete]
strip(background)     = [Paste]                       # whole strip hidden if nothing to paste
render: drop entries whose action is disabled; if empty, paint no strip
place : nearest the pointer — bottom when the menu opens upward
setting: strip position = auto | always top | always bottom
```

Their Paste is *inserted* on a single folder (there it means Paste-into), not a replacement, and the strip vanishes entirely on empty clipboard. Paint with `icons::paint` + a label under the glyph; the row of five costs ~28 px of height and buys back the need to add a "Copy" to the text list.

*Might not be worth it:* it does not shorten the menu — it duplicates five items in a menu we then have to keep in sync in two places, and it is one more surface for the `paired` Execute/Execute(sandbox) interaction to get wrong. If the strip drifts from the list, users lose trust in both. Mitigation: derive the strip from the same `MenuSpec` values, never from a second table.

### P5 — 4.5 Transfer: pause, throttle, quick verify `impact: medium-high` `effort: M (~1 wk for the three)`

Our jobs are cancel-only (`CancelToken`, `Command::CancelJob`) — no pause, no rate limit, no verification. For a manager people use to move 200 GB onto a USB drive while working, that gap is felt. Their primitives are pure, small, and directly transplantable into `jobs.rs` + `ops/`:

```
pause: AtomicBool polled at chunk boundaries; cancel wins over pause; 50 ms poll
throttle: capacity = max(rate/4, 256 KiB); tokens start at 0 (no start burst)
          reserve(n): tokens += elapsed*rate, clamp; tokens -= n; return −tokens/rate if <0
          wait in 50 ms slices so cancel is immediate
          negative tokens = shared debt, one Arc per engine ⇒ N copies respect one limit
verify Quick : size equal AND mtime within 2 s (FAT granularity), only where dest keeps times
verify Full  : hash source vs read-back-of-destination; a failure NEVER gets its final name
```

Skip their BLAKE3 for v1 (we already have `zip`/hash-adjacent deps to check; any hash is fine) and skip the treemap of their `stream_copy` complexity.

*Might not be worth it:* pause needs a UI that is not a toast, so it drags the "jobs deserve a panel" decision forward; a rate limit is only interesting to network-copy users, whom we do not really have yet (§3.11); and verify contradicts a fast-path `rename`/`sendfile` copy — anything verifying must fall back to our own stream copy, which will look like a regression in raw throughput to whoever benchmarks it. Ship it opt-in and off by default, exactly as they do.

### P6 — 4.6 Create archives + TAR read + password prompt `impact: medium` `effort: S-M`

We can open ZIP/7z but **cannot create any archive**, and cannot open `.tar.gz` at all. "Compress to…" (ZIP now, TAR/gz/bz2/xz next) is a few hundred lines over the deps we already have, and it composes with our existing custom-action/`PaneCommand` plumbing. Wire the *already-returned* `ArchiveError::Encrypted` to our existing `dialogs/prompt.rs` instead of failing silently — that is a bug-shaped gap, not a feature.

*Might not be worth it:* archive writing means conflict policy, path safety on the way *in*, and permission/timestamp semantics — the failure modes are user-data-shaped. And RAR creation is legally off the table (their RAR read is also a licensed-code question — see §6).

### P7 — 4.7 Trash: make it undoable, skip the browser `impact: medium` `effort: S`

We put files in the OS trash (`DeleteStrategy::Trash`, `Env::trash()` on Linux + Windows) but `history/revert.rs` has **no delete/trash arm**, so `Ctrl+Z` on a delete is impossible today, and we show no Recycle Bin. Their own audit says a *browsable* bin is a lot of ceremony for a place most users already have on their desktop. The 80/20: add restore-from-trash to `revert.rs` (the record already knows the origin path; on Linux the trash dir is deterministic), surface it as an "Undo delete" row in the action log, and stop.

*Might not be worth it:* trash paths differ per platform and per mount (`.Trash-$uid` on Linux, `$Recycle.Bin` per volume on Windows), and a half-correct restore is worse than none — it has to fail loudly rather than silently unlink. Also: the `trash` crate does not give us deletion metadata, so we may need to record it ourselves before deleting.

### P8 — 4.8 Content search (live only) `impact: medium` `effort: M-L`

Only if we scope it as they did: **live walk, names + contents, no content index**. Their gate is a good template — regular files, sniff "is this text" as no NUL byte in the first 8 KiB, ≤16 MiB, local only, results persist until they stop matching. Ours would reuse `search_live.rs`'s budget/throttle and a `limits.rs` entry, plus Search Manager's scope pills. The moment someone asks for indexed content search, that is a different, much larger project (index size, secret leakage, invalidation) and we should say no — their docs are explicit that the index stores names only and is not encrypted.

*Might not be worth it:* content grep on a home directory touches GBs and can surface private text into a results list; users with that need have `rg`. Value concentrates in "find the file that mentions this string" — one query per month per user, for a feature that can stall a pane. Budget it hard, default off.

### P9 — 4.9 Small operators, not a query language `impact: medium-low` `effort: S`

Add `size:` (Microsoft's Empty…Gigantic groups), `kind:` and `datemodified:` to our existing `ext:`/`in:`/`type:` pills, and highlight matched words in results. **Stop there.** Their full AQS layer — quoted phrases, uppercase `AND/OR/NOT` with parentheses, `name:~=~<>` operators, `..` ranges, ISO *and* m/d/y dates — is ~1 kLOC of parser plus a permanent "which subset works" documentation burden, and they themselves list seven unparsed constructs in their backlog.

*Might not be worth it:* every operator is a user-visible grammar we must keep honest forever; ours is a workbench, not a desktop search box.

### P10 — 4.10 Feature ledger with test markers (process import) `impact: medium-high` `effort: S-M`

This is the highest value-per-line item in the whole study. Their mechanism: permanent ids (`NAV-001`, never renumbered), a `behaviour` sentence written precisely enough to be testable, citations to source *at a git tag*, and `check.py` refusing `native = "done"` unless some real, non-`#[ignore]` test in the tree carries `/// parity: NAV-001`; `n-a` (the only way to drop something) requires a written reason; two `--gate` flags make it a go/no-go; the checker prints a per-area status table on every run.

We already have the pieces: `xtask parity` walks a Go-reference map, `xtask contracts` checks goldens, and 25 kittest suites assert behaviour that nothing indexes. What we lack is the **edge**: `crates/zenman-ui/tests/tab_groups.rs` proves tab groups work but no artifact says "this suite covers `TAB-004`" or "this is `done` because of that file." Add an area-prefixed id list for *our* feature surface (browse, tabs, groups, workspaces, size-tree, archives, jobs, undo, sandbox…), let `docs/parity` baselines carry status, and extend `xtask parity` to fail on `done` without a marker and on `n-a` without a reason. Their ids being permanent is the load-bearing rule — renumberable ids rot every historical reference.

*Might not be worth it:* 824 rows of bookkeeping is a real maintenance tax and the failure mode is a ledger everyone stops trusting. Keep it coarse — one line per *user-visible feature*, not per behaviour — and only add ids we intend to test.

### Deferred-but-ranked

| # | Gap | Impact | Effort | Why it sits here |
|---|---|---|---|---|
| 11 | **Read-only protected paths** (recognize `.snapshot`, `.zfs/snapshot`, `@GMT-*`, Snapper layout; guard every write path; badge the tab) | medium | S-M | Pure safety, and it is cheap: their `is_conventional_snapshot` is a path-component test that **fails closed** on an unparseable URI. Skip their SMB `FSCTL` client and the version *browser*. |
| 12 | **Thumbnails + a scoped preview pane** | high | **L** | See §4.12 below — biggest real gap, biggest real cost. |
| 13 | **Checksums in Properties** (MD5/SHA1/SHA256/SHA512 on demand, copy, paste-to-verify) | medium | S | Fits our audience, reuses jobs + properties dialog, no new surface. |
| 14 | **Column resize + show/hide** | medium | M | `ColumnWidths` already exists in config with no UI; store in `craft-settings`, not `config.json` (contract). |
| 15 | **Rubber-band selection** | medium | M | Genuinely missing; matters most in Grid. Careful with our `Hold` state machine (hold-right-click = measure size) and the band-press dead zone logic. |
| 16 | **Folder tree in the left drawer** | medium | M | Users expect it; we already render hierarchical foldable data in `size_tree.rs` and have virtual-list + fold-cursor machinery to reuse. |
| 17 | **Tab drag to a new window / across windows** | medium | M-L | egui supports child viewports, but our `TabDrag` is intra-pane by design and `docs/tab-groups-design.md` explicitly scoped it out; their payload-validation + "busy windows refuse" + "original kept until acknowledged" handshake is the spec to follow. Wayland has bite (their Escape caveat). |
| 18 | **Crash-loop guard on session restore** | low-med | S | ~30 lines on `config_boot`/`restore_last_session`: two abnormal exits during startup ⇒ skip the restore and say so. Their poison-tab rule. |
| 19 | **Open with…** (candidate list, Just once / Always) | medium | M | Today `Env::open_with(path)` can only use the OS default. Real annoyance, but per-OS plumbing ×3. |
| 20 | **Clipboard: also publish plain-text paths** | low | S | 20 lines in `ops/clipboard.rs`; paste-into-terminal is a daily action. |
| 21 | **Extension-change confirm + illegal-char guard on rename; collision suggestion** | low-med | S | Three small holes in a hot path. Note our parity target is Go's behaviour, so check whether Go confirms before we diverge. |
| 22 | **New from templates** (`~/Templates`, Text Document) | low | S | Nice, unglamorous. |
| 23 | **Git status/branch badges** | medium | M | Attractive for a dev audience, but it means a status cache, a watcher, and a per-VCS abstraction we do not have. |

### 4.12 The thumbnail decision, written out

This is the only P12-class item, so the tradeoff deserves more than a table row.

What they do and why: image decoders are C libraries (`libpng`, `libjpeg`, `librsvg`), so a malformed file can `abort()` the process — hence a re-exec'd decoder pool behind length-prefixed pipes plus `RLIMIT_DATA`, kill-by-process-group, and a 64 MP header-only cap before a single byte is decoded. In Rust with the `image` crate the *memory-safety* motivation largely disappears: a bad file is a `Result`, and a panic in a decode worker is already inside our `crash_guard` idiom. What remains genuinely applicable:

- read dimensions from the **header** and refuse anything over a cap *before* decoding (their `MAX_PIXELS 8192²`, 16k for JPEG) — this is the whole defence against a 500 MP "image" that wants 2 GB;
- a **timeout** per decode, which does mean a worker thread we can abandon (we cannot kill a Rust thread; we can stop waiting and drop the result — their "the permit is held until the worker actually stops" test is the honest version of this);
- **cancel-by-scroll-away**: they simply drop the request future on cell unbind. In egui: keep a `Vec<Token>` of in-flight rows, drop what left the viewport, ignore late arrivals;
- an LRU **texture** budget (they use 64 MiB ≈ 2 700 photos at Large) so a 100 k-file folder of JPEGs cannot eat the GPU;
- a **disk cache keyed on (uri, mtime, size)** — on Linux write the freedesktop layout so GNOME Files and Dolphin share it; on Windows/macOS use our own dir;
- gates on even trying: setting on, non-dir, known content type, size ≤ limit, not a "fail" record.

`egui` has an `ImageLoader` hook, but it is synchronous-ish and cache-shaped for their own use; our virtual list would want to own this. Realistic cost: 1.5–3 weeks including the async plumbing, a kittest suite, and a snapshot. The preview pane is separable and much cheaper: text/code first (we already have a warm-size worker pattern in `properties.rs::warm_size`), then images once thumbnails exist.

*Might not be worth it:* if our users are moving code and archives, thumbnails are pure cost (memory, first-frame time, a new dependency for each format). A `PNG File` row and a 1 KB `.txt` do not benefit at all. **Recommendation:** do not schedule this behind the P1–P5 items; if we do it, do images only, no external-tool thumbnailers, and land the header-cap + timeout + LRU discipline as non-negotiables rather than as a fast follow-up.

---

## 5. Explicit rejections

Every remaining notable feature in their tree, with the reason we should not do it:

| Their feature | Rejection rationale |
|---|---|
| SMB / SFTP / FTP / WebDAV / MTP / GNOME-Online-Accounts backends | A second storage stack (auth, mount lifecycle, path semantics, error taxonomy) inside a crate whose `FsSource` abstraction is built for archives; on Linux and Windows a CIFS/NFS mount is already a directory, so the honest gap is "we don't own the mounting", which the OS handles. |
| Map network drive with letters, saved-share tiles | Follows the above and is Windows-shaped; our `path.rs` deliberately rejects remote-host URIs. |
| Credential/keyring storage | No protocols to attach them to yet; a keyring abstraction across 3 platforms is its own project with its own bug class. |
| Previous *Versions browser* (SMB `FSCTL_SRV_ENUMERATE_SNAPSHOTS`, sign-in reuse, 100-version caps) | Keep the read-only guard (#11); the browser is NAS-admin territory needing real-hardware validation, which their own backlog admits is unpaid. |
| Default-file-manager integration, FileManager1 D-Bus, Open/Save-dialog hijack (GTK3 + KDE portals), Brave download sync, Super+E on KDE | Per-desktop portal/protocol churn with no test harness on our side, and each is an invitation to break *other* applications — the worst kind of bug surface for a file manager. |
| Auto-update from GitHub + passwordless `apt-get` via sudoers drop-in and `pkexec` helpers | Distribution-owned, and self-update is exactly the supply-chain attack surface their SECURITY-REVIEW had to enumerate mitigations for; we have `scripts/build.sh --dist` and package managers. |
| Elevation ("Continue as administrator", `admin://`, admin-delete-by-pinned-dirfd) | Our sandbox-at-launch posture is about *containing* what a file runs, which is our users' threat model; privilege escalation is the opposite axis and we should stay out of it. |
| Recycle Bin browsing UI with Original-location columns | The OS already has one; the valuable half (undoable delete) is #4.7. |
| Home page with Quick-access tiles, Favorites-of-*files*, Recent files/locations from desktop history | We have workspaces, bookmarks and Quick Launch doing this job with more power; "Recent files" additionally means reading another app's history. |
| This PC page (devices/drives/network tiles) | Our disk meters + Drives drawer section cover the useful 30 %; the rest is a Windows metaphor. |
| Gallery view (justified rows, EXIF month headings, date scrubber) and lossless JPEG rotation | A photo-manager feature bolted onto a file manager: ~4 kLOC for their version, plus EXIF parsing, plus "Set as background" is greyed out even for them. |
| Tiles / Content view modes | Cosmetic layouts over a row model we already have twice; our Grid + List + Size-Tree + FlatMode cover the work. |
| Per-folder view memory + Apply to Folders | Explorer's workaround for not having sessions; our workspaces already pin per-pane views and tabs. |
| Item check boxes, colour tags | Windows/Files idiom with no keyboard story; tags need a sync-safe metadata store. |
| File organizer rules (condition sets, YYYY-MM auto-folders, suggestions on open) | Scope creep into a different product, and it moves files by surprise. |
| Send to (Bluetooth / Mail / Desktop shortcut / Documents / drives) | Desktop-owned actions; each is a portal or a `.desktop` integration. |
| Share by email via the portal | Same; and it has a documented injection bug class (`&`, `#`, `?` in names). |
| Paste-a-clipboard-image-as-a-file | Clipboard image read is a separate cross-platform subsystem for a feature nobody asks for in a paned manager. |
| Send/Receive: drag files *out* to other apps, right-button drag menu, drop onto a program to run it | egui drag is internal-state by design; OS-level drag-out across 3 toolkits is a large, flaky, per-platform project. Our internal drag/drop + `Execute (sandbox)` covers the workflow. |
| Format removable drive, Open in Disks, mount ISO, device eject | Each duplicates a GUI disk utility; we would inherit the "wiped your disk" support burden. |
| KDE `.desktop` service-menu / Nautilus-script importers | Our Custom Actions are strictly better-specified (typed editor, predicates, live verdicts); importers mean parsing formats we do not control and executing scripts we did not vet. |
| Bubblewrap-sandboxed third-party thumbnailers and LibreOffice conversion | Depends on desktop thumbnailers existing; the sandbox is already used for a different purpose in `ops/launch.rs` and doubling up is the wrong cost. |
| 14 gettext translations | A translation is a permanent maintenance liability per release; the catalog plumbing already exists and `language` is already a config field, so this is ready when someone wants it. |
| Transfer journal + cross-reboot copy resume | Requires a staging directory, per-item settlement records, liveness proof and a resume correctness test matrix; the failure mode is corrupted user data. Their flock-based liveness is elegant, but our `ops` layer has no staging discipline to hang it on. |
| Squarified treemap for disk usage | Size Tree already answers "what is big" with less invention; if a picture is ever wanted it can be painted over `SizeTree`'s existing numbers. |

---

## 6. Open questions / where my confidence is below 85 %

1. **Licensing — verified, and it matters.** `Cargo.toml:20` declares our workspace `license = "MIT OR Apache-2.0"` (no root `LICENSE` file; `ATTRIBUTION.md` covers assets, and `cargo xtask licenses` enforces an allowlist). Their code **and their docs** are AGPL-3.0-only (`LICENSE`, 34 KB, plus `CLA.md`, `THIRD_PARTY_NOTICES.md`, and bundled Microsoft Fluent icon sets under MIT in `licenses/`). Consequences, in order of importance:
   - **No code and no prose may be copied** — not a comment, not a doc sentence, not a settings label. This file contains no source or doc text from them beyond short factual identifiers (constant *values*, bucket boundaries, protocol names). Implementation must be written from the mechanisms described here, not translated from their files.
   - **Their icons are unusable here** — `ATTRIBUTION.md` + `xtask assets` cross-check every asset path, so a Fluent glyph dropped into `assets/icons/` would fail the gate as well as the licence.
   - **The docs are AGPL too**, which is the part people forget: paraphrasing a 200-word behaviour spec into a settings-row description is closer to the line than re-deriving a token bucket. Write our own specs from observed behaviour where practical.
   - Re-deriving an uncopyrighted *algorithm* (a token bucket, a date-bucket table, an FTS5 schema) from a description is not a derivative work, and clean-room reimplementation from a feature spec is the normal path. I am not a lawyer; if anyone wants certainty, one reading of [their SECURITY/CONTRIBUTING/CLA files](/tmp/openxplorer) plus a note in `docs/` recording that the study was mechanism-only is cheap insurance.
   - **Recommendation:** keep `/tmp/openxplorer` out of the repo, and never have a subagent paste from it into our tree.
2. **Do we want the Windows-11 *idiom* at all?** Four of my top five items (settings page, compact strip, palette, group-by) exist in their product because they reproduce Windows 11. Our stated design centre is Go zen-man parity plus a dockable workbench. If the answer is "we want the *utility*, not the *look*", then P4 (icon strip) and their exact bucket labels/ranks are the parts to discard.
3. **Tabbed-settings feasibility.** I verified there is no settings UI, but I did **not** verify how a full-pane non-file surface would interact with `dock_content::show`, `keymap` dispatch and the sidebar cycle buttons. Their gating list (location inert, type-to-select suppressed, `Ctrl+F` retargets, Tab order changes) is the checklist; whether our `Filter`/`TypeAhead` overlays already stand down outside a pane is unverified.
4. **Free-space pre-check before paste.** I could not find a `statvfs` call on the paste path (`Env::disk_space` exists and is used for meters). Confidence < 70 % that we lack it; if it is missing it joins P5.
5. **Scroll + selection restoration on Back/Forward.** Verified commands exist, not verified that scroll offset and the selected row come back. Their behaviour is explicit; if a user complains, this is a bug not a feature.
6. **Windows platform readiness for these features.** `docs/windows-platform.md` §3 lists `disk_space`, `chmod`, the watcher and `create_shortcut` as `Unsupported`, and the cross-build is blocked pending an MSVC `rusqlite` story. Thumbnails (per-OS caches), keybindings (raw key capture) and trash-restore all degrade there, so anything above P12 should get a Windows pass before shipping — a reason to prefer platform-neutral items (P1, P2, P3, P5, P10) first.
7. **Whether their 2.1.0 batch is fully documented.** Colour tags, Git badges, organizer rules, archive editing, RAR/ISO and quick-preview appear in `CHANGELOG.md` and `features.toml` but only partly in `docs/interface.md`; and `BACKLOG.md`'s "70 open" is a generated snapshot that may lag the tree. Their own "docs say X, code does Y" drift is a caution for our own `PROJECT_OVERVIEW.md`.
8. **Their admitted real-hardware debt.** Non-maintainer SMB servers, MTP phones, exFAT/NTFS USB, fractional scaling, Orca, package formats across distros: all listed as *not yet accepted on real hardware*. Their breadth is partly unvalidated, which is my main argument for not chasing it.
9. **Do our users want content search at all (P8)?** I have no usage evidence either way, and it is the item most likely to be built and then ignored. If we had metrics (`metrics.rs` exists), this is where they would pay off.

---

## 7. Suggested next slice

Smallest coherent step with the least contract risk: **P1's page skeleton + the read-only shortcut list, with exactly the settings that already exist in `ZenConfig` and already have a Go-parity field** (`theme`, `show_hidden`, `delete_strategy`, `confirm_delete`, `page_size`, `language` once non-en locales exist), everything else written to `craft-settings`. Then P4 (strip, derived from existing `MenuSpec`s) as its own change, then P10 (ledger) as a tooling-only change with no user-visible risk.

```mermaid
sequenceDiagram
  participant U as User
  participant AB as apps/zenman
  participant ZA as ZenApp::run_command
  participant PG as panels/settings_page.rs (new)
  participant PS as persist.rs (craft-settings)
  participant CO as core::store::config (Go contract)
  U->>AB: Command::Settings (chord)
  AB->>ZA: open settings surface (pane-local, not a dialog)
  ZA->>PG: show(model, tokens) -> Vec<SettingCommand>
  PG-->>ZA: Changed(key, value)
  alt key exists in ZenConfig (Go parity)
    ZA->>CO: typed setter, validated, xtask contracts still green
  else new Rust-only key
    ZA->>PS: write to craft-settings store
  end
  ZA-->>U: re-apply theme/zoom/list immediately (no restart)
```

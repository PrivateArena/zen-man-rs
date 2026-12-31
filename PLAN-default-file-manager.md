
# zen-man-rs: default-file-manager integration (L1 static files + L2 FileManager1 bus) — implementation plan

All anchors verified against the tree at `/media/jang/home/Deve/zen-man-rs`; §9 records the review pass folded into this draft. Line numbers drift with the tree (working HEAD `f4ea775`, banner `84b9074d`) — trust symbol names over numbers.

## 0. Ground truth verified

- CLI precedent: `struct Cli` apps/zenman/src/main.rs:75; `install_desktop_entry` flag main.rs:114-116; early-exit handler main.rs:366-378; `viewport_builder()` main.rs:403-416 (uses `with_app_id(APP_ID)` main.rs:405; `APP_ID="ZenMan"` main.rs:64); `run_with_context` main.rs:422; `ShellApp::new` call main.rs:625.
- Desktop-entry writer: apps/zenman/src/desktop_entry.rs — `OWNED_BY` marker :30, `install` :78, `render` :122, `write_owned` :187, `write_exact` :204, plain non-atomic `write` :228, `data_home` :245 (`$XDG_DATA_HOME` via `app_dirs::xdg_base`, app_dirs.rs:374, else `$HOME/.local/share`). Tests at :268+ use shared `crate::scratch::Scratch`.
- Single-instance: apps/zenman/src/single_instance.rs — `Request::{Focus,Open}` :63-71, `take_requests` :142 (non-blocking), `claim_or_focus` :256. Polled per frame: apps/zenman/src/app.rs:211-217 `poll_instance`, `INSTANCE_POLL=250ms` app.rs:34, `ctx.request_repaint_after(INSTANCE_POLL)` app.rs:285.
- Reveal seam: `Session::reveal` crates/zenman-core/src/session.rs:2293 → `open::reveal` crates/zenman-core/src/ops/open.rs:189 (opens parent dir; its doc at open.rs:181-183 explicitly reserves D-Bus for "step 16 can upgrade in place"). UI-side selection machinery: `ZenApp::reveal_in_parent` crates/zenman-ui/src/app.rs:4816 (private `fn`), `arm_reveal` :4836, `apply_reveal` :4857 invoked every logic frame :1946. `ZenApp::session` is `pub` crates/zenman-ui/src/app.rs:184.
- Trash: `DeleteReq::to_trash` crates/zenman-core/src/ops/delete.rs:86; `Session::delete(req, origin)` session.rs:2023 (job-based, results via EngineEvent poll); `Session::next_origin` session.rs:1180; platform `trash()` linux.rs:923 via `trash` crate 5.4.
- Atomic-write pattern: `ZenConfig::save` crates/zenman-core/src/store/config.rs:785-801 (serialise → `path.tmp` → `std::fs::rename`), test at config.rs:1231.
- Gates: `io_offences` xtask/src/source_guards.rs:330 scans **only** `crates/zenman-ui/src` (file header :1-3); `durability_offences` :359 applies to zenman-core `ops/`+`archive/` only; `Command::output` + `std::fs::remove_dir_all` banned (clippy.toml:12-24); workspace `unsafe_code="forbid"` (Cargo.toml `[workspace.lints]`); apps/zenman adds `deny(unwrap_used/expect_used/panic/…)` main.rs:24-30. `cargo xtask ci` xtask/src/main.rs:102-107 (fmt, colour_guard, io_guard, durability_guard, clippy -D warnings, test, scratch). Cross-target gate xtask/src/cross_target.rs checks a fixed `PLATFORM_DEPS` list for `x86_64-pc-windows-msvc`; a **linux-gated** dep in apps/zenman never enters that graph.
- No *direct* D-Bus use: no zbus in any Cargo.toml (prose hits only: open.rs:181, STUDY_PROJECT_openxplorer.md:209/404 — the study doc previously *rejected* this scope; this feature deliberately reverses that decision, but portals/dialog-hijack stay rejected). **zbus 5.19.0 is already in Cargo.lock** as a transitive of `accesskit_unix` (via eframe's `accesskit` feature) and vendored in `$CARGO_HOME/registry`, so on Linux this adds zero new graph deps and licences already pass.
- No `mimeapps` or `uninstall` strings anywhere (grep = zero hits) — both stories are new.
- `decode_file_uri` exists pub: crates/zenman-core/src/path.rs:731.
- eframe fork supports invisible windows: `pub fn with_visible(mut self, visible: bool)` in the pinned egui checkout `/media/jang/home/PortableApp/rust/cargo/git/checkouts/egui-057e9a0485eda407/*/crates/egui/src/viewport.rs:466` (unverified: per-compositor behavior of a hidden window).
- Vendored zbus 5.19.0: MSRV 1.87 < workspace 1.95; default features `async-io` + `blocking-api`; blocking object-server verified in the vendored source (`blocking::Connection::session()`, `Builder::serve_at` blocking/connection/builder.rs:241, `blocking::ObjectServer::at` blocking/object_server.rs:152, `request_name_with_flags` blocking/connection/mod.rs:185, `RequestNameFlags::DoNotQueue` fdo/dbus.rs:27, `#[zbus::interface]` async fns object_server/mod.rs:198).

## 1. Design decisions (up front)

**Silent-start flag: `--hidden`.** Semantics: boot exactly like a normal run (claim socket, engine, GPU ladder, eframe) but create the root viewport with `with_visible(false)`; any incoming request (socket `focus`/`open`, bus `ShowItems`) sends `ViewportCommand::Visible(true)` + `Minimized(false)` — the exact raise the Focus lane already performs (apps/zenman/src/app.rs:212-213). Normal (non-silent) start keeps current behavior: shows a window and exits 0 immediately if another instance already claimed (main.rs:455-465 unchanged). Rationale for one execution mode: a headless name-holder would fork the boot path (GPU ladder, session, jobs all exist anyway) and die-or-double on first ShowItems; an invisible eframe window reuses every existing seam.

**Name ownership is attempted on every linux run**, `--hidden` or not, after the single-instance claim (only the claim winner can reach the bus code — a losing second process exits 0 at main.rs:455-465 before touching D-Bus, which is correct).

**Activation Exec:** `<exe> --hidden` — dbus activation spawns zenman; it claims `org.freedesktop.FileManager1` during boot; the caller's `ShowItems` then un-hides the window. Autostart entry uses the same `--hidden`.

**mimeapps.list: do NOT write it.** Rationale: (a) `~/.config/mimeapps.list` is user policy; the sibling tool zen-def exists precisely to own default-app policy (and this repo already flagged "hijack other apps' defaults" as reject-worthy, STUDY_PROJECT_openxplorer.md:404); (b) the `.desktop` already advertises `MimeType=inode/directory;x-scheme-handler/file;` (desktop_entry.rs:145), making zenman a *candidate*; the user/DE flips the policy; (c) every file we write is reclaimable — two files (service + autostart) is a defensible footprint, four with policy files is not. Document this in a short `docs/file-manager-integration.md`.

**Uninstall:** new `--uninstall-integration` removes, marker-guarded, exactly what `--install-integration` writes (service file, autostart entry) plus the `.desktop` written by `--install-desktop-entry` (same `OWNED_BY` check, desktop_entry.rs:233); icons are removed only when their bytes equal a committed `HICOLOR` entry (byte-equality is their ownership proof, per desktop_entry.rs:19-20 comment). `--install-integration` = `desktop_entry::install()` + service + autostart, one report, exit 0; one-shot, pre-GPU, modeled exactly on main.rs:366-378.

## 2. New/changed files

| File | Change |
|---|---|
| `apps/zenman/src/file_manager1.rs` | **NEW**, `#[cfg(target_os="linux")]` module (declared beside `mod desktop_entry;` main.rs:40-41). Pure string builders `render_service(exe) -> String`, `render_autostart(app_id,title,exe) -> String`; `install(app_id,title,home) -> Result<Report,InstallError>` / `uninstall(...)` reusing `desktop_entry::{install, data_home, InstallError}`; `enum BusRequest { ShowItems(Vec<String>), Trash(Vec<String>) }`; `spawn() -> Option<(std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<BusRequest>)>` owning the zbus connection; URI decode via `zenman_core::path::decode_file_uri` (path.rs:731). |
| `apps/zenman/src/desktop_entry.rs` | (a) make `write` :228 atomic: write `<path>.tmp` then `std::fs::rename` (config.rs:785-801 pattern; tmp+rename inside one dir); (b) `quote_token` :158-176 → `pub(crate)` (file-manager1 needs Exec quoting), plus promote `data_home` :245, `contains_marker` :232, `write_owned` :187, `write_exact` :204 to `pub(crate)` — all private today, file_manager1 reuses them; (c) `InstallError`/`Report` reused; add sibling `config_home(home)` using `app_dirs::xdg_base("XDG_CONFIG_HOME")` (app_dirs.rs:374) else `$HOME/.config`. Existing tests :268+ keep passing (contents unchanged, only write mechanism). |
| `apps/zenman/src/main.rs` | Cli: `#[cfg(target_os="linux")] #[arg(long)] install_integration: bool`, `#[arg(long)] uninstall_integration: bool` (requires install_integration? no — standalone), `#[arg(long)] hidden: bool` (all platforms accepted; only linux has an effect, warn on others). Handlers after main.rs:366-378, same early-exit shape, codes `EXIT_OK`/`EXIT_CONFIG`. `viewport_builder(hidden: bool)` at :403 adds `.with_visible(!hidden)`. In `run_with_context`, after the `Claim::First` arm (~main.rs:470): `#[cfg(target_os="linux")] let bus_rx = crate::file_manager1::spawn();` passed as 8th arg to `ShellApp::new` (:625). Optional one-line stderr note if `XDG_CURRENT_DESKTOP` set (allowed by brief; no branching). |
| `apps/zenman/src/app.rs` | `ShellApp` :37 gains `bus_rx: Option<std::sync::mpsc::Receiver<file_manager1::BusRequest>>` (None on non-linux; new param in `new` :59, which already carries a `too_many_arguments` allow at :57). Add `poll_bus(ctx)` called in `logic` right after `poll_instance` (app.rs:281) — no extra repaint timer needed, `request_repaint_after(INSTANCE_POLL)` :285 already wakes the idle loop. Fix: `poll_instance`'s `Open` arm (:215-216) must also raise the window (send `Visible(true)`/`Minimized(false)`) so an `open` request to a `--hidden` instance is visible. |
| `crates/zenman-ui/src/app.rs` | One visibility change: `fn reveal_in_parent` :4816 → `pub fn reveal_in_parent`. No new code, no IO (io_guard unaffected). |
| `apps/zenman/Cargo.toml` | New section `[target.'cfg(target_os = "linux")'.dependencies]` with `zbus = "5.19"` — plain default features (`async-io` + `blocking-api`); `default-features = false` without `async-io` is a hard `compile_error!` (zbus-5.19.0/src/lib.rs:32-41) (comment why; do **not** touch zenman-core — it stays dbus-free so `xtask deps` boundary and the cross-target `PLATFORM_DEPS` list (cross_target.rs:26-32) stay untouched). |
| `docs/file-manager-integration.md` | NEW: what the flags write, the mimeapps decision, the name-race policy, "delete the files to take ownership". |

## 3. Exact file templates

`$XDG_DATA_HOME/dbus-1/services/org.freedesktop.FileManager1.service`:
```ini
# Generated by `zenman --install-integration`; delete it to take ownership.
[D-BUS Service]
Name=org.freedesktop.FileManager1
Exec=<quoted current_exe> --hidden
```
(`#` comment lines are valid key-file syntax; the marker line doubles as the ownership token, checked exactly like `contains_marker` desktop_entry.rs:232-234. Exec quoting reuses `quote_token`, desktop_entry.rs:158-176, covered by `awkward_paths_are_quoted` :272-281.)

`$XDG_CONFIG_HOME/autostart/ZenMan.desktop`:
```ini
# Generated by `zenman --install-integration`; delete it to take ownership.
[Desktop Entry]
Type=Application
Version=1.0
Name=Zen-Man
GenericName=File manager
Comment=Dockable multi-pane, multi-tab file manager with archive browsing and undo
Exec=<quoted current_exe> --hidden
Icon=zenman
Terminal=false
Categories=Utility;Core;FileManager;
NoDisplay=true
```
No `StartupNotify=true` (nothing announces), no `%u` (autostart passes no args), `NoDisplay=true` (not a launcher tile). `Name=`/`Icon=` come from `APP_TITLE`/`ICON_NAME` (main.rs:65, desktop_entry.rs:35) so nothing drifts, same rule as desktop_entry.rs:76-78.

## 4. Bus/IPC data flow

```
dbus-daemon ──activation──> zenman --hidden  (or the already-running GUI instance)
                                   │
zbus internal executor thread(s)   │   (spawned by zbus::blocking::Connection; zenman spawns one
                                   │    extra detached thread that *owns* the Connection and parks)
  interface handlers (async fns on /org/freedesktop/FileManager1,
  name org.freedesktop.FileManager1): push BusRequest, return Ok(()) immediately
                                   │  std::sync::mpsc::Sender<BusRequest> stored directly —
                                   │  Sender<T: Send> is Sync since 1.72; the served object needs
                                   │  Sync (zbus Interface bound, object_server/interface/mod.rs:36)
                                   ▼
  eframe UI thread: logic() → poll_bus() → rx.try_iter(), every frame (piggybacks INSTANCE_POLL)
    ShowItems(uris) → raise window (Visible(true)+Minimized(false), app.rs:212-213)
                      → for each uri: decode_file_uri (path.rs:731) → AbsPath::from_path
                        → shell.reveal_in_parent(model.active_pane, path)   [ui app.rs:4816]
                        → selection/scroll happens on the next frame via existing apply_reveal (ui :1946/:4857)
                      → non-file: schemes: eprintln, skip (mirrors main.rs:209-212)
    Trash(paths)    → shell.trash_paths(paths)   [NEW pub fn on ZenApp mirroring run_delete
                      (ui app.rs:6511-6525): session.delete(&DeleteReq::to_trash(..), next_origin())
                      + match Receipt::Running → note_running. Raw session.delete from the binary
                      would drop the Receipt; note_running is private (ui :5429)]
```
- Handler methods (FM1 spec): `ShowItems(aos, s)`, `TrashFile(aos, s)`, `TrashUri(aos, s)`; `window_id` is ignored (no transient-window support; note in doc). `TrashUri` = `TrashFile` after decode.
- Name race: `request_name_with_flags("org.freedesktop.FileManager1", DoNotQueue)`; `reply != PrimaryOwner` → one `eprintln!("zenman: org.freedesktop.FileManager1 is already owned (another file manager is running); continuing without it")`, thread exits, app runs normally. No retry loop in v1 (unverified: whether losing the race should be retried on owner death — open question).
- Shutdown: none needed. The owning thread is detached; process exit closes the bus connection and releases the name; dbus activation re-spawns on the next call. This matches the repo's "no subscriptions, poll per frame" idiom (survey §4).
- Blocking-vs-async API: use `zbus::blocking` + `#[zbus::interface]` on plain `async fn` handlers, verified against vendored 5.19.0 (`Builder::serve_at("/org/freedesktop/FileManager1", mgr)` + `blocking::ObjectServer::at`); fallback if the macro/blocking combo fights: async zbus driven by `async_io::block_on` on the same detached thread — zbus already vendors async-io, no new runtime, still no tokio. `async_io::block_on` also avoids depending on `futures::executor::block_on`).

## 5. Dependency choice

`zbus 5.19` with plain default features (`async-io` + `blocking-api`), under `[target.'cfg(target_os="linux")'.dependencies]` of **apps/zenman** — one-line justification: zbus 5.19.0 already sits in the lockfile (transitive of `accesskit_unix`), so no new graph on Linux; its async-io executor keeps tokio out; MSRV 1.87 clears 1.95; owning it in the binary keeps `zenman-core` (and its `xtask deps` boundary / cross-target `PLATFORM_DEPS` graph) untouched. Licence: zbus 5.19 is MIT-only, already inside the deny.toml allowlist (deny.toml:17-39); still run `cargo xtask licenses` once.

## 6. Implementation order & verification

1. Edit `apps/zenman/Cargo.toml` manually + comment; do not add to `[workspace.dependencies]` — the file's comment reserves that table for rev-pinned/forked entries, Cargo.toml:26+. zbus needs no network (vendored via accesskit_unix); `cargo check` resolves offline.
2. `desktop_entry.rs`: atomic `write` (tmp+rename), `pub(crate) quote_token`, `config_home()`. Verify: `cargo test -p zenman desktop_entry` (existing tests :268+ must stay green) and `cargo clippy -p zenman --all-targets -- -D warnings`.
3. `file_manager1.rs` part 1 — pure builders + install/uninstall (no zbus types yet, `spawn` stubbed `#[cfg(...)]` to return `None`). Unit tests (below). Verify: `cargo test -p zenman file_manager1`.
4. `file_manager1.rs` part 2 — zbus serve: add dep code, `spawn()`, name-race stderr path. Verify: `cargo check -p zenman`, then `cargo build -p zenman` once.
5. Wiring: main.rs flags + handlers + `viewport_builder(hidden)` + `run_with_context` spawn + ShellApp param; app.rs `poll_bus` + Open-arm raise fix; zenman-ui `reveal_in_parent` → `pub`. Verify: `cargo check --workspace` (also proves the non-linux path compiles: `spawn`/`BusRequest` gated, `bus_rx: Option<…>` on all platforms).
6. Non-linux gate: do NOT `cargo check --target x86_64-pc-windows-msvc` — it dies in the `libsqlite3-sys` bundled build (xtask/src/cross_target.rs:14-18,36) and proves nothing. Instead `cargo tree -p zenman --target x86_64-pc-windows-msvc | grep zbus` must print nothing.
7. `cargo fmt --all`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; `cargo xtask licenses`; `cargo xtask deps`; finally `cargo xtask ci` (single long run, save to log).

## 7. Test plan

- **Unit (pure builders, in `file_manager1.rs` `#[cfg(test)]` mirroring desktop_entry.rs:268+):**
  - `service_file_names_the_name_the_flag_and_the_marker` — contains `Name=org.freedesktop.FileManager1`, `Exec=… --hidden`, starts with the marker.
  - `autostart_entry_is_silent_and_hidden` — `--hidden`, `NoDisplay=true`, no `%u`, marker first line.
  - `install_writes_both_and_refuses_foreign_files` — scratch tree via `crate::scratch::Scratch` (desktop_entry.rs:349-351 pattern), pre-seed a foreign service file, assert `Written::Foreign` semantics and untouched bytes; second run reports unchanged (idempotence, mirrors desktop_entry.rs:307-313).
  - `uninstall_removes_only_owned` — foreign file survives; icon removed only on byte-match.
  - `bus_requests_decode_file_uris_only` — `file:///tmp/My%20Docs` → `/tmp/My Docs`; `https://…` dropped (mirrors the non-file scheme skip at main.rs:209-212).
- **CLI parse test** in main.rs tests mod: `--install-integration`/`--uninstall-integration`/`--hidden` parse.
- **Binary-level (optional, cheap):** one-shot flags exit before the GPU ladder (same as `--install-desktop-entry`, main.rs:361-366 comment "has to work on a machine whose GPU ladder never runs"), so an `apps/zenman/tests` case in the session_boot.rs style with `HOME`+`XDG_*` redirected into scratch can assert file creation *and* uninstall without an adapter; follow gpu_fallback.rs's skip rule only if the case ever boots a window. Extend **apps/zenman/tests/session_boot.rs** harness (its `Run`/`run()` helpers, session_boot.rs:26-60) rather than a new file.
- **D-Bus, manual only** (no session bus in CI; document steps in docs/file-manager-integration.md):
  1. `dbus-run-session -- bash`, then `zenman --install-integration && zenman --hidden --smoke 20 &`
  2. `busctl --user list-names | grep FileManager1`; `busctl --user tree org.freedesktop.FileManager1`
  3. `gdbus call --session --dest org.freedesktop.FileManager1 --object-path /org/freedesktop/FileManager1 --method org.freedesktop.FileManager1.ShowItems "['file:///tmp/a.txt']" ""` → window appears, `/tmp` listed, `a.txt` selected.
  4. `…TrashUri "['file:///tmp/deleteme.txt']" ""` → file lands in `$XDG_DATA_HOME/Trash` (base per linux.rs:935-942).
  5. Activation without a running instance: kill zenman, `gdbus call … ShowItems` again → window spawns un-hidden (proves the service-file Exec + `--hidden` round trip).
  6. Conflict: run under a session where another FM holds the name; expect the single stderr line and a normal app.

## 8. Risks & open questions

- **zbus 5.19 blocking object-server ergonomics** verified against the vendored crate (see §0); fallback if the macro combo fights: async zbus + `async_io::block_on` on the detached thread (same file, one function).
- **Handler `Sync` bound**: `mpsc::Sender<T: Send>` **is** `Sync` (since 1.72) — store it directly, no Mutex. Do not let a handler block on the UI — push + return.
- **Name race**: one-shot `DoNotQueue` means a Thunar that quits later does *not* hand the name back; zenman stays silent until next start. Acceptable v1; document. Caveat: `--no-daemon`/`--new-instance` runs also reach `Claim::First` (single_instance.rs:264,283) and attempt ownership, so each loser prints the stderr line.
- **Activation Exec staleness**: the absolute `Exec=` path goes stale when the binary moves (cargo target dir → every rebuild!). The service file, like the `.desktop` (desktop_entry.rs:80-83), must be re-written by re-running `--install-integration`; call it out in docs. Consider: dev builds should *not* install (or use `--app-variant`; autostart/service always name the current exe at install time — same rule as `install()`'s `current_exe`, desktop_entry.rs:80).
- **`--hidden` + Wayland/X11 hidden-window behavior** (unverified): a compositor that ignores `visible=false` degrades to "file manager window at login" — annoying, not broken; the raise commands are the proven ones (app.rs:212-213).
- **`open` request on a hidden instance** currently doesn't raise (gap at app.rs:215-216) — step 5 fixes it; without the fix, autostart + `xdg-open <dir>` would look dead.
- **ShowItems multi-URI**: FM1 spec says one window per item; `ZenApp` holds a single pending `Reveal` (ui app.rs:4836-4852), so v1 = first item revealed-with-selection, remaining items open parent tabs unselected. Documented compromise.
- **Brief contradictions:** (a) the repo's own study doc previously rejected this whole area (STUDY_PROJECT_openxplorer.md:209, :404) — the plan implements the minimal slice only; (b) `open::reveal` (ops/open.rs:181-189) documents *outgoing* FileManager1 calls as a possible step-16 upgrade — out of scope here (this feature is only about *being* the FM, not calling others); (c) `apps/zenman` currently has zero `[target.'cfg(target_os="linux")'.dependencies]` section (only `cfg(unix)` for rustix, Cargo.toml of apps/zenman) — a new section is normal, but note `rustix` uses `cfg(unix)`, we use the stricter `cfg(target_os="linux")` per the brief.
- **No mimeapps.list writes** (decision, §1); if the user later demands a one-command default, that belongs to zen-def.

## 9. Review amendments (2026-12-30)

Review verdict *fix-then-ship*; all corrections are folded into §§0-8 above:

1. zbus feature spec — `default-features = false` without `async-io` is a hard `compile_error!`; plain `zbus = "5.19"` used (§2, §5).
2. "D-Bus absent today" was false — zbus 5.19.0 already in Cargo.lock via `accesskit_unix`, vendored, MIT, licence-gated already (§0, §5).
3. `quote_token` lives at desktop_entry.rs:158-176 (one quote test at :272-281); `data_home`/`contains_marker`/write helpers need `pub(crate)` too (§2).
4. Trash switched from raw `session.delete` (drops `Receipt`, `note_running` private) to a new `ZenApp::trash_paths` mirroring `run_delete` (§4).
5. Non-linux proof switched from `cargo check --target` (sqlite bundled blocker) to `cargo tree` (§6).
6. `mpsc::Sender` is `Sync`; Mutex justification removed (§4, §8).
7. `spawn()` signature unified to return handle + receiver (§2); `--no-daemon` name-race caveat added (§8); MimeType claim corrected (§1).

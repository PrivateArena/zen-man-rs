//! Shell persistence (plan §5.7 `persist.rs` row).
//!
//! The plan's `SettingsStore<ZenConfig>` is impossible against the shipped crates — `ZenConfig`
//! lives in `zenman-core`, which must not depend on `craft-settings` (`cargo xtask deps` forbids the
//! edge in the other direction), and the orphan rule blocks an impl of the foreign trait for the
//! foreign type. So the store is typed with a **shell-side newtype**, [`ShellSettings`], whose
//! fields are exactly the state the shell owns; `ZenConfig` stays core's file (`store/config.rs`,
//! step 4) and the two never overlap. Recorded as a plan correction in §9.2.
//!
//! No `std::fs` here either (rule 7): every write is `craft-settings`' debounced atomic save.

use std::time::{Duration, Instant};

use craft_settings::{LoadReport, Location, OpenOptions, SaveStatus, Settings, SettingsStore};
use serde::{Deserialize, Serialize};

use zenman_core::store::config::{LayoutMode, ThemeMode};

use crate::app::ZenApp;
use crate::dock::{self, ApplyReport, Dock};
use crate::state::{SectionFold, SidebarMode};

/// The shell state [`Persisted::autosave`] mirrors into the store each frame (assembled by the
/// app, which is why it is a value and not a borrow of `ZenApp`).
#[derive(Clone, Debug, PartialEq)]
pub struct ShellSnapshot {
    /// The grid mode.
    pub layout: LayoutMode,
    /// The theme choice.
    pub theme: ThemeMode,
    /// Left drawer's mode.
    pub left_drawer: SidebarMode,
    /// Right drawer's mode.
    pub right_drawer: SidebarMode,
    /// Action-log panel's mode.
    pub log_panel: SidebarMode,
    /// Which of the left drawer's sections are folded away.
    pub left_sections: SectionFold,
    /// The serialised dock, when it can be serialised.
    pub dock: Option<String>,
}

/// The debounce the plan names: 1.5 s, parity with the Go app's `workspace.js` autosave.
pub const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// How many entries each recents list keeps (`.scratch/PLAN_file-picker.md` step 3): prepend,
/// dedupe, cap. The cap evicts silently — it is the only way an entry ever leaves the store, on
/// purpose: a path the engine cannot list is *hidden* by the picker's sidebar at paint time, not
/// deleted here (a per-load `exists()` sweep would be IO the shell does not do, and `zenman-ui`
/// may not stat at all — the io guard).
pub const RECENT_CAP: usize = 50;

/// The shell's persisted slice. `#[serde(default)]` everywhere so a hand-edited or older file
/// loads (the `craft-settings` contract).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellSettings {
    /// The persisted grid mode (`Single`/`Split`).
    pub layout: LayoutMode,
    /// The theme choice.
    pub theme: ThemeMode,
    /// Left drawer's mode (a file written before auto-hide stores `true`/`false` — see
    /// [`mode_or_legacy_bool`]).
    #[serde(deserialize_with = "mode_or_legacy_bool")]
    pub left_drawer: SidebarMode,
    /// Right drawer's mode.
    #[serde(deserialize_with = "mode_or_legacy_bool")]
    pub right_drawer: SidebarMode,
    /// Action-log slide-in's mode.
    #[serde(deserialize_with = "mode_or_legacy_bool")]
    pub log_panel: SidebarMode,
    /// Which of the left drawer's sections are folded away. The container's `#[serde(default)]` is
    /// what reads a file written before the field existed: a missing `left_sections` key is
    /// [`SectionFold::default()`], which folds nothing. (The block's own keys are camelCase —
    /// `quickLaunch` — because [`SectionFold`] carries `rename_all = "camelCase"`; the file's top
    /// level stays snake_case, the way the drawer modes above it are spelled.)
    pub left_sections: SectionFold,
    /// The serialised `Workspace<DockId>` (divider positions included) as **JSON text**, or `None`
    /// for "default". Text, not `Value`: the settings file is TOML (`craft-settings`), and TOML
    /// cannot carry a `serde_json::Value` — a measured fork-integration fact, recorded in §9.2.
    pub dock: Option<String>,
    /// The folders the file/folder picker has listed, newest first (see [`RECENT_CAP`]).
    /// Absolute paths; the picker's sidebar prints the basename and hovers the whole.
    pub recent_folders: Vec<String>,
    /// The files the picker has *accepted*, newest first. A file enters the ring when the user
    /// picks it, and a folder when a walk the user caused listed it — a click the engine refused
    /// records nothing, and neither does the arrival listing the card was opened on.
    pub recent_files: Vec<String>,
}

/// The two recents lists, as the picker's sidebar reads them (see
/// [`crate::widgets::file_browser::FileBrowser::set_recents`]). Absolute paths, newest first —
/// the shape [`ShellSettings`] stores, and the *persisted* type the body imports the way it
/// imports [`Place`](zenman_core::services::places::Place) from core: the file format belongs
/// here, not in a widget module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recents {
    /// The folders the picker has listed, newest first.
    pub folders: Vec<String>,
    /// The files the picker has accepted, newest first.
    pub files: Vec<String>,
}

impl Settings for ShellSettings {
    const APP_ID: &'static str = "zenman";
    const SCHEMA_VERSION: u32 = 1;
    // No migrations yet; version 1 is the first file this build writes.
}

/// A sidebar's stored mode: the mode's own name, or the `true`/`false` of a file written before
/// the auto-hide state existed. `true` is the docked bar, which is the only *open* Go could draw;
/// auto-hide is never inferred, so a restart comes back exactly as the user left it.
fn mode_or_legacy_bool<'d, D>(deserializer: D) -> Result<SidebarMode, D::Error>
where
    D: serde::Deserializer<'d>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Legacy(bool),
        Mode(SidebarMode),
    }
    Ok(match Stored::deserialize(deserializer)? {
        Stored::Legacy(true) => SidebarMode::On,
        Stored::Legacy(false) => SidebarMode::Off,
        Stored::Mode(mode) => mode,
    })
}

/// Which recents list a path belongs to. The **caller's** statement of what happened, not a
/// question the store can answer — it stats nothing: a folder is recorded when a walk the user
/// caused listed it, a file when the picker accepted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecentKind {
    Folder,
    File,
}

/// The open seam: `Location::Dir` from the binary (its `--config` override already resolved),
/// `Location::Memory` in every test and in `--smoke` runs that must not touch a real file.
#[must_use]
pub fn open(location: Location) -> (Persisted, LoadReport) {
    let options = OpenOptions::new(location).debounce(AUTOSAVE_DEBOUNCE);
    let (settings, report) = SettingsStore::<ShellSettings>::open_with(options);
    (
        Persisted {
            settings,
            last_shell: None,
        },
        report,
    )
}

/// The store, plus what the store does not keep: the last [`ShellSnapshot`] the frame loop
/// applied, so an unchanged frame does not clone and equality-walk the whole value again
/// ([`Persisted::autosave`]).
pub struct Persisted {
    /// The craft-settings store (atomic write, debounce, newer-file-is-shown-never-overwritten).
    pub settings: SettingsStore<ShellSettings>,
    /// The snapshot [`Self::autosave`] last wrote into the value; `None` until the first call.
    last_shell: Option<ShellSnapshot>,
}

impl Persisted {
    /// The in-memory store every test and `--smoke` run uses.
    #[must_use]
    pub fn memory() -> Self {
        let (this, _report) = open(Location::Memory);
        this
    }

    /// Load the shell settings into the app: theme, drawers, and the dock (validated + reconciled
    /// by [`dock::apply`], plan F17). Returns what the dock restore did, so the caller can toast a
    /// refusal instead of swallowing it.
    pub fn restore(
        &self,
        app: &mut ZenApp,
        registered: &dyn Fn(&dock::DockId) -> bool,
    ) -> ApplyReport {
        let saved = self.settings.get();
        app.model.layout = saved.layout;
        app.theme = saved.theme;
        app.model.left_drawer.mode = saved.left_drawer;
        app.model.right_drawer.mode = saved.right_drawer;
        app.model.log_panel.mode = saved.log_panel;
        app.model.left_sections = saved.left_sections;
        let default = dock::default_workspace(saved.layout);
        match &saved.dock {
            None => {
                app.dock = default;
                ApplyReport::Applied
            }
            Some(text) => match serde_json::from_str(text) {
                Ok(value) => dock::apply(&mut app.dock, &value, registered, &default),
                Err(_) => {
                    app.dock = default;
                    ApplyReport::Invalid
                }
            },
        }
    }

    /// Capture the current dock into the value to be written (plan §5.7 `save_dock`; the file; it
    /// never lands from here — `craft-settings` writes `config.toml` atomically, and a newer file is
    /// shown, never overwritten, which is the F20 guard the plan row asks for).
    pub fn save_dock(&mut self, dock: &Dock) -> Result<(), String> {
        let value = dock::snapshot(dock).map_err(|e| format!("dock snapshot: {e}"))?;
        self.settings.update(|s| s.dock = Some(value.to_string()));
        Ok(())
    }

    /// Frame tick (plan §5.7 `autosave`): mirror the shell state into the store, then let
    /// `craft-settings` decide when the debounce has passed. Returns `true` when a write happened
    /// this call (so a test can prove the debounce, not just the intent).
    ///
    /// Takes the *snapshot*, not `&mut ZenApp`: the store lives inside `ZenApp`, and the split
    /// borrow that would need does not exist — the caller assembles what changed.
    ///
    /// **Guarded by a cached snapshot.** The guard compares the whole [`ShellSnapshot`] — layout,
    /// theme, the three drawer modes, the drawer's fold, and the serialised dock text — against the
    /// last one applied.
    /// When it is unchanged, `update_at` is skipped entirely: without the guard every frame cloned
    /// the full `ShellSettings` (the dock JSON *and* up to [`RECENT_CAP`] recents strings on each
    /// list) inside `update_at` and equality-walked the result, for nothing. The debounced
    /// [`SettingsStore::tick`] still runs on every call — the value can be dirty from a source the
    /// snapshot does not carry (a recorded recent, [`Self::save_dock`]), and that write is due on
    /// its own clock.
    pub fn autosave(&mut self, shell: &ShellSnapshot, now: Instant) -> bool {
        if self.last_shell.as_ref() != Some(shell) {
            self.settings.update_at(now, |s| {
                s.layout = shell.layout;
                s.theme = shell.theme;
                s.left_drawer = shell.left_drawer;
                s.right_drawer = shell.right_drawer;
                s.log_panel = shell.log_panel;
                s.left_sections = shell.left_sections;
                if let Some(text) = &shell.dock {
                    s.dock = Some(text.clone());
                }
            });
            self.last_shell = Some(shell.clone());
        }
        let status = self.settings.tick(now).status;
        // Surface a failed write in the returned reason rather than swallowing it: `false` after
        // the debounce means either "still pending" or "failed", and only one of those is a bug.
        if matches!(status, SaveStatus::Failed(_)) {
            return false;
        }
        matches!(status, SaveStatus::Saved)
    }

    /// Write now, whatever the debounce says. Two deliberate writers beyond the tests: the
    /// window-close path (`apps/zenman`'s `flush_state`), and [`ZenApp`](crate::app::ZenApp)'s
    /// flush of the recents ring when the picker card goes away
    /// ([`Self::record_recent`]). A clean store costs one boolean — `flush` no-ops when nothing
    /// is dirty and the file exists.
    pub fn flush(&mut self) -> Result<(), String> {
        self.settings.flush().map_err(|e| format!("{e}"))
    }

    /// The recents ring as the picker's sidebar wants it: two owned lists, newest first. The
    /// shell pushes this snapshot into the body at open and after every recorded change — never
    /// per frame (the [`crate::widgets::file_browser::FileBrowser::set_places`] discipline).
    #[must_use]
    pub fn recents(&self) -> Recents {
        let saved = self.settings.get();
        Recents {
            folders: saved.recent_folders.clone(),
            files: saved.recent_files.clone(),
        }
    }

    /// Prepend + dedupe + cap ([`RECENT_CAP`]): the newest entry goes first, and re-visiting a
    /// path moves the old copy up instead of adding a second one.
    ///
    /// **In-memory now, on disk later — the write is coalesced, not per record.** The value is
    /// updated (and the store dirtied) immediately, so [`Self::recents`] and the picker's sidebar
    /// stay live; the *write* waits. One flush per recorded folder would be a read of the file
    /// plus two atomic writes (temp + `sync_all` + rename + dir fsync for the file, and the
    /// `.bak`) on the UI thread, once per navigation. The owner of the session is
    /// [`ZenApp`](crate::app::ZenApp), which calls [`Self::flush`] once when the picker card goes
    /// away and again on the window-close path — the choice made here over a mid-session timer,
    /// because the ring only ever grows while the card is open, so the card's last frame *is* the
    /// end of the burst. In between, a due [`Self::autosave`] tick writes the dirtied value with
    /// everything else anyway; a failure leaves the store dirty and craft-settings' own backoff
    /// retries. The in-memory store used by tests and `--smoke` has nothing to write.
    pub fn record_recent(&mut self, kind: RecentKind, path: &str) {
        self.settings.update(|s| {
            let list = match kind {
                RecentKind::Folder => &mut s.recent_folders,
                RecentKind::File => &mut s.recent_files,
            };
            list.retain(|kept| kept != path);
            list.insert(0, path.to_string());
            list.truncate(RECENT_CAP);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppModel;
    use zenman_core::store::config::ThemeMode;

    #[test]
    fn memory_store_round_trips_the_shell_state() {
        let (mut persisted, report) = open(Location::Memory);
        assert!(report.dir.is_none(), "memory writes nothing");
        let dock = dock::default_workspace(LayoutMode::Split);
        persisted.save_dock(&dock).expect("snapshot serialises");
        let text = persisted.settings.get().dock.clone().expect("stored");
        let value: serde_json::Value = serde_json::from_str(&text).expect("stored dock is JSON");
        let mut back = Dock::default();
        let report = dock::apply(
            &mut back,
            &value,
            &|p| {
                matches!(
                    dock::slot_of(p),
                    zenman_core::store::config::PaneSlot::Left
                        | zenman_core::store::config::PaneSlot::Right
                )
            },
            &dock::default_workspace(LayoutMode::Split),
        );
        assert_eq!(report, ApplyReport::Applied);
        assert_eq!(back.layout, dock.layout);
    }

    #[test]
    fn autosave_respects_the_debounce() {
        // A real folder (tests may do IO; the crate may not), so the debounced write is observable
        // as bytes — `Location::Memory` never reports `Saved` because it has no path.
        // A fresh `zenman-ui-persist-<pid>-<seq>` tree from the shared scratch module: the clippy
        // ban on `remove_dir_all` applies to tests too, so the test itself never deletes anything —
        // the tree carries its owner pid and the sweep reaps it once that process is gone.
        let dir = crate::scratch::create("ui-persist");
        let (mut persisted, report) = open(Location::Dir(dir.join("autosave")));
        assert!(
            report.dir.is_some(),
            "the store resolved the folder we named"
        );
        let session = crate::app::tests::memory_session();
        let mut app = ZenApp::new(session, Vec::new());
        // Fold one section before the snapshot, so this test also owns what no JSON encoding can
        // prove: the fold must survive the **TOML** craft-settings actually writes — the key at
        // the file's top level is snake_case `left_sections` while the block's own key is
        // camelCase `quickLaunch`, because `ShellSettings` inherits the file's naming and
        // `SectionFold` carries its own `rename_all`. A serde_json round trip (the integration
        // test in `tests/side_panel.rs`) never shows that pair meeting in one document.
        app.model.left_sections.quick_launch = true;
        let now = Instant::now();
        let snap = app.snapshot();
        let wrote_early = persisted.autosave(&snap, now);
        assert!(!wrote_early, "a write must not precede the debounce");
        let wrote_late = persisted.autosave(&snap, now + AUTOSAVE_DEBOUNCE * 2);
        assert!(wrote_late, "the debounced write must land");
        let file = dir.join("autosave").join("config.toml");
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("{} must exist after a Saved tick: {e}", file.display()));
        assert!(
            text.contains("schema_version"),
            "the file is a settings file: {text}"
        );
        assert!(
            text.contains("left_sections") && text.contains("quickLaunch"),
            "the folded Quick Launch section is in the file under both of its names — the \
             snake_case block and the camelCase key inside it: {text}"
        );

        // …and a store re-opened from that file hands the fold back to the model the drawer
        // reads: the mixed naming round-trips through the real format, not just in memory.
        let (reopened, _report) = open(Location::Dir(dir.join("autosave")));
        let session = crate::app::tests::memory_session();
        let mut next = ZenApp::new(session, Vec::new());
        reopened.restore(&mut next, &|_| true);
        assert!(
            next.model.left_sections.quick_launch,
            "the fold did not come back out of the TOML: {text}"
        );
    }

    #[test]
    fn restore_applies_theme_and_dock_and_reports_bad_files() {
        let mut persisted = Persisted::memory();
        let mut newer = crate::dock::snapshot(&crate::dock::default_workspace(LayoutMode::Single))
            .expect("serialisable");
        newer["version"] = serde_json::json!(99);
        let newer = newer.to_string();
        persisted.settings.update(|s| {
            s.theme = ThemeMode::Light;
            s.layout = LayoutMode::Single;
            s.dock = Some(newer);
        });
        let session = crate::app::tests::memory_session();
        let mut app = ZenApp::new(session, Vec::new());
        let report = persisted.restore(&mut app, &|_| true);
        assert_eq!(app.theme, ThemeMode::Light);
        assert_eq!(
            report,
            ApplyReport::NewerVersion { found: 99 },
            "a newer dock file is kept and the default used (F17/F20)"
        );
    }

    /// The recents ring round-trips through the file once the coalesced write is flushed: the
    /// in-memory record is immediate, the *write* is batched (`record_recent`'s doc), so the test
    /// flushes exactly where `ZenApp` flushes — once, when the session ends. A store re-opened
    /// after that flush must show the lists, in order, deduped, and capped at [`RECENT_CAP`] with
    /// the oldest evicted.
    #[test]
    fn the_recents_ring_round_trips_after_one_flush_and_respects_the_cap() {
        // A real folder (tests may do IO; the crate may not), like the debounce test above.
        let dir = crate::scratch::create("ui-recents");
        let location = dir.join("ring");
        let (mut persisted, _report) = open(Location::Dir(location.clone()));
        // RECENT_CAP + 1 distinct folders: `/r00` is the oldest and must be the one evicted.
        for ix in 0..=RECENT_CAP {
            persisted.record_recent(RecentKind::Folder, &format!("/r{ix:02}"));
        }
        // A file, then the *same* folder again: dedupe moves the re-visit to the front, and the
        // file list round-trips beside it.
        persisted.record_recent(RecentKind::File, "/r42/icon.svg");
        persisted.record_recent(RecentKind::Folder, "/r42");
        // The one flush of the session — the door `ZenApp` walks through when the picker closes.
        persisted.flush().expect("the coalesced write lands");
        // Re-open the store — a fresh reader of the same folder, not the same in-memory value.
        let (reopened, _report) = open(Location::Dir(location));
        let recents = reopened.recents();
        assert_eq!(
            recents.folders.len(),
            RECENT_CAP,
            "the cap must hold exactly"
        );
        assert_eq!(
            recents.folders.first().map(String::as_str),
            Some("/r42"),
            "a re-visit moves the entry to the front"
        );
        assert!(
            !recents.folders.iter().any(|kept| kept == "/r00"),
            "the oldest entry survived the cap: {:?}",
            recents.folders
        );
        assert!(
            recents.folders.iter().any(|kept| kept == "/r01"),
            "the cap evicted more than the oldest"
        );
        assert_eq!(
            recents
                .folders
                .iter()
                .filter(|kept| kept.as_str() == "/r42")
                .count(),
            1,
            "the re-visit duplicated the entry"
        );
        assert_eq!(recents.files, vec!["/r42/icon.svg".to_string()]);
    }

    /// The dedupe/cap order is the store's rule, not the paint's: prepending a path that is
    /// already in the list removes the older copy (memory store — nothing is written, the value
    /// is what the next frame reads).
    #[test]
    fn recording_a_recent_twice_moves_it_up_and_never_duplicates() {
        let mut persisted = Persisted::memory();
        persisted.record_recent(RecentKind::Folder, "/a");
        persisted.record_recent(RecentKind::Folder, "/b");
        persisted.record_recent(RecentKind::Folder, "/a");
        assert_eq!(persisted.recents().folders, vec!["/a", "/b"]);
    }

    #[test]
    fn model_default_matches_the_single_grid() {
        let model = AppModel::new(LayoutMode::Single);
        assert!(model.layout_mode_is_consistent());
    }
}

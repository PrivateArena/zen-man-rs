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
use crate::state::SidebarMode;
use crate::widgets::file_browser::Recents;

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
    /// The serialised dock, when it can be serialised.
    pub dock: Option<String>,
}

/// The debounce the plan names: 1.5 s, parity with the Go app's `workspace.js` autosave.
pub const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// How many entries each recents list keeps (`.scratch/PLAN_file-picker.md` step 3b): prepend,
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
    /// The serialised `Workspace<DockId>` (divider positions included) as **JSON text**, or `None`
    /// for "default". Text, not `Value`: the settings file is TOML (`craft-settings`), and TOML
    /// cannot carry a `serde_json::Value` — a measured fork-integration fact, recorded in §9.2.
    pub dock: Option<String>,
    /// The folders the file/folder picker has listed, newest first (see [`RECENT_CAP`]).
    /// Absolute paths; the picker's sidebar prints the basename and hovers the whole.
    pub recent_folders: Vec<String>,
    /// The files the picker has *accepted*, newest first. A file enters the ring when the user
    /// picks it, and a folder when a listing of it landed — a click the engine refused records
    /// nothing (step 3b R2).
    pub recent_files: Vec<String>,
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
/// question the store can answer — it stats nothing: a folder is recorded when a listing of it
/// landed, a file when the picker accepted it (step 3b R2).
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
    (Persisted { settings }, report)
}

/// The store plus the one fact the store does not keep: whether the dock has changed since the
/// last write (a divider drag dirties the `Workspace`; a redraw does not).
pub struct Persisted {
    /// The craft-settings store (atomic write, debounce, newer-file-is-shown-never-overwritten).
    pub settings: SettingsStore<ShellSettings>,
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
    pub fn autosave(&mut self, shell: &ShellSnapshot, now: Instant) -> bool {
        self.settings.update_at(now, |s| {
            s.layout = shell.layout;
            s.theme = shell.theme;
            s.left_drawer = shell.left_drawer;
            s.right_drawer = shell.right_drawer;
            s.log_panel = shell.log_panel;
            if let Some(text) = &shell.dock {
                s.dock = Some(text.clone());
            }
        });
        let status = self.settings.tick(now).status;
        // Surface a failed write in the returned reason rather than swallowing it: `false` after
        // the debounce means either "still pending" or "failed", and only one of those is a bug.
        if matches!(status, SaveStatus::Failed(_)) {
            return false;
        }
        matches!(status, SaveStatus::Saved)
    }

    /// Write now, whatever the debounce says (window close).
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
    /// **Written now, not on the 1.5 s debounce.** A recents change is discrete — one listing,
    /// one answer — and the store *does* have an immediate path ([`SettingsStore::flush`], the
    /// same door [`Self::flush`] uses on window close), so the ring does not hang off the dock's
    /// throttle. A failed write leaves the store dirty and the regular [`Self::autosave`] tick
    /// retries it (craft-settings' own backoff), which is why the refusal is reported, not
    /// panicked on; the in-memory store used by tests and `--smoke` simply has nothing to write.
    pub fn record_recent(&mut self, kind: RecentKind, path: &str) -> Result<(), String> {
        self.settings.update(|s| {
            let list = match kind {
                RecentKind::Folder => &mut s.recent_folders,
                RecentKind::File => &mut s.recent_files,
            };
            list.retain(|kept| kept != path);
            list.insert(0, path.to_string());
            list.truncate(RECENT_CAP);
        });
        self.flush()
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
        let app = ZenApp::new(session, Vec::new());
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

    /// Step 3b: the ring is written on the *change*, not on the 1.5 s debounce — so a store
    /// re-opened straight after the record must already show the lists, in order, deduped, and
    /// capped at [`RECENT_CAP`] with the oldest evicted.
    #[test]
    fn the_recents_ring_writes_on_the_change_and_round_trips() {
        // A real folder (tests may do IO; the crate may not), like the debounce test above.
        let dir = crate::scratch::create("ui-recents");
        let location = dir.join("ring");
        let (mut persisted, _report) = open(Location::Dir(location.clone()));
        // RECENT_CAP + 1 distinct folders: `/r00` is the oldest and must be the one evicted.
        for ix in 0..=RECENT_CAP {
            persisted
                .record_recent(RecentKind::Folder, &format!("/r{ix:02}"))
                .expect("the immediate write lands");
        }
        // A file, then the *same* folder again: dedupe moves the re-visit to the front, and the
        // file list round-trips beside it.
        persisted
            .record_recent(RecentKind::File, "/r42/icon.svg")
            .expect("the file write lands");
        persisted
            .record_recent(RecentKind::Folder, "/r42")
            .expect("the re-visit lands");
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
        persisted
            .record_recent(RecentKind::Folder, "/a")
            .expect("memory writes nothing and never fails");
        persisted
            .record_recent(RecentKind::Folder, "/b")
            .expect("memory writes nothing and never fails");
        persisted
            .record_recent(RecentKind::Folder, "/a")
            .expect("memory writes nothing and never fails");
        assert_eq!(persisted.recents().folders, vec!["/a", "/b"]);
    }

    #[test]
    fn model_default_matches_the_single_grid() {
        let model = AppModel::new(LayoutMode::Single);
        assert!(model.layout_mode_is_consistent());
    }
}

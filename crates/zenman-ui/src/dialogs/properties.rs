//! Properties (plan §5.8 `dialogs/properties.rs`, step 13b).
//!
//! Go shipped **no** properties dialog at all: `/api/props` was a route name that appeared in the
//! plan's dead-endpoint list, and the frontend never asked. So the content here is the plan row's
//! field list, filled from the two engines the port does have — the listing's own `FileEntry` for a
//! filesystem row, and [`Session::archive_props`](zenman_core::session::Session::archive_props) for a
//! member — and nothing is invented.
//!
//! Two rules decide what a row says:
//!
//! * **D11 (unknown is not zero).** A field the engine has not answered prints `--`. A directory's
//!   size is the live case: the walk is a job, so the dialog opens with `--`, reads
//!   `calculating…` while the walk runs, and rewrites the row when the answer arrives. It never
//!   guesses `0`.
//! * **No size arithmetic in the UI.** Every number here came from `Session`; the dialog only
//!   formats bytes with the one formatter the shell has ([`format_size`](crate::widgets::disk_meter::format_size)).
//!
//! # Who answers the size row (design §11.3)
//!
//! The card asks the engine **once** — [`PropertiesDialog::warm_size`], on the first logic pass
//! after it opens — and never asks again on its own:
//!
//! * a **clean cache row answers on the spot** (`Session::dir_size`'s `Receipt::Done`), which
//!   includes a row written by an earlier run of the program: that is what the folder-size cache
//!   exists for (§1.2), and it is why the row no longer waits for a walk it does not need;
//! * a **walk that has to run** puts the row at `calculating…`, and the row is cleared by the
//!   engine's own event — `EngineEvent::DirSizeReady` (or a `JobFinished` that ended without an
//!   answer) is delivered to [`size_answered`] / [`walk_aborted`] from [`crate::jobs_ui`], because
//!   the broadcast carries the `DirSizeStat`. The previous shape polled `cached_dir_sizes` every
//!   frame while the walk ran, which cost a `redb` read transaction per frame on a row that could
//!   only repaint the same word;
//! * **`Recalculate`** is the card's one verb ([`recalculate`], answering `Choice::Recalculate` in
//!   [`ZenApp::answer`](crate::app::ZenApp::answer)): [`Session::dir_size_fresh`](zenman_core::session::Session::dir_size_fresh)
//!   forgets the key, its subtree and its ancestor chain (§9.2's shape) and re-walks with
//!   `prune: false` (§8.7), which is the only walk that can re-measure a directory whose *children*
//!   have rows. A directory the cache has never seen gets the button too: it is the same verb as
//!   the hold, and the hold works on an un-cached folder.
//!
//! # Archive entries
//!
//! §7 row 13 names this as the criterion: <kbd>Alt+Enter</kbd> opens Properties for local **and**
//! archive entries. The subject is therefore an [`FsPath`], not an `AbsPath`: inside a store the
//! "size" of the container is the host file's, the "uncompressed total" is the manifest's, and the
//! encrypted count is the warning the reader would otherwise only produce by failing.

use egui::{Align2, Area, Key, Order, RichText, Ui, Vec2};

use zenman_core::entry::FileEntry;
use zenman_core::jobs::JobId;
use zenman_core::path::{AbsPath, FsPath, VfsKind};
use zenman_core::services::dirs::DirSizeStat;
use zenman_core::session::{Origin, Receipt};
use zenman_core::store::config::PaneSlot;

use super::{Answer, Choice, Dialog, DialogKind};
use crate::app::ZenApp;
use crate::keymap::consume_key;
use crate::theme::Tokens;
use crate::widgets::disk_meter::format_size;

/// What a `--` means in the as-yet unanswered fields (plan D11, spelled once).
const UNKNOWN: &str = "--";

/// The `Size` row while the engine is measuring (§11.3). `--` reads as "no size", and a card that
/// cannot tell "busy" from "unknown" is the reason the row was worth adding: the walk is a job on a
/// worker thread, and a home directory is not a frame's work.
const CALCULATING: &str = "calculating…";

/// One label/value line.
#[derive(Clone, Debug)]
pub struct PropRow {
    /// Left column.
    pub label: String,
    /// Right column; [`UNKNOWN`] until the engine answers.
    pub value: String,
}

/// What the dialog is about — and, with it, which engine answers.
#[derive(Clone, Debug)]
pub enum Subject {
    /// A filesystem path (the pane's directory, or one of its rows).
    Local {
        /// The absolute path the rows describe.
        abs: AbsPath,
        /// The listing's row, when the subject is one (it carries mode/mtime/size).
        entry: Option<FileEntry>,
    },
    /// A path inside an archive store (the store root, or one of its members).
    Archive {
        /// The store-relative path.
        path: FsPath,
        /// The member's row, when the subject is one.
        entry: Option<FileEntry>,
    },
}

impl Subject {
    /// Is this an archive subject?
    #[must_use]
    pub fn is_archive(&self) -> bool {
        matches!(self, Self::Archive { .. })
    }

    /// The subject's display text (an archive path prints its slash form, host first).
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::Local { abs, .. } => abs.to_string_lossy(),
            Self::Archive { path, .. } => path.to_string(),
        }
    }
}

/// The dialog's state (plan §5.8's `PropertiesDialog`).
#[derive(Clone, Debug)]
pub struct PropertiesDialog {
    /// The pane this dialog was opened from (the subject travels with the dialog, plan §4.1).
    pub slot: PaneSlot,
    /// What it is about.
    pub subject: Subject,
    /// The rows, in order.
    pub rows: Vec<PropRow>,
    /// Why the rows are missing (a listing/props failure), shown inline — never an empty dialog.
    pub status: Option<String>,
    /// The directory whose size is still walking, and the row its answer rewrites. Cleared by
    /// [`Self::apply_size`] (a number arrived) or [`Self::give_up`] (the walk ended without one);
    /// while it is set the `Size` row reads [`CALCULATING`] (§11.3).
    pub warming: Option<(AbsPath, usize)>,
    /// The warming job, for the shell's job strip.
    #[allow(dead_code)]
    pub job: Option<JobId>,
    /// The origin the size job answers to (`None` until one is running). Doubles as the "already
    /// asked" marker: [`Self::warm_size`] asks the engine exactly once per card, and the answer
    /// comes back through [`size_answered`], not through a poll.
    pub origin: Option<Origin>,
}

impl PropertiesDialog {
    /// A dialog over a filesystem path.
    #[must_use]
    pub fn local(slot: PaneSlot, abs: AbsPath, entry: Option<FileEntry>) -> Self {
        // A local subject with no row behind it is the directory the pane is *showing*, which
        // `base_rows` already prints as `Directory`: it is a directory, so it gets a directory's
        // size question (the walk, the `calculating…` row and the `Recalculate` verb) rather than
        // a file's `--` forever.
        let is_dir = entry.as_ref().is_none_or(|e| e.is_dir);
        let mut rows = base_rows(&Subject::Local {
            abs: abs.clone(),
            entry: entry.clone(),
        });
        let size_row = rows.len();
        push_size_rows(&mut rows, entry.as_ref(), is_dir);
        let warming = is_dir.then(|| (abs.clone(), size_row));
        Self {
            slot,
            subject: Subject::Local { abs, entry },
            rows,
            status: None,
            // A directory's size is a walk: unknown now, and the row says so (D11).
            warming,
            job: None,
            origin: None,
        }
    }

    /// A dialog over an archive path, filled from `Session::archive_props` (the caller runs the read
    /// so the error text lands in [`Self::status`] rather than in an empty dialog).
    #[must_use]
    pub fn archive(
        slot: PaneSlot,
        path: FsPath,
        entry: Option<FileEntry>,
        props: Result<zenman_core::services::archive::ArchiveProps, zenman_core::error::CoreError>,
    ) -> Self {
        let subject = Subject::Archive { path, entry };
        let mut rows = base_rows(&subject);
        match props {
            Ok(props) => {
                rows.push(row("Container", subject.display()));
                rows.push(row("Format", format!("{:?}", props.format).to_lowercase()));
                rows.push(row("Store depth", props.depth.to_string()));
                rows.push(row(
                    "Compressed size (container)",
                    format_size(props.host_bytes),
                ));
                rows.push(row("Uncompressed total", format_size(props.total_bytes)));
                rows.push(row(
                    "Members",
                    format!(
                        "{} ({} files, {} directories)",
                        props.entries, props.files, props.dirs
                    ),
                ));
                rows.push(row("Encrypted members", props.encrypted.to_string()));
                rows.push(row("Nested archives", props.nested.to_string()));
            }
            Err(e) => {
                // The typed message, inline (encrypted / corrupt / modified all read differently).
                rows.push(row("Container", subject.display()));
                return Self {
                    slot,
                    subject,
                    rows,
                    status: Some(e.user_message()),
                    warming: None,
                    job: None,
                    origin: None,
                };
            }
        }
        Self {
            slot,
            subject,
            rows,
            status: None,
            warming: None,
            job: None,
            origin: None,
        }
    }

    /// Ask the engine for a directory's size, **once**, and take the answer from the cache
    /// afterwards (`Session::dir_size` warms the very cache its own `Receipt::Done` answers from).
    ///
    /// The frame after the first this function does nothing at all: `origin` is the "already asked"
    /// marker, and the number arrives through [`size_answered`] when the walk's broadcast does. The
    /// version this replaces called `cached_dir_sizes` on every frame while the walk ran, which is a
    /// store read transaction per frame for a row that could only repaint the same word (§11.3, and
    /// §10's rule that the read path owns the reads).
    pub fn warm_size(&mut self, app: &mut ZenApp) {
        let Some((path, _)) = self.warming.clone() else {
            return;
        };
        if self.origin.is_some() {
            // Asked already, and the answer has not come yet: `calculating…`, and no engine call.
            return;
        }
        let origin = app.session.next_origin();
        match app.session.dir_size(&path, origin) {
            // A clean row — possibly written by an earlier run of the program, which is the point of
            // the feature (§1.2) — answers in the frame the card opened.
            Receipt::Done(stat) => self.apply_size(&stat),
            Receipt::Running { job, origin } => {
                if let Some(info) = app.session.job_info(job) {
                    app.jobs.track(info, Some(self.slot), None);
                }
                self.job = Some(job);
                self.origin = Some(origin);
                // §11.3's explicit state: the walk is running, and the row says so instead of
                // leaving the reader to tell "measuring" from "no size".
                self.set_size_row(CALCULATING, None);
            }
        }
    }

    /// Rewrite the size row from a real answer.
    fn apply_size(&mut self, stat: &DirSizeStat) {
        self.set_size_row(&format_size(stat.bytes), Some(stat.files_count));
        self.warming = None;
    }

    /// The walk ended without an answer (failed, or cancelled): the row goes back to the honest
    /// `--`, because a `calculating…` that will never land is a promise the shell cannot keep —
    /// and `--` is what D11 says about a number the engine does not have.
    fn give_up(&mut self) {
        // The `Files` row was never filled (an answer arrives for both rows together, or not at
        // all), so only the row that said `calculating…` has to be taken back to `--`.
        self.set_size_row(UNKNOWN, None);
        self.warming = None;
    }

    /// Write the two size rows by index. `files == None` leaves the `Files` row alone — which is the
    /// `calculating…` and `give_up` case, where there is no count to tell — and `Some(0)` writes a
    /// real zero, because a walked empty directory has *measured* nothing inside it (D11 cuts both
    /// ways: unknown is not zero, and a measured zero is not unknown). The one place that knows
    /// where the rows live.
    fn set_size_row(&mut self, value: &str, files: Option<u64>) {
        let Some((_, ix)) = self.warming else {
            return;
        };
        if let Some(row) = self.rows.get_mut(ix) {
            row.value = value.to_string();
        }
        if let Some(files) = files
            && let Some(row) = self.rows.get_mut(ix + 1)
        {
            row.value = files.to_string();
        }
    }

    /// The subject a `Recalculate` may re-measure: a local **directory**, whether or not the cache
    /// has ever seen it (§11.3 — the same verb as the hold, and the hold works on an un-cached
    /// folder). Not a file (its row already carries its size, §1.7) and not a member (archive sizes
    /// are §17.2, not built).
    #[must_use]
    pub fn recalc_target(&self) -> Option<AbsPath> {
        match &self.subject {
            Subject::Local { abs, entry } if entry.as_ref().is_none_or(|e| e.is_dir) => {
                Some(abs.clone())
            }
            _ => None,
        }
    }

    /// Draw it; `Some(answer)` once closed. The size answer arrives through [`tick`], which is the
    /// only place this dialog touches the engine (a draw never does — plan §4.1).
    pub fn show(&mut self, ui: &mut Ui, tokens: &Tokens) -> Option<Answer> {
        let escape = consume_key(ui, Key::Escape);
        let mut close = escape;
        let mut recalculate = false;
        let width = tokens.action_log_width;
        let rows = self.rows.clone();
        let status = self.status.clone();
        // The card's one verb besides closing: a local directory, whether or not the cache has ever
        // seen it (§11.3).
        let target = self.recalc_target();
        let kind = DialogKind::Properties {
            slot: self.slot,
            path: self.subject.display(),
            subject: target.clone(),
        };
        Area::new(ui.scope_id().with("zenman-properties"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(Order::Foreground)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                super::confirm::modal_frame(tokens, ui, width, |ui| {
                    ui.label(RichText::new("Properties").color(tokens.text_main).strong());
                    ui.separator();
                    for row in &rows {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&row.label).color(tokens.text_muted).strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(RichText::new(&row.value).color(tokens.text_main));
                                },
                            );
                        });
                    }
                    if let Some(status) = &status {
                        ui.label(RichText::new(status).color(tokens.danger));
                    }
                    ui.separator();
                    // The two-button row of `dialogs::prompt`: the verb the user came for first, the
                    // dismissal after it, both in the theme's own colours and no measurement here.
                    ui.horizontal(|ui| {
                        if target.is_some()
                            && ui
                                .button(RichText::new("Recalculate").color(tokens.text_main))
                                .clicked()
                        {
                            recalculate = true;
                        }
                        if ui
                            .button(RichText::new("Close").color(tokens.text_main))
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            });
        // The pointer outranks the key it happened to share a frame with: `Recalculate` is a request,
        // and [`recalculate`] re-opens the same card one frame later, so the user never sees it go.
        if recalculate {
            return Some(Answer::Button {
                kind,
                choice: Choice::Recalculate,
            });
        }
        if close {
            return Some(Answer::Button {
                kind,
                choice: Choice::Cancel,
            });
        }
        None
    }
}

/// §11.3's `Recalculate`: forget the cached rows, ask for a fresh measurement, and put the card back
/// on screen with its `Size` row at [`CALCULATING`].
///
/// The card is **rebuilt** rather than kept open, because the button's press is an [`Answer`] and an
/// answer closes the dialog — [`super::Dialogs::show`] has one rule for every card, and a card that
/// closes the shell's modal slot on the way out cannot also stay in it. The rebuild is the same card
/// from the user's side (same subject, same rows, same `Area` id, one frame later), and it keeps the
/// rule that matters: the `Session` call happens in the answer seam, not inside a draw.
pub fn recalculate(app: &mut ZenApp, slot: PaneSlot, abs: AbsPath) {
    let origin = app.session.next_origin();
    let entry = row_for(app, slot, &abs);
    let mut dialog = PropertiesDialog::local(slot, abs.clone(), entry);
    match app.session.dir_size_fresh(&abs, origin) {
        // A fresh walk is a job by construction (§8.7), so `Done` here is the surprise rather than
        // the plan — but the number is the right one to paint either way.
        Receipt::Done(stat) => dialog.apply_size(&stat),
        Receipt::Running { job, origin } => {
            if let Some(info) = app.session.job_info(job) {
                app.jobs.track(info, Some(slot), None);
            }
            dialog.job = Some(job);
            dialog.origin = Some(origin);
            dialog.set_size_row(CALCULATING, None);
        }
    }
    // The slot is free by now (`Dialogs::show` cleared it before the answers were dispatched), so a
    // refusal here would mean a *different* card opened in the same frame — which is the caller's
    // business to keep, not this one's to overwrite. Hence the discarded `bool`, not a silent
    // failure: the walk runs regardless, and the listing's row is the other half of the answer.
    let _ = app.open_dialog(Dialog::Properties(dialog));
}

/// Deliver a finished walk to the open card (§11.3). The number arrives **with the event** —
/// `EngineEvent::DirSizeReady` carries the [`DirSizeStat`] — so the card never reads the cache to
/// find out whether it may stop waiting, which is what a frame must not do.
pub fn size_answered(app: &mut ZenApp, path: &AbsPath, stat: &DirSizeStat) {
    amend(app, |dialog| {
        if dialog
            .warming
            .as_ref()
            .is_some_and(|(waiting, _)| waiting == path)
        {
            dialog.apply_size(stat);
        }
    });
}

/// The walk the card waits for ended without an answer (failed, cancelled): the row goes back to
/// [`UNKNOWN`], because a `calculating…` that will never land is a promise the shell cannot keep.
/// The failure itself is the job strip's toast ([`crate::jobs_ui`]), not this card's message.
pub fn walk_aborted(app: &mut ZenApp, origin: Origin) {
    amend(app, |dialog| {
        if dialog.origin == Some(origin) {
            dialog.give_up();
        }
    });
}

/// Run `f` on the open Properties card, if one is open (the same `take`/`put` rule as [`tick`]: the
/// frame's owner is [`ZenApp`], and a dialog that needs it must be lifted out between the two).
fn amend(app: &mut ZenApp, f: impl FnOnce(&mut PropertiesDialog)) {
    if !matches!(app.dialogs.active(), Some(Dialog::Properties(_))) {
        return;
    }
    let Some(Dialog::Properties(mut dialog)) = app.dialogs.take() else {
        return;
    };
    f(&mut dialog);
    app.dialogs.put(Dialog::Properties(dialog));
}

/// The listing's row for `abs`, when the pane still shows one: it is where the card's
/// Permissions/Modified rows come from, and its absence is the pane's own directory (which
/// `base_rows` prints as a `Directory` with unknown dates).
fn row_for(app: &ZenApp, slot: PaneSlot, abs: &AbsPath) -> Option<FileEntry> {
    let tab = app.model.panes.get(&slot)?.active_tab()?;
    tab.entries
        .entries
        .iter()
        .find(|entry| tab.row_abs(entry).as_ref() == Some(abs))
        .cloned()
}

/// One row, tersely.
fn row(label: &str, value: impl Into<String>) -> PropRow {
    PropRow {
        label: label.to_string(),
        value: value.into(),
    }
}

/// The fields both subjects answer: name, type, path, and (for a member) where it lives.
fn base_rows(subject: &Subject) -> Vec<PropRow> {
    let entry = match subject {
        Subject::Local { entry, .. } | Subject::Archive { entry, .. } => entry.as_ref(),
    };
    let name = entry
        .map(|e| e.name.clone())
        .or_else(|| {
            subject
                .display()
                .rsplit('/')
                .next()
                .map(|s: &str| s.to_string())
        })
        .unwrap_or_default();
    let kind = match entry {
        Some(e) if e.is_dir => "Directory",
        Some(e) if e.is_symlink => "Symbolic link",
        Some(_) => "File",
        None if subject.is_archive() => "Archive",
        None => "Directory",
    };
    let mut rows = vec![
        row("Name", if name.is_empty() { "/" } else { &name }),
        row("Type", kind),
        row("Path", subject.display()),
    ];
    if let Some(e) = entry {
        rows.push(row("Permissions", e.mode.as_str()));
        if let Some(mtime) = &e.mod_time {
            rows.push(row("Modified", mtime.format("%Y %b %e, %H:%M").to_string()));
        } else {
            rows.push(row("Modified", UNKNOWN));
        }
    }
    // The fields the wire never carried (plan §2.4: Go's `FileEntry` has no uid/gid, no atime, and no
    // symlink target) — printed as unknown, because an empty value would read as "none".
    rows.push(row("Accessed", UNKNOWN));
    rows.push(row("Owner / group", UNKNOWN));
    if subject.is_archive() {
        rows.push(row("Archive membership", "yes"));
    }
    rows
}

/// The size block: a file's own size, or a directory's (unknown until the walk answers).
fn push_size_rows(rows: &mut Vec<PropRow>, entry: Option<&FileEntry>, is_dir: bool) {
    if is_dir {
        // Both cells are the walk's answer, which does not exist yet: `--`, never `0` (D11).
        rows.push(row("Size", UNKNOWN));
        rows.push(row("Files", UNKNOWN));
    } else {
        let size = entry.map_or_else(
            || UNKNOWN.to_string(),
            |e| format_size(e.size.max(0) as u64),
        );
        rows.push(row("Size", size));
        rows.push(row(
            "Files",
            entry
                .and_then(|e| e.files_count)
                .map_or_else(|| UNKNOWN.to_string(), |n| n.to_string()),
        ));
    }
}

/// Poll the open Properties dialog once per frame (the shell's `logic`, next to the job drain):
/// the frame that opens the card asks the engine for a directory's size, and **only** that frame —
/// the answer is delivered by [`size_answered`] from the event drain, because a frame must not read
/// the size cache to find out whether a walk has finished (§11.3; the drawing half never touches
/// the engine either).
pub fn tick(app: &mut ZenApp) {
    // Ask before lifting: `take` removes, and a lifted prompt the caller does not put back is a
    // dialog that vanished on a frame that only meant to look at it.
    if !matches!(app.dialogs.active(), Some(Dialog::Properties(_))) {
        return;
    }
    let Some(Dialog::Properties(mut dialog)) = app.dialogs.take() else {
        return;
    };
    dialog.warm_size(app);
    app.dialogs.put(Dialog::Properties(dialog));
}

/// Open Properties for the pane's selection, or for its directory when nothing is selected.
///
/// The archive branch is §7 row 13's criterion: the *same* chord, the *same* dialog, the archive
/// payload. The listing read that failed is reported in the dialog, not swallowed.
pub fn open(app: &mut ZenApp, slot: PaneSlot) {
    let Some(tab) = app.model.panes.get(&slot).and_then(|p| p.active_tab()) else {
        app.notices
            .post(crate::widgets::toast::Level::Warning, "no tab to inspect");
        return;
    };
    let in_archive = matches!(tab.path.store, VfsKind::Archive { .. });
    // The first selected row in listing order (Go's `selectedPaths.values().next()`); no selection
    // means the directory the pane is showing.
    let selected = tab
        .entries
        .entries
        .iter()
        .find(|e| tab.sel.keys().contains(crate::state::Tab::row_key(e)))
        .cloned();
    // The selected row's own path, store-correct in both stores (`Tab::row_fs`): the two cases used
    // to spell the same `join_rel` here, which is right for a host listing and wrong for a member.
    let path = match &selected {
        Some(entry) => tab
            .row_fs(entry)
            .or_else(|| tab.path.join(&entry.name).ok()),
        None => Some(tab.path.clone()),
    };
    let Some(path) = path else {
        app.notices
            .post(crate::widgets::toast::Level::Error, "cannot read this path");
        return;
    };
    if in_archive {
        let props = app.session.archive_props(&path);
        let dialog = PropertiesDialog::archive(slot, path, selected, props);
        // `open_dialog` does the "already open" toast itself; a second one would double up.
        let _ = app.open_dialog(super::Dialog::Properties(dialog));
        return;
    }
    let Some(abs) = path.host_abs() else {
        app.notices
            .post(crate::widgets::toast::Level::Error, "cannot read this path");
        return;
    };
    let dialog = PropertiesDialog::local(slot, abs, selected);
    let _ = app.open_dialog(super::Dialog::Properties(dialog));
}

//! Paste: guard, place, log, invalidate (plan §5.3 `ops/paste.rs`, Go `handlePaste` `api/ops.go:226-366`
//! and `handlePasteLink` `:839-917`).
//!
//! This is the piece that turns a selection and a destination into work, and it is deliberately *not*
//! where the copying lives — [`crate::ops::copy`] and [`crate::ops::r#move`] own that, so a collision is
//! answered identically whichever way the bytes go.
//!
//! The shape of the answer differs from Go's in one load-bearing way: Go accumulated one `lastErr` and
//! returned a 500 that named the last failure while having already placed the earlier files
//! (`api/ops.go:313-338,346-349`). Here every source gets its own [`PasteOutcome`] — placed, skipped with
//! a reason, or failed with a typed error — and the operation as a whole only fails when *nothing could
//! even be attempted* (a wholly refused selection, a cancelled job, a platform that cannot make links).
//!
//! The undo-log record is appended by the caller ([`crate::Session::paste`]), after the walk, and carries
//! the sources that actually landed — plan F3's rule for a delete is used here too: the record describes
//! the work that ran, so a revert never has to guess.
//!
//! # Sources are [`FsPath`]s; this module's `paste` runs on the host
//!
//! A selection may name archive members, so [`PasteReq::sources`] is the store-typed path and
//! [`PasteReq::split`] is the read that separates it into (host, members). The `paste` below is the
//! **host executor**: it resolves each source to its [`AbsPath`] host and copies real files; a member
//! source that reaches it is a [`CoreError::VfsReadOnly`] outcome (unreachable through
//! [`Session::paste`](crate::Session::paste), which routes a member queue to the extract path — the
//! Failed answer exists for the caller that does not, and it is per-source because a queue that is
//! half-refused must still say so per source). The destination is always a host directory: writing
//! *into* an archive stays refused (`ops::guard::vfs_write_guard`).
//!
//! A member source is logged as its [`FsPath::Display`] string (`/a/b.zip/inner`), which is what lets
//! `history::revert` recompute the placed name from the source's last segment under `dest`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::error::CoreError;
use crate::history::codec::{ActionEntry, ActionType};
use crate::history::store::LogId;
use crate::jobs::{CancelToken, block_on};
use crate::ops::copy::{CopyStats, copy_item};
use crate::ops::guard::{SourceGuard, SourceReject};
use crate::ops::r#move::{MoveStats, move_item};
use crate::ops::{ConflictPolicy, ProgressSink};
use crate::path::{AbsPath, FsPath, VfsKind};
use crate::platform::{Env, LinkItem};

/// Go's `trackEntries` threshold (`api/ops.go:311`): past 100 sources it stopped describing the results and
/// told the client to reload the directory instead. Ledger #12 — kept, because it is a real payload
/// decision and the UI's "reload quietly" path is built on it.
pub const TRACK_ENTRIES_CAP: usize = 100;

/// Which of Go's three paste handlers this request is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteMode {
    /// `handlePaste` with a `copy` clipboard (`api/ops.go:325`).
    Copy,
    /// `handlePaste` with a `cut` clipboard (`api/ops.go:321`): the sources are gone when it returns.
    Cut,
    /// `handlePasteLink` (`api/ops.go:839`): symlinks at the destination, sources untouched.
    Link,
}

impl PasteMode {
    /// The action type the undo-log record carries (`ActionPasteCopy`/`ActionPasteMove`/`ActionPasteLink`,
    /// `api/ops.go:352-355` and `:913`).
    #[must_use]
    pub const fn action(self) -> ActionType {
        match self {
            Self::Copy => ActionType::PASTE_COPY,
            Self::Cut => ActionType::PASTE_MOVE,
            Self::Link => ActionType::PASTE_LINK,
        }
    }
}

/// One paste, already resolved to concrete sources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteReq {
    /// What the selection holds — host paths and archive members alike; the containment guard expands
    /// and checks the host half (see [`Self::split`]).
    pub sources: Vec<FsPath>,
    /// The destination **directory**, already known writable.
    pub dest: AbsPath,
    /// Copy, cut or link.
    pub mode: PasteMode,
    /// What a taken destination name means.
    pub policy: ConflictPolicy,
}

impl PasteReq {
    /// Split the queue into `(host, members)` — the two executors' routing key.
    ///
    /// The host half keeps the queue's order, which is what the containment guard walks; a member
    /// contributes nothing to it (its container is *not* a source — pasting the zip when the user
    /// queued `box.zip/inner` is the bug this split exists to prevent).
    #[must_use]
    pub fn split(&self) -> (Vec<AbsPath>, Vec<FsPath>) {
        let mut host = Vec::new();
        let mut members = Vec::new();
        for source in &self.sources {
            if matches!(source.store, VfsKind::Fs) {
                host.extend(source.host_abs());
            } else {
                members.push(source.clone());
            }
        }
        (host, members)
    }
}

/// One source's result.
#[derive(Clone, Debug)]
pub enum PasteOutcome {
    /// The bytes/link landed at `target`.
    Placed {
        /// What was read — an archive member for an extract paste, a host path otherwise.
        source: FsPath,
        /// Where it landed — [`ConflictPolicy::Rename`] can move it off the proposed name.
        target: AbsPath,
    },
    /// Nothing was written, for a reason the UI has to say out loud (plan F12).
    Skipped {
        /// The source that was left where it was.
        source: FsPath,
        /// The destination that was already occupied.
        target: AbsPath,
        /// Why.
        reason: SkipReason,
    },
    /// The attempt failed; the other sources are unaffected.
    Failed {
        /// The source that could not be placed.
        source: FsPath,
        /// The destination it failed against.
        target: AbsPath,
        /// Why, shared so the report stays `Clone` (plan §9.1).
        error: Arc<CoreError>,
    },
}

impl PasteOutcome {
    /// The source this outcome is about.
    #[must_use]
    pub fn source(&self) -> &FsPath {
        match self {
            Self::Placed { source, .. }
            | Self::Skipped { source, .. }
            | Self::Failed { source, .. } => source,
        }
    }

    /// Two outcomes are equal when they name the same source, target and — for a failure — the same
    /// error *kind and message*. `CoreError` itself is not `PartialEq` (it carries an `io::Error`), and
    /// making it so would mean comparing OS error strings; the two accessors that are already the UI's
    /// answer are what a test should be comparing anyway.
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        let (sp, op) = (self.source(), other.source());
        if sp != op {
            return false;
        }
        match (self, other) {
            (Self::Placed { target: a, .. }, Self::Placed { target: b, .. }) => a == b,
            (
                Self::Skipped {
                    target: a,
                    reason: ra,
                    ..
                },
                Self::Skipped {
                    target: b,
                    reason: rb,
                    ..
                },
            ) => a == b && ra == rb,
            (Self::Failed { error: a, .. }, Self::Failed { error: b, .. }) => {
                a.kind() == b.kind() && a.user_message() == b.user_message()
            }
            _ => false,
        }
    }
}

/// Why a source was not placed even though nothing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// The destination name was occupied and the policy was [`ConflictPolicy::SkipExisting`] — Go's silent
    /// `copyFile` skip (ledger #9), now reported.
    Existing,
    /// The source **is** the destination's own entry (a same-place paste, brief C) and the policy was
    /// [`ConflictPolicy::SkipExisting`]: nothing was written because the entry already sits exactly
    /// where it was asked to land.
    SamePlace,
}

/// One queued name that a paste would land on a name the destination already holds — the pre-flight
/// answer behind the shell's conflict card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Collision {
    /// The basename, which is the name the paste answers at.
    pub name: String,
    /// What is in the way. A directory means [`ConflictPolicy::Overwrite`] *merges* the pair while the
    /// other two answers keep them apart; a file means one file replaces another. The card has to say
    /// which of the two the user is answering for — Go could not, because it merged either way
    /// (`api/ops.go:257-262`, ledger #8/#19).
    pub is_dir: bool,
}

/// Which of the queued sources already has a name at `dest`.
///
/// One [`std::fs::symlink_metadata`] per source and nothing else: no directory listing is read, so no
/// page cap, no cache tier and no cold-start blind spot sits between the question and its answer. At the
/// scale this file is about — a folder whose destination already holds a partial copy of it — a pre-flight
/// that could not see the name is a pre-flight that destroys a tree.
///
/// The kind is the *link's own* kind, not what it points at, because that is what [`ConflictPolicy`] can
/// act on: a symlink to a directory is not a merge candidate.
///
/// An unreadable destination answers "no collisions", which is the same answer the guard gives: the check
/// that can fail loudly is the one the write itself makes, and the policy it fails into is the safe one.
#[must_use]
pub fn collisions(dest: &AbsPath, sources: &[FsPath]) -> Vec<Collision> {
    let mut out: Vec<Collision> = Vec::new();
    for source in sources {
        // The name a paste answers at: the basename for a host path, the member's own name for an
        // archive path — which is where `Session::paste_members` re-roots it.
        let Some(name) = source.last_segment() else {
            continue;
        };
        if out.iter().any(|seen| seen.name == name) {
            continue;
        }
        let Ok(target) = dest.join(name) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(target.as_path()) else {
            continue;
        };
        out.push(Collision {
            name: name.to_string(),
            is_dir: meta.is_dir(),
        });
    }
    out
}

/// Everything one paste did.
#[derive(Clone, Debug)]
pub struct PasteReport {
    /// Which handler this was.
    pub mode: PasteMode,
    /// The destination directory.
    pub dest: AbsPath,
    /// One entry per allowed source, in guard order.
    pub outcomes: Vec<PasteOutcome>,
    /// The sources the containment guard refused, with the reason (`api/ops.go:309`'s silent `continue`).
    pub rejected: Vec<(FsPath, SourceReject)>,
    /// Names of the directory-onto-directory pairings that merged — the payload of Go's
    /// `status:"conflict"` answer (ledger #8), which the UI turns into the merge confirmation instead of
    /// a second round trip.
    pub conflicts: Vec<String>,
    /// Bytes written (0 for a same-device cut, which renames).
    pub bytes: u64,
    /// Entries written or moved.
    pub files: u64,
    /// Go's `reload_required` (`api/ops.go:363`): `true` when the selection was too large to describe.
    pub reload_required: bool,
    /// The undo-log record's id, once the caller has appended it.
    pub log_id: Option<LogId>,
}

impl PasteReport {
    /// The sources that actually landed, in order — what the log record carries and what a revert reads.
    #[must_use]
    pub fn placed(&self) -> Vec<(&FsPath, &AbsPath)> {
        self.outcomes
            .iter()
            .filter_map(|o| match o {
                PasteOutcome::Placed { source, target } => Some((source, target)),
                _ => None,
            })
            .collect()
    }

    /// The skipped sources.
    #[must_use]
    pub fn skipped(&self) -> Vec<&FsPath> {
        self.outcomes
            .iter()
            .filter_map(|o| match o {
                PasteOutcome::Skipped { source, .. } => Some(source),
                _ => None,
            })
            .collect()
    }

    /// The failed sources, each with its error.
    #[must_use]
    pub fn failed(&self) -> Vec<(&FsPath, &CoreError)> {
        self.outcomes
            .iter()
            .filter_map(|o| match o {
                PasteOutcome::Failed { source, error, .. } => Some((source, error.as_ref())),
                _ => None,
            })
            .collect()
    }

    /// `true` when nothing landed.
    #[must_use]
    pub fn placed_any(&self) -> bool {
        !self.placed().is_empty()
    }

    /// `true` when any source failed or was skipped — the condition for a warning toast (plan F12).
    #[must_use]
    pub fn incomplete(&self) -> bool {
        self.outcomes
            .iter()
            .any(|o| !matches!(o, PasteOutcome::Placed { .. }))
            || !self.rejected.is_empty()
    }

    /// The jobs-pane summary line.
    #[must_use]
    pub fn summary(&self) -> String {
        let placed = self.placed().len();
        let skipped = self.skipped().len();
        let failed = self.failed().len();
        let text = format!("{placed} placed, {skipped} skipped, {failed} failed");
        // Guard-refused rows are neither placed, skipped nor failed, and a reader who was promised
        // "N selected" is owed the difference — silently dropping them was the card's old sin.
        if self.rejected.is_empty() {
            text
        } else {
            format!("{text}; {} refused", self.rejected.len())
        }
    }

    /// The Go-parity log entry: `(action, placed sources, dest, "")` — the field roles of
    /// `GetLog().Append(logAction, paths, req.Dest, "")` (`api/ops.go:356`) and of the frozen
    /// `paste-copy`/`paste-move`/`paste-link` records in `tests/golden/log.json`.
    ///
    /// A source is logged as its [`FsPath::Display`] string: byte-identical to the old [`AbsPath`] text
    /// for a host path (the goldens do not move), and the member string (`/a/b.zip/inner`) for an
    /// extract paste — which is what lets `history::revert` recompute the placed name from the source's
    /// last segment under `dest` and delete exactly what was extracted.
    ///
    /// That recomputation is the whole vocabulary this frame can carry — sources, a destination, a
    /// name, never a target list (`docs/contracts.md`) — so a placement the walk moved *off* the
    /// recomputed name is left out of the record: one renamed by [`ConflictPolicy::Rename`] to
    /// `name-1`, and one
    /// that merged into a folder the destination already held. Naming either would make Undo delete the
    /// user's own pre-existing entry of that name, which is a worse failure than an undo that is not
    /// offered. [`Self::recomputable`] is the test, and it is the reason [`Self::conflicts`] exists.
    ///
    /// `None` when nothing landed: Go appended a record for a paste that placed nothing (it appended
    /// *before* checking `lastErr` in the link handler, `api/ops.go:913`), which is an undo entry for work
    /// that never ran.
    #[must_use]
    pub fn log_entry(&self) -> Option<ActionEntry> {
        let sources: Vec<String> = self
            .placed()
            .into_iter()
            .filter(|(source, target)| self.recomputable(source, target))
            .map(|(source, _)| source.to_string())
            .collect();
        if sources.is_empty() {
            return None;
        }
        Some(ActionEntry::new(
            self.mode.action(),
            sources,
            self.dest.to_string_lossy(),
            "",
        ))
    }

    /// `true` when a revert could find `target` again from the fields this record carries, which is what
    /// makes it safe to name `source` in it.
    fn recomputable(&self, source: &FsPath, target: &AbsPath) -> bool {
        let Some(name) = source.last_segment() else {
            return false;
        };
        // A merged folder: `dest/name` was the user's before the paste, and deleting it would delete
        // what was already inside it.
        if self.conflicts.iter().any(|merged| merged == name) {
            return false;
        }
        let under_dest = target.parent().is_some_and(|parent| parent == self.dest);
        let kept_its_name = target
            .file_name()
            .is_some_and(|file| file == std::ffi::OsStr::new(name));
        under_dest && kept_its_name
    }
}

impl std::cmp::PartialEq for PasteOutcome {
    fn eq(&self, other: &Self) -> bool {
        self.same_as(other)
    }
}

/// The report's `PartialEq` is field-wise, with [`PasteOutcome`]'s error comparison inside it — needed
/// because [`crate::events::JobPayload`] is `PartialEq` and carries this.
impl std::cmp::PartialEq for PasteReport {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.dest == other.dest
            && self.outcomes.len() == other.outcomes.len()
            && self
                .outcomes
                .iter()
                .zip(other.outcomes.iter())
                .all(|(a, b)| a.same_as(b))
            && self.rejected == other.rejected
            && self.conflicts == other.conflicts
            && self.bytes == other.bytes
            && self.files == other.files
            && self.reload_required == other.reload_required
            && self.log_id == other.log_id
    }
}

/// Run one paste.
///
/// `env` is asked only for the two platform answers the engine cannot derive: whether symlinks exist
/// (a copied tree recreates them or follows them) and, in [`PasteMode::Link`], the link creation itself.
/// `fs` is the [`MoveFs`] seam the cut path renames through.
///
/// This is the **host** executor: each guard row names an [`AbsPath`] source (the host of the queue
/// entry it came from — see [`PasteReq::split`], which is what `Session::paste` feeds the guard), and
/// the outcome carries the [`FsPath`] it was queued as. A queue entry whose store is an archive cannot
/// be read here; it gets a per-source [`CoreError::VfsReadOnly`] failure instead of a copy of its
/// container. `Session::paste` never routes members this far — it sends them to the extract path.
///
/// `Err` means the paste did not start: an empty selection, a wholly refused one
/// ([`CoreError::DestInsideSource`], or [`CoreError::SamePlace`] when every refusal was the source
/// sitting in the destination already), an unsupported link platform, or cancellation. Per-source
/// failures are in the report.
///
/// # Errors
/// See above; every inner failure — including a member source, which is unreadable from this executor
/// — is a [`PasteOutcome::Failed`], never an `Err`.
pub fn paste(
    env: &dyn Env,
    fs: &dyn crate::ops::r#move::MoveFs,
    req: &PasteReq,
    guard: &SourceGuard,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<PasteReport, CoreError> {
    let symlinks = env.supports_symlink().unwrap_or(false);
    let mut report = PasteReport {
        mode: req.mode,
        dest: req.dest.clone(),
        outcomes: Vec::with_capacity(guard.allowed.len()),
        rejected: guard
            .rejected
            .iter()
            .map(|(s, why)| (FsPath::from_abs(s.clone()), *why))
            .collect(),
        conflicts: Vec::new(),
        bytes: 0,
        files: 0,
        reload_required: guard.allowed.len() > TRACK_ENTRIES_CAP,
        log_id: None,
    };

    let queue = queue_index(req);

    if req.mode == PasteMode::Link {
        let items = link_items(&queue, guard, req.policy.clone(), progress, &mut report)?;
        if !items.is_empty() {
            block_on(env.paste_link(&items))??;
        }
        return Ok(report);
    }

    for allowed in &guard.allowed {
        cancel.check()?;
        let source = queued_source(&queue, &allowed.source);
        if source.store.is_archive() {
            // The one case the type cannot prevent a direct caller from asking: refuse *this source*,
            // do not read its container (`Session` routes members away; this is the belt).
            let path = source.to_string();
            report.outcomes.push(PasteOutcome::Failed {
                source,
                target: allowed.target.clone(),
                error: Arc::new(CoreError::VfsReadOnly { path }),
            });
            continue;
        }
        let mut target = allowed.target.clone();
        if target == allowed.source {
            // A rescued same-place row (`SourceGuard::take_same_place_rescues` left `target == source`):
            // the answer comes from the policy against the name the destination already holds, before
            // any executor sees a path pair the executor would (rightly) refuse.
            match req.policy {
                ConflictPolicy::SkipExisting => {
                    // A handled skip is still a handled entry: the counted unit for this top
                    // source must complete too, or the bar stalls exactly where an honest
                    // no-op landed.
                    progress.advance(0, 1, &name_of(&target));
                    report.outcomes.push(PasteOutcome::Skipped {
                        source,
                        target,
                        reason: SkipReason::SamePlace,
                    });
                    continue;
                }
                ConflictPolicy::Rename | ConflictPolicy::RenameTo(_) => {
                    let src_is_dir = std::fs::symlink_metadata(allowed.source.as_path())
                        .is_ok_and(|meta| meta.is_dir());
                    match req.policy.decide(src_is_dir, &allowed.target) {
                        // The taken name is the source itself, so `decide` answers with the fresh one
                        // (or the typed one); the placement lands there.
                        Ok(crate::ops::ConflictDecision::Rename(fresh)) => target = fresh,
                        // The name went free mid-race: the original target is the honest answer.
                        Ok(_) => {}
                        Err(e) => {
                            report.outcomes.push(PasteOutcome::Failed {
                                source,
                                target,
                                error: Arc::new(e),
                            });
                            continue;
                        }
                    }
                }
                // Overwrite never rescues (`take_same_place_rescues`); a hand-built guard row that
                // says otherwise still meets the executor's own self-copy refusal below.
                ConflictPolicy::Overwrite => {}
            }
        }
        if dir_onto_dir(&allowed.source, &target) && req.policy == ConflictPolicy::Overwrite {
            report.conflicts.push(name_of(&allowed.source));
        }
        let outcome = if req.mode == PasteMode::Cut {
            move_item(
                &allowed.source,
                &target,
                req.policy.clone(),
                fs,
                cancel,
                progress,
            )
            .map(|stats| (stats.dest.clone(), stats_into(&stats)))
        } else {
            copy_item(
                &allowed.source,
                &target,
                req.policy.clone(),
                symlinks,
                cancel,
                progress,
            )
            .map(|stats| (stats.dest.clone(), stats_into_copy(&stats)))
        };
        match outcome {
            Err(ref e) if matches!(e, CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => report.outcomes.push(PasteOutcome::Failed {
                source,
                target: target.clone(),
                error: Arc::new(e),
            }),
            Ok((dest, (bytes, files, dirs, skipped))) => {
                report.bytes += bytes;
                report.files += files + dirs;
                if let Some(reason) = skipped {
                    report.outcomes.push(PasteOutcome::Skipped {
                        source,
                        target: reason,
                        reason: SkipReason::Existing,
                    });
                } else {
                    report.outcomes.push(PasteOutcome::Placed {
                        source,
                        target: dest.unwrap_or(target),
                    });
                }
            }
        }
    }
    progress.advance(0, 0, "");
    Ok(report)
}

/// The queue keyed by the host path a guard row names — [`FsPath::host_abs`] is that relation
/// (the identity for a host entry, the container for a member). Keyed once per paste rather than
/// scanned per source: a 10 000-item `Cut Inside` paste must not cost the walk 10⁸ path comparisons.
/// Where two queue entries share one host (two members of one container) the first wins — this index
/// exists to *name* a member that reached the host executor, and a refusal that says "an archive"
/// rather than the exact member is still a refusal, not a wrong copy.
fn queue_index(req: &PasteReq) -> HashMap<AbsPath, FsPath> {
    let mut index = HashMap::with_capacity(req.sources.len());
    for source in &req.sources {
        if let Some(host) = source.host_abs() {
            index.entry(host).or_insert_with(|| source.clone());
        }
    }
    index
}

/// The queue entry a guard row came from: the guard speaks [`AbsPath`], the report speaks [`FsPath`].
/// A guard built without the matching queue entry falls back to the host form of the row.
fn queued_source(queue: &HashMap<AbsPath, FsPath>, host: &AbsPath) -> FsPath {
    queue
        .get(host)
        .cloned()
        .unwrap_or_else(|| FsPath::from_abs(host.clone()))
}

// -------------------------------------------------------------------------------------- internals

fn name_of(path: &AbsPath) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Go's conflict rule (`api/ops.go:257-262`): `os.Stat` on both sides, and both must be directories.
///
/// The destination side is the *link's own* kind, because that is what [`ConflictPolicy::decide`] can
/// merge into: a symlink to a directory is not a merge candidate, and naming one as a merge would put a
/// record in [`PasteReport::conflicts`] for a pairing that will not be described by the log.
fn dir_onto_dir(src: &AbsPath, dst: &AbsPath) -> bool {
    std::fs::symlink_metadata(src.as_path()).is_ok_and(|m| {
        m.is_dir() && std::fs::symlink_metadata(dst.as_path()).is_ok_and(|d| d.is_dir())
    })
}

/// Flatten the two stats shapes into the four numbers the report keeps.
fn stats_into(stats: &MoveStats) -> (u64, u64, u64, Option<AbsPath>) {
    (
        stats.bytes,
        stats.files,
        stats.dirs,
        stats.skipped.first().cloned(),
    )
}

fn stats_into_copy(stats: &CopyStats) -> (u64, u64, u64, Option<AbsPath>) {
    (
        stats.bytes,
        stats.files,
        stats.dirs,
        stats.skipped.first().cloned(),
    )
}

fn link_items(
    queue: &HashMap<AbsPath, FsPath>,
    guard: &SourceGuard,
    policy: ConflictPolicy,
    progress: &dyn ProgressSink,
    report: &mut PasteReport,
) -> Result<Vec<LinkItem>, CoreError> {
    let mut items = Vec::new();
    for allowed in &guard.allowed {
        let source = queued_source(queue, &allowed.source);
        if source.store.is_archive() {
            // A link to a member is not a thing another process could follow: same per-source refusal
            // the copy/cut walk gives it (`Session` refuses a member queue before `Link` is reached).
            let path = source.to_string();
            report.outcomes.push(PasteOutcome::Failed {
                source,
                target: allowed.target.clone(),
                error: Arc::new(CoreError::VfsReadOnly { path }),
            });
            continue;
        }
        // A rescued same-place row (`target == source`): `decide` already answers it — Skip for
        // `SkipExisting`, the fresh/typed name for the rename policies — only the *skip reason* must
        // say "already here", not "name occupied".
        let same_place = allowed.target == allowed.source;
        let target = match policy.decide(false, &allowed.target)? {
            crate::ops::ConflictDecision::Skip => {
                progress.advance(0, 1, &name_of(&allowed.target));
                report.outcomes.push(PasteOutcome::Skipped {
                    source,
                    target: allowed.target.clone(),
                    reason: if same_place {
                        SkipReason::SamePlace
                    } else {
                        SkipReason::Existing
                    },
                });
                continue;
            }
            crate::ops::ConflictDecision::Rename(new) => new,
            _ => allowed.target.clone(),
        };
        // Defensive: `decide` answers `Proceed` for a name whose holder vanished between the guard
        // and its own stat, and a symlink named after its own target is a loop. The rescue made
        // `target == source` reachable here, so refuse the shape outright.
        if target == allowed.source {
            progress.advance(0, 1, &name_of(&allowed.target));
            report.outcomes.push(PasteOutcome::Skipped {
                source,
                target: allowed.target.clone(),
                reason: SkipReason::SamePlace,
            });
            continue;
        }
        items.push(LinkItem {
            link: target,
            target: allowed.source.clone(),
        });
    }
    // The link handler has no per-item error channel (`Env::paste_link` reports one answer for the batch),
    // so every item it was given is reported as placed and the batch failure is the operation's.
    for item in &items {
        let source = guard
            .allowed
            .iter()
            .find(|a| a.target == item.link || a.source == item.target)
            .map(|a| queued_source(queue, &a.source));
        if let Some(source) = source {
            report.outcomes.push(PasteOutcome::Placed {
                source,
                target: item.link.clone(),
            });
        }
        // The batch answer was `Ok`, so this item stands placed: report its unit, which is the
        // one the count promised per top-level source.
        progress.advance(0, 1, &name_of(&item.link));
    }
    report.files += items.len() as u64;
    Ok(items)
}

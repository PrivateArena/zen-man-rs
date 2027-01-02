//! Transfer planning — the cheap scan that gives a paste honest totals before it moves a byte
//! (Transfer Center plan §3.1, §5-M0).
//!
//! The rule this module exists to enforce is the plan's "scan is as cheap as the work allows":
//! a cut the filesystem can answer with one `rename(2)` counts that one unit without walking at
//! all ([`count_units`]),
//! and the walk the other verbs do pay for is readdir-only ([`count_sources`] stats nothing
//! inside a subtree — `DirEntry::file_type()` arrives from the readdir itself, free on Linux, and
//! it does not *follow* links, so a linked directory counts as the one entry it is and is never
//! descended into; the aliasing stance is the Kevat study §2.10 one).
//!
//! Two things this module deliberately is **not**:
//!
//! * not a second guard — the containment table and the `dest.join(base(src))` target live in
//!   [`crate::ops::guard`] and are reused here, never re-derived (`ops/mod.rs`'s "no path logic of
//!   its own" rule);
//! * not an authority the paste defers to — [`count_units`] only *predicts* what the walk will
//!   report; `move_item`'s rename-first ladder stays the source of truth for what a cut does,
//!   exactly as plan §3.1 words it ("the scan only *predicts*").
//!
//! # The unit convention
//!
//! One unit is one report of the executor's own vocabulary: the count predicts what the walk
//! will say, never a tree it hopes the walk will visit. A verb that descends per entry (Copy,
//! a cross-device move) owes a unit per entry — every entry of the subtree plus the top source,
//! which is what [`count_sources`] sweeps and [`Counts`] sums without double-counting the top.
//! A verb whose `rename(2)` carries a subtree away inside a single report owes exactly that one
//! report, and only the merge — the one per-entry shape a cut can take — is descended, level by
//! spine level, exactly as far as the merge itself will go.
//!
//! Every one of those units is also *reported* as it is handled — files and links when they land,
//! directories when they are created (`copy_tree`), renamed or merged, and skipped entries when
//! they are skipped — so a finished paste reads `N of N items`, not a stall. Only entries that
//! failed to land leave their unit unreported, which is the bar telling the truth.

use crate::error::CoreError;
use crate::jobs::CancelToken;
use crate::ops::ConflictPolicy;
use crate::ops::paste::PasteMode;
use crate::path::AbsPath;

/// Entries between cancellation checks inside one directory during [`count_sources`]' walk.
const COUNT_CHECK_EVERY: u32 = 4096;

/// The below-the-top item counts of a [`count_sources`] walk (unit convention there).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// File-like entries below the top level: regular files, symlinks (a link to a directory is
    /// one entry here, never followed), and other non-directory nodes.
    pub files: u64,
    /// Directories walked below the top level. A top-level source that is a directory is not one
    /// of them: it is the caller's `+1` in [`Counts::units_for`].
    pub dirs: u64,
}

impl Counts {
    /// The paste's total items: every entry walked, plus `top_sources` — one unit per top-level
    /// source, which is what makes a provable rename one macro unit (plan §3.1, decision #3).
    #[must_use]
    pub const fn units_for(&self, top_sources: u64) -> u64 {
        self.files
            .saturating_add(self.dirs)
            .saturating_add(top_sources)
    }
}

/// Walk the sources counting entries: bounded stack, readdir only, no byte read, no per-entry
/// `stat`. Sorted order is irrelevant — counts do not care who came first.
///
/// Cancellation is checked per directory and every [`COUNT_CHECK_EVERY`] entries within one, so
/// even a single huge flat directory cannot sit out a stop; an already-requested token stops the
/// walk before its first directory.
///
/// # Errors
/// [`CoreError::Cancelled`] is the only failure that propagates. Everything else an unreadable
/// directory or a vanished source answers is an **undercount**: counting is advice for the
/// progress bar, and the paste itself reports the real error per source (plan §6.1's attributed
/// failures), so a counter must not be the thing that fails a job the walk could have run.
pub fn count_sources(sources: &[AbsPath], cancel: &CancelToken) -> Result<Counts, CoreError> {
    let mut counts = Counts::default();
    // The stack, not recursion: the same reason `copy_tree` carries one (worker stacks are small).
    let mut stack: Vec<AbsPath> = Vec::new();
    for source in sources {
        cancel.check()?;
        // One `lstat` per *top* source, the only stat this walk does: `DirEntry::file_type` only
        // exists inside a parent's readdir, and "is the source a directory" is exactly the seed
        // question. Its failure is not an error — a source that cannot be `lstat`ed is one unit
        // to the counter and a named failure to the paste.
        if !std::fs::symlink_metadata(source.as_path()).is_ok_and(|meta| meta.is_dir()) {
            continue; // a file, a link, a ghost: `units_for`'s top-level `+1` is its whole cost
        }
        stack.push(source.clone());
        while let Some(dir) = stack.pop() {
            cancel.check()?;
            let Ok(entries) = std::fs::read_dir(dir.as_path()) else {
                continue; // unreadable subtree: undercount, the walk will report it properly
            };
            let mut since_check = 0u32;
            for entry in entries.flatten() {
                since_check += 1;
                if since_check >= COUNT_CHECK_EVERY {
                    since_check = 0;
                    cancel.check()?;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    counts.dirs += 1;
                    // A `..`-clean absolute path extended by the readdir itself cannot fail to
                    // re-form; a failure would mean the entry vanished mid-walk, and losing its
                    // subtree from the count is the honest answer to that.
                    if let Ok(sub) = AbsPath::from_path(entry.path()) {
                        stack.push(sub);
                    }
                } else {
                    counts.files += 1;
                }
            }
        }
    }
    Ok(counts)
}

/// The paste's total units: one per report the executor will make, per the module's unit
/// convention.
///
/// Uncertainties fall conservative in the *walk* direction — a source whose device this platform
/// cannot read is counted as if it moves across devices (the full sweep), the same bias the
/// rename-first ladder answers with when it cannot prove the fast path.
pub fn count_units(
    sources: &[AbsPath],
    dest: &AbsPath,
    mode: PasteMode,
    policy: &ConflictPolicy,
    cancel: &CancelToken,
) -> Result<u64, CoreError> {
    let mut units = 0u64;
    for source in sources {
        cancel.check()?;
        units = units.saturating_add(match mode {
            // One symlink per top-level source, whatever it points at: the deep folder's
            // contents travel inside that single creation and are never visited.
            PasteMode::Link => 1,
            PasteMode::Copy => copy_units(source, cancel)?,
            PasteMode::Cut => cut_units(source, dest, policy, cancel)?,
        });
    }
    Ok(units)
}

/// The units a per-entry copy of `source` reports: every entry of its subtree, the top included.
fn copy_units(source: &AbsPath, cancel: &CancelToken) -> Result<u64, CoreError> {
    Ok(count_sources(std::slice::from_ref(source), cancel)?.units_for(1))
}

/// The units a cut of `source` into `dest` reports under `policy`.
fn cut_units(
    source: &AbsPath,
    dest: &AbsPath,
    policy: &ConflictPolicy,
    cancel: &CancelToken,
) -> Result<u64, CoreError> {
    // A rename is same-device between the source's parent and the destination; `EXDEV` sends
    // the move to the per-entry copy-and-delete fallback, whose walk is Copy's.
    let same_device = match (
        source.parent().as_ref().and_then(dev_of),
        dev_of(dest).or_else(|| dest.parent().as_ref().and_then(dev_of)),
    ) {
        (Some(src_parent), Some(dest_dev)) => src_parent == dest_dev,
        _ => false,
    };
    if !same_device {
        return copy_units(source, cancel);
    }
    if !matches!(policy, ConflictPolicy::Overwrite) {
        // Free name, blank folder, taken-file replacement, skipped whole, renamed aside:
        // one report for the entry however deep it is.
        return Ok(1);
    }
    // Overwrite's one per-entry shape: a directory meeting a non-empty directory merges.
    // The entry itself is one report whatever the merge decides, and only merged directories
    // are descended — exactly as far as [`crate::ops::r#move::merge_dir_into`] will walk.
    let mut units = 1u64;
    let Some(name) = source.file_name() else {
        return Ok(units);
    };
    let Ok(target) = dest.join(&name.to_string_lossy()) else {
        return Ok(units);
    };
    if !merges(source, &target) {
        return Ok(units);
    }
    let mut stack = vec![(source.clone(), target)];
    while let Some((dir, into)) = stack.pop() {
        cancel.check()?;
        let Ok(entries) = std::fs::read_dir(dir.as_path()) else {
            continue; // unreadable: the walk will report this directory's own failure
        };
        let mut since_check = 0u32;
        for entry in entries.flatten() {
            since_check += 1;
            if since_check >= COUNT_CHECK_EVERY {
                since_check = 0;
                cancel.check()?;
            }
            units = units.saturating_add(1);
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // A `..`-clean absolute path extended by the readdir itself cannot fail to re-form;
            // a vanished entry just loses its spine from the prediction, the honest answer.
            let Ok(sub) = AbsPath::from_path(entry.path()) else {
                continue;
            };
            let Ok(into_sub) = into.join(&name) else {
                continue;
            };
            if merges(&sub, &into_sub) {
                stack.push((sub, into_sub));
            }
        }
    }
    Ok(units)
}

/// `true` when moving `src` onto `target` becomes a merge walk instead of one `rename(2)`:
/// both are directories and the destination holds at least one entry (POSIX replaces an empty
/// directory, so a blank target keeps the cut at its single report).
fn merges(src: &AbsPath, target: &AbsPath) -> bool {
    std::fs::symlink_metadata(src.as_path()).is_ok_and(|meta| meta.is_dir())
        && std::fs::symlink_metadata(target.as_path()).is_ok_and(|meta| meta.is_dir())
        && !dir_is_empty(target)
}

/// `true` when `dir` exists, is a directory, and readdir answers no entries. An unreadable or
/// racy directory is *not* provably empty.
fn dir_is_empty(dir: &AbsPath) -> bool {
    match std::fs::read_dir(dir.as_path()) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => false,
    }
}

/// The device id `path` lives on, as `rename(2)` sees it. `None` where the platform has no
/// `st_dev` for the question to be meaningful — which [`count_units`] reads as "different
/// device", the conservative answer that sweeps the whole tree.
#[cfg(unix)]
fn dev_of(path: &AbsPath) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    // `metadata` follows a symlinked top source to its target's device, but a *link* source is
    // renamed as the link, whose device is its parent's — the callers therefore ask for the
    // source's parent and the destination, both plain directories.
    std::fs::metadata(path.as_path())
        .ok()
        .map(|meta| meta.dev())
}

#[cfg(not(unix))]
fn dev_of(_path: &AbsPath) -> Option<u64> {
    None
}

/// The free-space pre-flight comparison (plan §3.5: "refuse before writing, do not surprise the
/// user with a mid-walk `ENOSPC`").
///
/// `free` is the platform's answer for the destination volume — `None` whenever the platform has
/// no meter at all (the stub's `0/0`, Windows' typed refusal, a failed `statvfs`), and a platform
/// that cannot answer must not refuse. Per-file `ENOSPC` mid-run stays the walk's own error for
/// M1/M4; this predicate only covers the total the scan could prove up front.
///
/// # Errors
/// [`CoreError::NoSpace`] when the destination is known to be too small.
pub fn room_ok(dest: &AbsPath, need: u64, free: Option<u64>) -> Result<(), CoreError> {
    match free {
        Some(have) if need > have => Err(CoreError::NoSpace {
            dest: dest.to_string_lossy(),
            need,
            have,
        }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-flight comparison is a pure function, so the refusal matrix is testable without
    /// filling a disk (the contract file covers the walk; this covers the arithmetic).
    #[test]
    fn room_ok_refuses_only_a_known_short_destination() {
        let dest = AbsPath::from_path("/dest").expect("absolute");
        assert!(room_ok(&dest, 10, Some(10)).is_ok(), "exactly enough fits");
        assert!(room_ok(&dest, 10, Some(11)).is_ok());
        assert!(room_ok(&dest, 10, None).is_ok(), "no meter, no refusal");
        let err = room_ok(&dest, 11, Some(10)).expect_err("one byte short is a refusal");
        assert!(
            matches!(&err, CoreError::NoSpace { need, have, .. }
                if *need == 11 && *have == 10),
            "{err:?}"
        );
        assert_eq!(err.kind(), "no_space");
    }
}

//! Transfer planning — the cheap scan that gives a paste honest totals before it moves a byte
//! (Transfer Center plan §3.1, §5-M0).
//!
//! The rule this module exists to enforce is the plan's "scan is as cheap as the work allows":
//! a cut the filesystem can answer with one `rename(2)` never walks at all ([`needs_counting`]),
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
//! * not an authority the paste defers to — [`needs_counting`] only decides whether the count
//!   walk runs; `move_item`'s rename-first ladder stays the source of truth for what a cut does,
//!   exactly as plan §3.1 words it ("the scan only *predicts*").
//!
//! # The unit convention
//!
//! The paste's `total_files` is `counts.files + counts.dirs + sources.len()` (plan §5-M0: "every
//! walked entry **including** each top-level source itself — one rename = one unit"). To make
//! that sum exact without double-counting, [`Counts`] covers entries **below** the top level:
//! each top-level source contributes exactly one unit through `sources.len()`, whether it is a
//! file, a link, or a directory whose contents the walk counted separately.

use crate::error::CoreError;
use crate::jobs::CancelToken;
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

/// Does the worker need the count walk at all?
///
/// `false` only when the paste is a **cut** and every source resolves to a single `rename(2)` on
/// the destination's device: the target name is free, or the target is a directory that is empty
/// (POSIX `rename(2)` replaces an empty directory atomically — the same fast path
/// [`crate::ops::r#move::move_item`] takes at execute time), or neither side is a directory
/// (`rename(2)` replaces a file or a link). Copy and Link answer `true` — their work is per-entry
/// by definition.
///
/// Every uncertainty — an unstatable source, a path with no parent, a device identity this
/// platform cannot read (anything non-`unix`), a target whose emptiness cannot be proven —
/// answers `true`: a needless walk costs one readdir sweep, a missing total costs the bar.
#[must_use]
pub fn needs_counting(sources: &[AbsPath], dest: &AbsPath, mode: PasteMode) -> bool {
    if mode != PasteMode::Cut {
        return true;
    }
    if sources.is_empty() {
        return false; // nothing to count and nothing to rename; the caller never jobs this anyway
    }
    // The device the target lands *on* is the destination directory itself; its parent is the
    // fallback when the directory cannot be statted (which the guard has already refused).
    let Some(dest_dev) = dev_of(dest).or_else(|| dest.parent().as_ref().and_then(dev_of)) else {
        return true;
    };
    sources
        .iter()
        .any(|source| !is_single_rename(source, dest, dest_dev))
}

/// `true` when moving `source` into `dest` is one `rename(2)` on device `dest_dev`.
fn is_single_rename(source: &AbsPath, dest: &AbsPath, dest_dev: u64) -> bool {
    // The target name is `dest.join(base(source))` — the construction `ops::guard::AllowedSource`
    // already fixed on; re-derived here only because this predicate is a pure `(source, dest)`
    // function for the pre-submit decision (Kevat study §2.10: alias/containment logic lives in
    // one place, which is why the *containment* half is the guard's, never here).
    let Some(name) = source.file_name() else {
        return false; // a source with no name has no target; the guard refuses it upstream
    };
    let Ok(target) = dest.join(&name.to_string_lossy()) else {
        return false;
    };
    let Ok(src_meta) = std::fs::symlink_metadata(source.as_path()) else {
        return false;
    };
    // `rename(2)` is same-device between the source's parent and the destination directory;
    // across devices it answers `EXDEV` and the fallback walks per entry.
    let Some(src_parent_dev) = source.parent().as_ref().and_then(dev_of) else {
        return false;
    };
    if src_parent_dev != dest_dev {
        return false;
    }
    match std::fs::symlink_metadata(target.as_path()) {
        // Free name: one rename, whatever the source is.
        Err(_) => true,
        // A directory target is only a rename if it is provably empty (the same
        // "blank-dest single rename" the move's fast path uses); a file source onto a taken
        // directory is a refusal or a merge, never a rename.
        Ok(target_meta) if target_meta.is_dir() => src_meta.is_dir() && dir_is_empty(&target),
        // A file (or link) target: `rename(2)` replaces it in one call, and it replaces it
        // whatever the source is — a directory renamed onto a file answers `ENOTDIR`, though,
        // and that is the move's error path, not a rename outcome.
        Ok(_) => !src_meta.is_dir(),
    }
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
/// `st_dev` for the question to be meaningful — which [`needs_counting`] reads as "different
/// device", the conservative answer the brief pins.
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

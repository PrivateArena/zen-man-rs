//! Move = rename when the filesystem can do it, **copy-everything-then-delete-anything** when it cannot,
//! merge when a directory meets a directory (plan §5.3 `ops/move.rs`, Go `api/ops.go:710-811`).
//!
//! The three-way shape is Go's, and so is the reason for the [`MoveFs`] seam: `os.Rename` answers
//! `EXDEV` on a cross-device move, and the only way to test the fallback honestly is to inject that
//! answer (plan §5.3: "the `EXDEV` path is covered by an injected-failure seam, mocked in tests").
//!
//! # The one rule the fallback exists for
//!
//! A move must never end with the tree on both sides. So the cross-device path writes the *whole*
//! destination before it removes a *single* source entry ([`cross_device_dir`]), because the other
//! shape — copy one file, delete that file, repeat — leaves a tree split in half the moment anything
//! goes wrong on a 9 000-file walk: a dangling symlink, a read-only directory, a cancel, a full disk.
//! That shape is what this function used to be, and it is what ledger row 19 of `docs/contracts.md` records.
//!
//! Deviations from the reference, each named where the code does it:
//!
//! * `moveItem` errors when a *file* lands on an existing file (`api/ops.go:716-720`); here that is
//!   [`ConflictPolicy`] speaking, so copy and move answer a collision the same way (ledger #10 keeps the
//!   error as the `SkipExisting` outcome — reported, not silent).
//! * `mergeDirViaRename` fans the merge out over 64 goroutines (`api/ops.go:773-808`). Here it is a
//!   sequential walk: the whole operation already runs on a job thread (plan F1), and a deterministic
//!   order is what makes the undo-log record reproducible.
//! * the cross-device directory fallback is Go's `copyItem` **per child** (`api/ops.go:740-752`), which
//!   is the split-tree bug above. Here the copy half is the one engine a paste-copy uses —
//!   [`crate::ops::copy::copy_tree`] — so a moved tree keeps its links, modes and mtimes exactly as a
//!   copied one does, and the source goes only once that copy is whole.
//! * Go's fallback left a non-empty source directory behind and reported success
//!   (`api/ops.go:745-750`); here the leftovers come back as an error naming what is still there.
//! * a symlink source is moved **as a link** (`symlink_metadata`, and `copy_tree` on the fallback path),
//!   where Go's `os.Stat` followed it and then renamed the link anyway — the two answers could not both
//!   be right, and following one across a device boundary turned a link into a copy of its target.

use std::sync::Arc;

use crate::error::CoreError;
use crate::jobs::CancelToken;
use crate::ops::copy::{self, copy_file, copy_tree};
use crate::ops::{ConflictDecision, ConflictPolicy, ProgressSink};
use crate::path::AbsPath;

/// The filesystem half of a move, so a test can make `rename` answer `EXDEV` on a single-disk machine.
///
/// Deliberately two methods only: the copy side of the fallback is [`crate::ops::copy`] (the same engine
/// a paste-copy uses, with the same policy and progress reporting), not a second implementation here.
pub trait MoveFs: Send + Sync {
    /// `os.Rename`. The fast path, and the one that fails with [`exdev`] across devices.
    ///
    /// # Errors
    /// [`CoreError::Io`] with the OS's own errno, so [`is_cross_device`] can recognise it.
    fn rename(&self, src: &AbsPath, dst: &AbsPath) -> Result<(), CoreError>;

    /// Remove one path — a file, a link, or a directory that is now empty.
    ///
    /// # Errors
    /// [`CoreError::Io`], including the non-empty-directory answer when a merge left leftovers.
    fn remove(&self, path: &AbsPath) -> Result<(), CoreError>;
}

/// The [`MoveFs`] that talks to the operating system.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsMoveFs;

impl MoveFs for OsMoveFs {
    fn rename(&self, src: &AbsPath, dst: &AbsPath) -> Result<(), CoreError> {
        std::fs::rename(src.as_path(), dst.as_path()).map_err(|e| CoreError::Io {
            path: dst.to_string_lossy(),
            io: Arc::new(e),
        })
    }

    fn remove(&self, path: &AbsPath) -> Result<(), CoreError> {
        let meta = std::fs::symlink_metadata(path.as_path()).map_err(|e| CoreError::Io {
            path: path.to_string_lossy(),
            io: Arc::new(e),
        })?;
        let result = if meta.is_dir() {
            std::fs::remove_dir(path.as_path())
        } else {
            std::fs::remove_file(path.as_path())
        };
        result.map_err(|e| CoreError::Io {
            path: path.to_string_lossy(),
            io: Arc::new(e),
        })
    }
}

/// The `EXDEV` errno as this platform spells it, wrapped the way [`MoveFs::rename`] wraps failures.
///
/// A test seam *and* the production answer: the mock returns exactly this so the fallback it exercises is
/// the one the real code takes.
#[must_use]
pub fn exdev() -> CoreError {
    CoreError::Io {
        path: String::new(),
        io: Arc::new(std::io::Error::from_raw_os_error(exdev_raw())),
    }
}

#[cfg(unix)]
fn exdev_raw() -> i32 {
    // `EXDEV` on the glibc/musl/BSD line Linux, macOS and the other unices we target all sit on: the one
    // errno whose whole meaning is "these two paths are not on one filesystem, copy it instead"
    // (`rename(2)`/`renameat2`). Compared through [`std::io::Error::from_raw_os_error`] so a platform that
    // re-maps it still answers its own number.
    std::io::Error::from_raw_os_error(18)
        .raw_os_error()
        .unwrap_or(18)
}

/// Windows spells the same condition differently; step 16's `platform/windows` work owns that answer, and
/// until then a Windows rename failure is reported rather than silently turned into a copy.
#[cfg(not(unix))]
fn exdev_raw() -> i32 {
    std::io::Error::from_raw_os_error(18)
        .raw_os_error()
        .unwrap_or(0)
}

/// `true` when a rename failure means "different filesystem", i.e. "copy it instead".
///
/// Windows spells this differently (plan step 16's `platform/windows` work); until then a Windows rename
/// failure is reported rather than silently turned into a copy.
#[must_use]
pub fn is_cross_device(error: &CoreError) -> bool {
    matches!(error, CoreError::Io { io, .. }
        if io.raw_os_error() == Some(exdev_raw()))
}

/// What one moved item cost, and where it landed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MoveStats {
    /// The destination actually used (see [`CopyStats::dest`]).
    pub dest: Option<AbsPath>,
    /// Bytes copied by the cross-device fallback; a same-device rename moves no bytes, so this is `0`.
    pub bytes: u64,
    /// Entries the fallback had to write (0 for a rename).
    pub files: u64,
    /// Directories the fallback had to create (0 for a rename).
    pub dirs: u64,
    /// Destinations a [`ConflictPolicy::SkipExisting`] answer left alone — the whole item, when
    /// [`move_item`] was refused at its own name, and the reason the source may still exist.
    pub skipped: Vec<AbsPath>,
    /// `true` when the whole item went over the rename path.
    pub renamed: bool,
}

impl MoveStats {
    /// `true` when nothing was written (the item was skipped).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes == 0 && self.files == 0 && self.dirs == 0 && !self.renamed
    }
}

/// Move `src` to `target` (the guard's `dest.join(base(src))`), applying `policy` to a taken name.
///
/// The order is Go's: try the rename, then the directory merge, then the cross-device fallback. The
/// last one writes the whole destination before it deletes anything, and rolls a destination it created
/// back when the write fails (plan §5.3: "cross-device failure leaves the source intact" — see the
/// module doc for why the order of those two halves is the whole point).
///
/// # Errors
/// [`CoreError::Cancelled`], [`CoreError::Io`], [`CoreError::DestInsideSource`], or — for a merge that
/// could not empty its source — the error of the child that refused, or [`CoreError::Conflict`].
pub fn move_item(
    src: &AbsPath,
    target: &AbsPath,
    policy: ConflictPolicy,
    fs: &dyn MoveFs,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<MoveStats, CoreError> {
    cancel.check()?;
    if src == target {
        return Err(CoreError::DestInsideSource {
            src: src.to_string_lossy(),
            dest: target.to_string_lossy(),
        });
    }
    let meta = std::fs::symlink_metadata(src.as_path()).map_err(|e| CoreError::Io {
        path: src.to_string_lossy(),
        io: Arc::new(e),
    })?;
    let src_is_dir = meta.is_dir();
    let decision = policy.decide(src_is_dir, target)?;
    let target = match decision {
        ConflictDecision::Skip => {
            // The skipped entry is handled: report the unit the counter counted, as the copy
            // engine does for the same answer.
            progress.advance(0, 1, &name_of(target));
            return Ok(MoveStats {
                dest: Some(target.clone()),
                skipped: vec![target.clone()],
                ..Default::default()
            });
        }
        ConflictDecision::Rename(new) => new,
        ConflictDecision::Merge | ConflictDecision::Proceed => target.clone(),
    };
    if !src_is_dir && policy == ConflictPolicy::Overwrite {
        // `rename(2)` replaces a regular destination anyway; removing first is what makes the *directory*
        // destination case (`ENOTEMPTY`) fail loudly instead of falling through to a merge.
        if std::fs::symlink_metadata(target.as_path()).is_ok() && !is_dir(&target) {
            fs.remove(&target)?;
        }
    }
    // A directory onto an existing directory is *not* special-cased here: Go reached its merge only
    // after `os.Rename` failed (`api/ops.go:712-735`), and that order is the fast path. POSIX
    // `rename(2)` replaces an **empty** destination directory atomically, so a cut onto a blank
    // same-named folder is one metadata operation however many children the source holds — a
    // 10-million-file folder is 10-million syscalls (and the journal traffic behind them) not paid.
    // A non-empty destination answers `ENOTEMPTY`, Windows refuses to replace a directory at all, and
    // the `Err` arm re-derives both into [`merge_dir_into`], whatever the merge decision was.
    match fs.rename(src, &target) {
        Ok(()) => {
            progress.advance(0, 1, &name_of(&target));
            Ok(MoveStats {
                dest: Some(target),
                renamed: true,
                ..Default::default()
            })
        }
        Err(rename_err) => {
            // Go's step 2 (`api/ops.go:730-735`): a directory rename that failed because a directory is
            // sitting there is a merge, whatever the errno said (`ENOTEMPTY` on the same device, `EXDEV`
            // across).
            if src_is_dir && is_dir(&target) {
                let merged = merge_dir_into(src, &target, policy, fs, cancel, progress)?;
                // The merge renamed each child into place and each child reported its own unit;
                // the destination folder itself is the unit the counter counted as one entry,
                // complete only now — the report the `Ok` arm above gives the same entry.
                progress.advance(0, 1, &name_of(&target));
                return Ok(merged);
            }
            if !is_cross_device(&rename_err) {
                return Err(rename_err);
            }
            cross_device_move(src, &target, src_is_dir, policy, fs, cancel, progress)
        }
    }
}

/// Go's `mergeDirViaRename` (`api/ops.go:773`): rename each child of `src_dir` into the existing
/// `dst_dir`, then remove the now-empty source shell.
///
/// Nested collisions go through the same [`ConflictPolicy`], so a merge of a merge cannot invent a second
/// answer to "the name is taken".
///
/// One sibling refusing is that sibling's failure and nobody else's: the walk finishes, so the children
/// that *could* move all move, and only then does this decide. Stopping at the first one is what used to
/// leave a folder's contents split between the two trees, which no answer to the conflict card can undo.
///
/// # Errors
/// As [`move_item`]. A child that stayed behind keeps the source shell (its bytes are still there, and
/// the shell is what says so) and yields the first child's error, or [`CoreError::Conflict`] naming what
/// is still in the source when nothing reported an errno.
pub fn merge_dir_into(
    src_dir: &AbsPath,
    dst_dir: &AbsPath,
    policy: ConflictPolicy,
    fs: &dyn MoveFs,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<MoveStats, CoreError> {
    cancel.check()?;
    let mut stats = MoveStats {
        dest: Some(dst_dir.clone()),
        ..Default::default()
    };
    let entries = read_sorted(src_dir)?;
    // What is still in the shell once the walk is done, and the first error that put it there.
    let mut leftovers: Vec<String> = Vec::new();
    let mut refused: Option<CoreError> = None;
    for entry in entries {
        cancel.check()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let sub_src = src_dir.join(&name)?;
        let sub_dst = dst_dir.join(&name)?;
        match move_item(&sub_src, &sub_dst, policy.clone(), fs, cancel, progress) {
            Ok(moved) => {
                stats.bytes += moved.bytes;
                stats.files += moved.files;
                stats.dirs += moved.dirs;
                if moved.skipped.is_empty() {
                    stats.skipped.extend(moved.skipped.iter().cloned());
                } else {
                    // The child was left where it is: the shell cannot go, and the name belongs in the
                    // list the user is shown.
                    leftovers.push(name);
                }
            }
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => {
                leftovers.push(name);
                if refused.is_none() {
                    refused = Some(e);
                }
            }
        }
    }
    if let Some(e) = refused {
        return Err(e);
    }
    if !leftovers.is_empty() {
        return Err(CoreError::Conflict {
            conflicts: leftovers,
            dest: dst_dir.to_string_lossy(),
        });
    }
    fs.remove(src_dir)?;
    stats.dirs += 1;
    Ok(stats)
}

// -------------------------------------------------------------------------------------- internals

fn name_of(path: &AbsPath) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_dir(path: &AbsPath) -> bool {
    std::fs::symlink_metadata(path.as_path()).is_ok_and(|m| m.is_dir())
}

fn read_sorted(dir: &AbsPath) -> Result<Vec<std::fs::DirEntry>, CoreError> {
    let mut out = Vec::new();
    let err_path = dir.to_string_lossy();
    let read = std::fs::read_dir(dir.as_path()).map_err(|e| CoreError::Io {
        path: err_path.clone(),
        io: Arc::new(e),
    })?;
    for entry in read {
        let entry = entry.map_err(|e| CoreError::Io {
            path: err_path.clone(),
            io: Arc::new(e),
        })?;
        out.push(entry);
    }
    out.sort_by_key(std::fs::DirEntry::file_name);
    Ok(out)
}

/// The copy half of the fallback recreates links wherever a link is an unprivileged primitive.
///
/// The [`crate::platform::Env`] answer the *copy* paste uses (`supports_symlink`, measured once per
/// session) is not reachable from here: the move seam carries a [`MoveFs`], not an environment, and the
/// two are constructed apart. Where links are not that primitive the copy engine follows them, which is
/// what this file always did on those targets.
const fn fallback_keeps_links() -> bool {
    cfg!(unix)
}

/// The `EXDEV` path for one entry: a link is recreated, a regular file is copied, a directory is
/// [`cross_device_dir`].
fn cross_device_move(
    src: &AbsPath,
    target: &AbsPath,
    src_is_dir: bool,
    policy: ConflictPolicy,
    fs: &dyn MoveFs,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<MoveStats, CoreError> {
    if src_is_dir {
        return cross_device_dir(src, target, policy, fs, cancel, progress);
    }
    // A link is *recreated*, never read: [`copy_file`] follows its argument, which across a device
    // boundary would leave a copy of the target where a link used to be — and fail outright on the
    // dangling links a build tree is full of. That failure used to abort a 9 000-entry move.
    let copied =
        if std::fs::symlink_metadata(src.as_path()).is_ok_and(|m| m.file_type().is_symlink()) {
            copy::recreate_link(src, target).map(|()| {
                progress.advance(0, 1, &name_of(target));
                0u64
            })
        } else {
            copy_file(src, target, cancel, progress)
        };
    match copied {
        Ok(bytes) => match fs.remove(src) {
            Ok(()) => Ok(MoveStats {
                dest: Some(target.clone()),
                bytes,
                files: 1,
                ..Default::default()
            }),
            Err(e) => {
                // The copy landed and the source refused to go. Removing the copy as well would leave the
                // user with one fewer file than they had; keep it and report the failure, whose path is
                // the source that is still there. A retry then finds the name taken and answers it the
                // way the policy says.
                Err(e)
            }
        },
        Err(e) => {
            // Roll the partial destination back: "cross-device failure leaves the source intact" means
            // the *destination* must not keep a half-written file either (plan §5.3).
            let _ = fs.remove(target);
            Err(e)
        }
    }
}

/// Move a directory across a device boundary in two phases, in this order, because the order is what
/// keeps a tree in one piece:
///
/// 1. [`copy_tree`] writes the **whole** subtree — the same engine a paste-copy runs, so links, modes and
///    mtimes arrive exactly as they do for a copy, and nothing has been lost if the write fails part way
///    through a 9 000-entry walk;
/// 2. **only then** is the source torn down, in one cancellable pass ([`remove_tree`]).
///
/// Go interleaved the two per child (`api/ops.go:740-752`), which is the shape that ends with half a
/// folder on each side.
fn cross_device_dir(
    src: &AbsPath,
    target: &AbsPath,
    policy: ConflictPolicy,
    fs: &dyn MoveFs,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<MoveStats, CoreError> {
    // `false` when *anything* already answers at the destination — a folder to merge into, but also a
    // file or a link, which `copy_tree` refuses with `AlreadyExists`. The distinction decides who pays
    // for a rollback: an entry that predates this call belongs to the user and is never this call's
    // garbage to take away.
    let fresh = std::fs::symlink_metadata(target.as_path()).is_err();
    let tree = match copy_tree(
        src,
        target,
        policy,
        fallback_keeps_links(),
        cancel,
        progress,
    ) {
        Ok(tree) => tree,
        Err(e) => {
            if fresh {
                // Nothing was at the destination before this call, so every byte there is this call's
                // work-in-progress and may go. Anything the destination already held keeps its place:
                // rolling it back would be the deletion this function exists to avoid. The token is
                // fresh because a cancelled walk still has to take its own garbage away.
                let _ = remove_tree(fs, target, &CancelToken::new(), progress);
            }
            return Err(e);
        }
    };
    if !tree.unsupported.is_empty() || !tree.skipped.is_empty() {
        // Two ways the copy is not the whole tree: a node it would have had to read to the end (a FIFO,
        // a socket, a device node), and a name it was told to leave alone. Deleting the source of either
        // turns the omission into a loss, so both trees stay as they are and the walk says what stayed.
        let mut conflicts: Vec<String> = tree.unsupported.iter().map(name_of).collect();
        conflicts.extend(tree.skipped.iter().map(name_of));
        return Err(CoreError::Conflict {
            conflicts,
            dest: target.to_string_lossy(),
        });
    }
    // The teardown's counts describe the same tree the copy just wrote, which `tree` already reports;
    // what the caller needs from them is only that the walk refused nothing.
    //
    // The honest phase name for the teardown (Transfer Center plan §5-M0): the destination is whole,
    // everything from here on removes. `merge_dir_into` gets no phase change — its renames *are*
    // transferring.
    progress.set_phase(crate::jobs::JobPhase::Removing);
    remove_tree(fs, src, cancel, progress)?;
    Ok(MoveStats {
        dest: Some(target.clone()),
        bytes: tree.bytes,
        // A recreated link is one entry of the tree, whichever counter it is seen from.
        files: tree.files + tree.links,
        dirs: tree.dirs,
        renamed: false,
        ..Default::default()
    })
}

/// The teardown half of a cross-device move: remove a whole subtree, deepest first, and answer
/// `(files, dirs)` for what went.
///
/// This is not a [`MoveFs`] method on purpose: the bytes are already safe somewhere else, so nothing
/// here needs a trash can, and every seam that replaces `rename`/`remove` still has to tear down for
/// real. It walks with `std::fs`, calls [`MoveFs::remove`] per node, and checks `cancel` between nodes —
/// an hour-long 9 000-file teardown is exactly the thing a user is entitled to stop.
///
/// # Errors
/// [`CoreError::Io`] naming the first path that refused, or [`CoreError::Cancelled`].
fn remove_tree(
    fs: &dyn MoveFs,
    root: &AbsPath,
    cancel: &CancelToken,
    progress: &dyn ProgressSink,
) -> Result<(u64, u64), CoreError> {
    let mut files = 0u64;
    let mut dirs = 0u64;
    // One progress report per this many removals: the copy phase reports per file, and a teardown that
    // says nothing for its last 3 000 entries is the half of the move that looks like it has stopped.
    const TEARDOWN_WINDOW: u64 = 128;
    let mut visited = 0u64;
    // `(path, children_removed)`: a directory is visited twice so that no parent is removed while it
    // still names a child, and the stack (not recursion) is what keeps a deep tree off the worker's
    // stack — the same reason `copy_tree` carries one.
    let mut stack = vec![(root.clone(), false)];
    while let Some((path, ready)) = stack.pop() {
        cancel.check()?;
        let meta = std::fs::symlink_metadata(path.as_path()).map_err(|e| CoreError::Io {
            path: path.to_string_lossy(),
            io: Arc::new(e),
        })?;
        if meta.is_dir() && !ready {
            // A directory that cannot be written into cannot have its children unlinked: relax it first,
            // exactly as the copy engine opens a `0555` source directory before writing into it.
            relax_write(&path);
            stack.push((path.clone(), true));
            for entry in read_sorted(&path)? {
                let name = entry.file_name().to_string_lossy().into_owned();
                stack.push((path.join(&name)?, false));
            }
            continue;
        }
        fs.remove(&path)?;
        visited += 1;
        if visited.is_multiple_of(TEARDOWN_WINDOW) {
            progress.advance(0, 0, &name_of(&path));
        }
        if meta.is_dir() {
            dirs += 1;
        } else {
            files += 1;
        }
    }
    Ok((files, dirs))
}

/// Best-effort `chmod +wx` for a directory that is about to lose everything inside it.
#[cfg(unix)]
fn relax_write(path: &AbsPath) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::symlink_metadata(path.as_path()) {
        let mode = meta.permissions().mode() | 0o700;
        let _ = std::fs::set_permissions(path.as_path(), std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
fn relax_write(_path: &AbsPath) {}

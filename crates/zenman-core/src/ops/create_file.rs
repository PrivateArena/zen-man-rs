//! `create_file`: validate the name, make the empty file, hand back the row — the port's sibling of
//! [`super::mkdir`], **port-only**: Go's background menu created folders only (`api/ops.go:488-521`
//! is the whole of its creation surface).
//!
//! The shape is [`super::mkdir`]'s deliberately: the name goes through the same validator a
//! destination does (so `..`, `.`, `/`, a glob and, on Windows, `CON`/`NUL`/`name:stream` are refused
//! before anything is created), a taken name is a typed [`CoreError::AlreadyExists`] rather than a raw
//! `file exists` failure, and the row that comes back is the same [`stat_entry`] a listing would
//! build. What differs is only the syscall: `O_CREAT|O_EXCL` where `mkdir` has `mkdir(2)`, so the
//! collision test and the creation are one atomic kernel step rather than a `stat`-then-create pair
//! (the `stat` above is the honest fast answer, not the guard).
//!
//! The mode is `0644` — the file twin of Go's `0755` directory default — passed through `open(2)` so
//! the process umask applies exactly as `DirBuilder::mode` lets it apply to `mkdir`: a `0644` request
//! under the usual `022` umask produces `0644`, and under a `077` umask produces `0600`.

use std::sync::Arc;

use crate::entry::FileEntry;
use crate::error::CoreError;
use crate::mode::ModeBits;
use crate::ops::guard::{ensure_writable, vfs_write_guard};
use crate::ops::mkdir::stat_entry;
use crate::path::{AbsPath, FsPath, validate_dest_name};
use crate::platform::Env;

/// The `0644` default — the file twin of Go's `os.Mkdir(target, 0755)` mode (`api/ops.go:494`),
/// chosen because it is the mode the chmod prompt itself calls *standard for files*.
pub const DEFAULT_FILE_MODE: ModeBits = ModeBits::from_bits_retain(0o644);

/// One `create_file` request — [`super::mkdir::MkdirReq`]'s shape, **port-only** (Go never created a
/// file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateFileReq {
    /// The parent directory — the record's `dest`.
    pub dest: AbsPath,
    /// The new file's name — validated by [`crate::path::validate_dest_name`], and the record's
    /// `name`.
    pub name: String,
    /// The mode, umask permitting. Go had no parameter for this; [`super::mkdir::MkdirReq::mode`] is
    /// the neighbour that does.
    pub mode: ModeBits,
}

impl CreateFileReq {
    /// `touch <dest>/<name>` with the `0644` default.
    #[must_use]
    pub fn new(dest: AbsPath, name: impl Into<String>) -> Self {
        Self {
            dest,
            name: name.into(),
            mode: DEFAULT_FILE_MODE,
        }
    }

    /// The path that will be created.
    ///
    /// # Errors
    /// [`CoreError::InvalidPath`] for a name that is not one legal component.
    pub fn target(&self) -> Result<AbsPath, CoreError> {
        validate_dest_name(&self.name)?;
        self.dest.join(&self.name)
    }
}

/// Create one empty file and describe it the way a listing would (the row
/// [`super::mkdir::mkdir`] returns for a directory, through the same [`stat_entry`]).
///
/// The synchronous prefix is the whole operation — there is nothing here that can take long enough to
/// need a job (plan §4.1 lists `mkdir` under "mutations: synchronous when provably short", and an
/// empty `create` is the same class of act).
///
/// # Errors
/// [`CoreError::VfsReadOnly`] for an archive destination, [`CoreError::InvalidPath`] for an illegal
/// name, [`CoreError::PermissionDenied`] when the platform says the parent is not writable,
/// [`CoreError::AlreadyExists`] when the target is taken, and the `open(2)` failure as
/// [`CoreError::Io`].
pub fn create_file(env: &dyn Env, req: &CreateFileReq) -> Result<FileEntry, CoreError> {
    let dest_fs = FsPath::from_abs(req.dest.clone());
    vfs_write_guard(std::slice::from_ref(&&dest_fs))?;
    let target = req.target()?;
    if std::fs::symlink_metadata(target.as_path()).is_ok() {
        return Err(CoreError::AlreadyExists {
            path: target.to_string_lossy(),
        });
    }
    ensure_writable(env, &req.dest)?;
    make_file(&target, req.mode)?;
    stat_entry(&target)
}

// ------------------------------------------------------------------------------------------- internals

#[cfg(unix)]
fn make_file(target: &AbsPath, mode: ModeBits) -> Result<(), CoreError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    let built = options
        .mode(mode.bits_octal() & 0o7777)
        .write(true)
        .create_new(true)
        .open(target.as_path());
    // `create_new` is `O_CREAT|O_EXCL`: the kernel answers the collision and the creation in one
    // step, so a racing name cannot slip between the `stat` above and this call.
    built.map(|_| ()).map_err(|io| CoreError::Io {
        path: target.to_string_lossy(),
        io: Arc::new(io),
    })
}

#[cfg(not(unix))]
fn make_file(target: &AbsPath, _mode: ModeBits) -> Result<(), CoreError> {
    // No mode to pass on this platform; `create_new` is the whole request.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target.as_path())
        .map(|_| ())
        .map_err(|io| CoreError::Io {
            path: target.to_string_lossy(),
            io: Arc::new(io),
        })
}

//! The user-icon store (`.scratch/PLAN_file-picker.md` step 1, decision B2 in
//! `.scratch/DECISION_file-picker.md`).
//!
//! The action editor's Icon popup grows a `Browse…`: the user picks an image off the disk and it
//! becomes the action's glyph. Nothing may depend on the *picked* file staying where it was, so the
//! engine copies the bytes into the app's own icons directory and the config stores only the resulting
//! basename. Three reasons the copy — and this module — exist:
//!
//! * **the pick can go away.** A USB stick is unmounted, the download folder is cleaned, the file is
//!   renamed. A referenced-but-missing icon is a broken glyph the user cannot fix from inside the app;
//!   a copied one is durable from the moment it is chosen.
//! * **the layout stays portable.** The directory is [`crate::session::SessionPaths::icons_dir`] — next
//!   to `config.json`, not in `~/.icons` or a cache — so moving the data directory alongside the
//!   executable (`Layout::Portable`, `apps/zenman/src/main.rs`) moves the icons with it, and deleting
//!   the layout deletes everything it owns.
//! * **`zenman-ui` may not touch `std::fs`** (the io guard, one of the gates `cargo xtask ci` runs).
//!   The UI cannot read the picked file, sniff it, or copy it, and must not want to: byte movement,
//!   name sanitising and format acceptance are engine decisions with error types, and they live here.
//!
//! The accepted formats are SVG and PNG, decided **from the bytes, never from the file name**: the
//! extension of a picked file is a claim, and claims from the filesystem get checked
//! ([`install`]'s sniff mirrors [`crate::archive::sniff`]). What is stored is the stem the user
//! recognised, re-extensioned to the format the bytes proved, collision-suffixed, and written with the
//! same tmp+rename atomicity as [`crate::store::config::ZenConfig::save`] — a crash mid-copy must not
//! leave a half icon on disk.

use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use crate::error::CoreError;
use crate::path::validate_dest_name;

/// The largest icon the store accepts, in bytes. Icons paint into a 16 px row; anything past this is
/// either not an icon or not a file the UI should be asked to keep in memory, and the cap is what lets
/// [`read`] hand back an `Arc<[u8]>` without worrying what it is wrapping.
pub const ICON_MAX_BYTES: usize = 256 * 1024;

/// The eight bytes every PNG starts with (the ISO/IEC 15948 file signature).
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// The UTF-8 BOM an editor may have left in front of an SVG's `<?xml` prolog.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Bytes sampled for the format sniff: enough to cover the PNG signature, or a BOM plus indentation
/// plus `<svg` / `<?xml` (the same small-head idea as `ops::launch`'s `read_head`).
const HEAD_BYTES: usize = 64;

/// Store one picked icon: check the size, sniff the format from the bytes, sanitise the name, and copy
/// the file into `dir` under the name the *content* earned.
///
/// The name is the source basename with its extension stripped and the sniffed extension (`.svg` or
/// `.png`) forced, so a file called `logo.svg` holding PNG bytes is stored as `logo.png` — the stored
/// name always tells the truth about the bytes. `dir` is created if missing; the write is tmp+rename,
/// so a reader in `dir` only ever sees a complete file. If `src` already *is* the eventual target
/// (re-installing a stored icon), no copy happens and that name comes back.
///
/// # Errors
/// * [`CoreError::CapacityExceeded`] (`what: "icon bytes"`) for a file over [`ICON_MAX_BYTES`].
/// * [`CoreError::Unsupported`] (`what: "icon format"`) for anything that is neither PNG nor SVG.
/// * [`CoreError::InvalidPath`] when the basename is empty, not UTF-8, or not a single plain name
///   component ([`validate_dest_name`]).
/// * [`CoreError::Io`] / [`CoreError::NotFound`] for source or destination failures.
pub fn install(src: &Path, dir: &Path) -> Result<String, CoreError> {
    let meta = std::fs::metadata(src).map_err(|e| CoreError::io(src.display().to_string(), e))?;
    if meta.len() as usize > ICON_MAX_BYTES {
        return Err(CoreError::CapacityExceeded {
            what: "icon bytes",
            limit: ICON_MAX_BYTES,
        });
    }
    let ext = sniff(&read_head(src)?).ok_or(CoreError::Unsupported {
        what: "icon format",
    })?;
    let stem = stored_stem(src)?;
    std::fs::create_dir_all(dir).map_err(|e| CoreError::io(dir.display().to_string(), e))?;
    // The stem is collision-suffixed (`name-2.svg`, `name-3.svg`, …) up to and including the first
    // free slot; a candidate that *is* the source (re-installing a stored icon) wins without a copy.
    let mut name = format!("{stem}{ext}");
    let mut attempt = 1u32;
    loop {
        let target = dir.join(&name);
        if same_file(src, &target) {
            return Ok(name);
        }
        if !target.exists() {
            // `read_capped`, not `std::fs::read`: the size check above read `metadata`, and a file that
            // grew since then must not be able to make this copy the whole of whatever it grew into.
            let bytes = read_capped(src)?;
            write_atomic(&target, &bytes)?;
            return Ok(name);
        }
        attempt += 1;
        name = format!("{stem}-{attempt}{ext}");
    }
}

/// Read one stored icon's bytes for the paint cache.
///
/// `name` is validated *before* it reaches the filesystem, so `../x` and `/etc/passwd` cannot escape
/// `dir`; the size cap is re-checked on the way in, because the file could have been replaced by
/// something that is not an icon since [`install`] wrote it.
///
/// # Errors
/// * [`CoreError::InvalidPath`] for a name that is not a single plain component.
/// * [`CoreError::NotFound`] when the file is not there; [`CoreError::Io`] for any other read failure.
/// * [`CoreError::CapacityExceeded`] (`what: "icon bytes"`) for an over-cap file.
pub fn read(dir: &Path, name: &str) -> Result<Arc<[u8]>, CoreError> {
    validate_dest_name(name)?;
    let path = dir.join(name);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CoreError::NotFound {
                path: path.display().to_string(),
                source_path: None,
            });
        }
        Err(e) => return Err(CoreError::io(path.display().to_string(), e)),
    };
    if meta.len() as usize > ICON_MAX_BYTES {
        return Err(CoreError::CapacityExceeded {
            what: "icon bytes",
            limit: ICON_MAX_BYTES,
        });
    }
    Ok(Arc::from(read_capped(&path)?.into_boxed_slice()))
}

/// The whole of `path`, refusing rather than allocating past [`ICON_MAX_BYTES`].
///
/// The cap is applied by the reader (`take`), not by a check on `metadata` alone: a size measured a
/// moment ago is a promise the filesystem is free to break, and the point of the cap is that no caller
/// of this module can make the app allocate an unbounded buffer.
fn read_capped(path: &Path) -> Result<Vec<u8>, CoreError> {
    let mut file =
        std::fs::File::open(path).map_err(|e| CoreError::io(path.display().to_string(), e))?;
    let mut buf = Vec::new();
    // One byte past the cap is read on purpose: it is what turns "too big" into an error rather than
    // into a silently truncated icon.
    let limit = ICON_MAX_BYTES as u64 + 1;
    std::io::Read::read_to_end(&mut file.by_ref().take(limit), &mut buf)
        .map_err(|e| CoreError::io(path.display().to_string(), e))?;
    if buf.len() > ICON_MAX_BYTES {
        return Err(CoreError::CapacityExceeded {
            what: "icon bytes",
            limit: ICON_MAX_BYTES,
        });
    }
    Ok(buf)
}

/// The extension the bytes in the head prove, or `None` for "not an accepted icon format".
///
/// PNG by its eight-byte signature; SVG as text whose first non-BOM, non-whitespace content is
/// `<svg` or `<?xml`. Never the file name — `install` is the only caller and it discards the picked
/// extension entirely.
fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&PNG_MAGIC) {
        return Some(".png");
    }
    let mut rest = head.strip_prefix(&UTF8_BOM[..]).unwrap_or(head);
    while matches!(rest.first(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        rest = &rest[1..];
    }
    if rest.starts_with(b"<svg") || rest.starts_with(b"<?xml") {
        Some(".svg")
    } else {
        None
    }
}

/// The storage stem of a picked file: its basename, extension stripped, validated as one plain name
/// component. An empty or invalid stem is refused rather than replaced with an invented name — the
/// user should see their icon's name, and a name the validator rejects is a name the store must not
/// grow.
fn stored_stem(src: &Path) -> Result<String, CoreError> {
    let bad = || CoreError::InvalidPath {
        raw: src.display().to_string(),
        reason: crate::error::PathReject::Empty,
    };
    let raw = src.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?;
    // `file_stem` on a dotfile like `.svg` returns `.svg` (no extension to strip), which is what the
    // store wants: the hidden-ness survives, the claimed extension does not.
    let stem = Path::new(raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(bad)?;
    validate_dest_name(stem)?;
    Ok(stem.to_string())
}

/// The first ≤ [`HEAD_BYTES`] bytes of `path`, the way `ops::launch::read_head` does it — a loop
/// because `read` is allowed to return short — except that a failure here is an error, not a
/// default: `install` has already decided this file matters.
fn read_head(path: &Path) -> Result<Vec<u8>, CoreError> {
    let mut file =
        std::fs::File::open(path).map_err(|e| CoreError::io(path.display().to_string(), e))?;
    let mut buf = [0u8; HEAD_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    Ok(buf[..filled].to_vec())
}

/// Do these two paths name the same file? Canonicalising both is the only host-portable test (the
/// caller's `dir` may be a symlink or a differently-spelled relative of `src`'s parent); a path that
/// does not exist yet cannot canonicalise, which correctly answers "not the same file".
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Write `bytes` to `target` atomically: `<name>.tmp` in the same directory, `sync_all`, `rename` —
/// [`crate::store::config::ZenConfig::save`]'s recipe, with the `sync_all` of
/// [`crate::history::store`] so a crash cannot rename a file the OS has not finished writing.
fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let mut tmp_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    tmp_name.push_str(".tmp");
    let tmp = target.with_file_name(tmp_name);
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| CoreError::io(tmp.display().to_string(), e))?;
    let written = std::io::Write::write_all(&mut file, bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        return Err(CoreError::io(tmp.display().to_string(), e));
    }
    std::fs::rename(&tmp, target)
        .map_err(|e| CoreError::io(format!("{} -> {}", tmp.display(), target.display()), e))
}

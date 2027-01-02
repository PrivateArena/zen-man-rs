//! The size-cache storage seam: `redb`, in its own file (`docs/size-cache-design.md` §3, §7).
//!
//! This is the **only** module in the workspace that names `redb`. Everything above it —
//! `services/sizes.rs` and, from a later step, `DirService` and `Session` — deals in [`SizeKey`]
//! bytes and [`SizeRecord`]s, so swapping or degrading the engine stays one file's problem. The
//! module has no policy: no max-age, no invalidation rules, no path knowledge beyond the encoders
//! in [`SizeKey::host`] and [`SizeKey::archive`].
//!
//! # Why a separate file from the SQLite index (design D1)
//!
//! | concern | `sizes.redb` | `zen-man.db` (rusqlite) |
//! |---|---|---|
//! | lifecycle | regenerable: corrupt or locked ⇒ run memory-only, file untouched | holds FTS content; a table inside it cannot be dropped on a hiccup |
//! | readers vs writer | MVCC: the mirror's page reads never block the single writer thread | one `Connection` behind a `Mutex`; a walk would starve the UI |
//! | subtree scan | `range` over a pre-order byte-encoded key (§4) | `WHERE path >= ? AND path < ?`, no DFS order unless re-encoded |
//! | parity contract | none — `folder_sizes` *stays* in the SQLite DDL so `schema::verify`'s Go golden comparison keeps working | pinned to `journal_mode = delete`, untouched |
//!
//! # The open rules (design §14)
//!
//! * every open caps the page cache with `Builder::set_cache_size` (redb's 1 GiB default is an
//!   eviction cap, not a reservation, but 1 GiB of cap is still more than this cache should own);
//! * every open is bounded in time: without two-phase commit or quick-repair redb rebuilds the
//!   allocator state by scanning the whole file, so [`SizeOpenOpts::repair_budget`] arms
//!   `Builder::set_repair_callback` and calls [`redb::RepairSession::abort`] once the wall clock has
//!   passed the budget — `RepairSession` exposes only `abort`/`progress`, so the budget cannot be
//!   counted in pages;
//! * no error deletes anything: [`SizeStoreError`] is carried out and the caller decides (the
//!   service runs memory-only; only a manual "reset size cache" verb removes the file).

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use redb::{
    CommitError, CompactionError, Database, DatabaseError, ReadableDatabase as _,
    ReadableTable as _, ReadableTableMetadata as _, RepairSession, StorageError, TableDefinition,
    TableError, TransactionError,
};
use thiserror::Error;

use crate::metrics::FileSizes;
use crate::path::{AbsPath, FsPath, VfsKind};

/// The scheme of a host-filesystem key (§4: `fs:`).
const SCHEME_FS: &[u8] = b"fs:";
/// The scheme of an archive-store key (§4: `ar:`).
const SCHEME_AR: &[u8] = b"ar:";
/// The component separator. `0x00` sorts below every byte an escaped component can hold, which is
/// what makes byte order equal pre-order DFS (§4 rule 1).
const SEP: u8 = 0;

/// A range-scannable identity for one directory, in one store (§4).
///
/// The encoding is `scheme` then `\0`-prefixed components:
///
/// ```text
/// /a/b            -> b"fs:" \0 "/" \0 "a" \0 "b"
/// C:/a (on windows) -> b"fs:" \0 "C:" \0 "\" \0 "a"
/// /x.zip docs/x   -> b"ar:" \0 "/x.zip" \0 "" \0 "docs" \0 "x"
/// same, nested    -> b"ar:" \0 "/x.zip" \0 "inner.zip" \0 "docs" \0 "x"
/// ```
///
/// Because redb compares `&[u8]` keys as bytes (`impl Key for &[u8]` is `data1.cmp(data2)`), byte
/// order is tree pre-order, a subtree is one contiguous range, and a key's strict ancestors are its
/// `\0` cut-points — invalidation needs no path parsing (§4 rules 1-3). Every component is
/// `%XX`-escaped for `%`, NUL, and — for components produced by splitting a `relative` string —
/// `/`, so an archive member named `a\0b` cannot become the two-segment path `a/b` (§4 rule 4).
/// The ordering *is* the byte ordering; that is the whole contract.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SizeKey {
    bytes: Vec<u8>,
}

impl SizeKey {
    /// The `fs:` key of a host path — the **only** entry point for the host filesystem, and the
    /// lossless one: an `AbsPath` still carries its original bytes on unix, while `FsPath::relative`
    /// is a `String` and cannot (`\xff` and `\xfe` both arrive there as U+FFFD, §4 rule 6).
    ///
    /// The components are `Path::components()` with `Prefix`/`RootDir` kept as their own leading
    /// components (§4 rule 5: `components_clean()` drops them, which would fold `C:/a`, `D:/a` and a
    /// UNC share into one key — a wrong number that survives restarts). On a unix host a
    /// Windows-spelled `AbsPath` is one opaque component with no interior cut point: the encoding is
    /// lossless for what the store holds (§4 rule 6's example).
    ///
    /// Every key produced here has at least one component, so the bare `fs:` scheme — which §4 rule
    /// 3 forbids as a row ("the whole world") — is not constructible from a path.
    #[must_use]
    pub fn host(abs: &AbsPath) -> Self {
        let mut bytes = SCHEME_FS.to_vec();
        for comp in abs.as_path().components() {
            // `.` and `..` cannot appear: `AbsPath` is cleaned by construction.
            push_component(&mut bytes, &component_bytes(comp.as_os_str()), false);
        }
        Self { bytes }
    }

    /// The `ar:` key of a path inside one archive store: the host file as one component, then the
    /// nested-archive field (empty when absent, which is what keeps the outer and the nested store
    /// apart, §4's table), then the member path split on `/`.
    ///
    /// `None` for a [`VfsKind::Fs`] path, and a debug build says so loudly: a host path must come
    /// through [`SizeKey::host`], because `FsPath`'s `relative` text is a lossy rendering of the
    /// host bytes (F1) and an `Fs`-store `FsPath` therefore cannot name a directory losslessly —
    /// the one mistake this entry point exists to make unrepresentable.
    #[must_use]
    pub fn archive(path: &FsPath) -> Option<Self> {
        let VfsKind::Archive { host, nested } = &path.store else {
            debug_assert!(
                false,
                "SizeKey::archive called on a `VfsKind::Fs` path ({path:?}); use SizeKey::host"
            );
            return None;
        };
        let mut bytes = SCHEME_AR.to_vec();
        push_component(
            &mut bytes,
            &component_bytes(host.as_path().as_os_str()),
            false,
        );
        // The nested field always exists in the encoding; `None` is the empty component, so
        // `ar:\0/x.zip\0\0docs` (outer) and `ar:\0/x.zip\0inner.zip\0docs` (nested) cannot collide,
        // and the store root of either is a cut-point ancestor of its members.
        push_component(&mut bytes, nested.as_deref().unwrap_or("").as_bytes(), true);
        for seg in path.segment_iter() {
            push_component(&mut bytes, seg.as_bytes(), true);
        }
        Some(Self { bytes })
    }

    /// Wrap bytes that came out of the store (or off a [`SizeKey`]) without re-encoding.
    #[must_use]
    pub fn from_raw(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// The encoded key. This is what redb stores and what the ring and the durable queue pass
    /// around, so most callers want this rather than the [`SizeKey`] itself.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The strict ancestors, shortest first (§4 rule 3: the `\0` cut-points, the bare scheme
    /// excluded — a `fs:`-alone row would mean "the whole world", and nothing may invalidate it).
    pub fn ancestors(&self) -> impl Iterator<Item = &[u8]> + '_ {
        // The first `\0` is the scheme separator; every later one ends a component, and the
        // prefix up to (not including) it is a strict ancestor. A key with one component (the
        // unix root `/`) therefore has no ancestors at all.
        let cuts: Vec<usize> = self
            .bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == SEP)
            .map(|(ix, _)| ix)
            .skip(1)
            .collect();
        cuts.into_iter().map(move |ix| &self.bytes[..ix])
    }

    /// The half-open range covering exactly the strict descendants of this key (§4 rule 2:
    /// `[K+\0, K+\1)`). No non-descendant can fall inside it, because no component holds a raw
    /// `\0` (§4 rule 4).
    #[must_use]
    pub fn subtree_bounds(&self) -> (Vec<u8>, Vec<u8>) {
        let mut lo = self.bytes.clone();
        lo.push(SEP);
        let mut hi = self.bytes.clone();
        hi.push(SEP + 1);
        (lo, hi)
    }

    /// `[K, K+\1)`: this key and its whole subtree.
    #[must_use]
    pub fn self_or_subtree_bounds(&self) -> (Vec<u8>, Vec<u8>) {
        (self.bytes.clone(), self.subtree_end())
    }

    /// `K+\1` on its own: the exclusive end of "self or subtree" without the clone of the start
    /// [`self_or_subtree_bounds`](Self::self_or_subtree_bounds) also returns (the §8.4 ring probe
    /// needs only the end).
    #[must_use]
    pub fn subtree_end(&self) -> Vec<u8> {
        let mut hi = self.bytes.clone();
        hi.push(SEP + 1);
        hi
    }

    /// `true` for the scheme-alone bytes (`fs:`, `ar:`) that §4 rule 3 refuses to give a row: no
    /// entry point produces one, so the only way to hold one is [`SizeKey::from_raw`] on foreign
    /// bytes, and the denial list rejects it (§9.5: a `fs:` prefix would deny the whole space).
    #[must_use]
    pub fn is_bare_scheme(&self) -> bool {
        !self.bytes.contains(&SEP)
    }

    /// `true` when `self` is `other` or a strict ancestor of it, at a component boundary: the
    /// §8.4 filter ("drop any row that is an ancestor-or-self of a mutated key") is this predicate
    /// with the walk's row as `self` and the ring's key as `other`. The one copy in the workspace
    /// (the service calls this rather than re-deriving it from bytes).
    #[must_use]
    pub fn is_ancestor_or_self(&self, other: &Self) -> bool {
        self.bytes.len() <= other.bytes.len()
            && other.bytes[..self.bytes.len()] == self.bytes[..]
            && (self.bytes.len() == other.bytes.len() || other.bytes[self.bytes.len()] == SEP)
    }

    /// Read the key back (§4 rule 7: "the key is the identity" is only safe if it is invertible —
    /// the Size Tree needs a name to display).
    ///
    /// **It is a display helper, not an inverse, in two cases, and both are honest losses:**
    ///
    /// * a host key with a non-UTF-8 component decodes to an `FsPath` whose `relative` text has
    ///   U+FFFD where the raw byte was (`FsPath::relative` is a `String`, and
    ///   `AbsPath::to_relative` is `to_string_lossy`), so re-encoding the answer does *not* give
    ///   the key back — the row itself is keyed by the real bytes and stays correct;
    /// * a Windows-spelled host key on a unix host returns `None`: either the whole spelling is
    ///   §4 rule 5's one opaque component (`fs:\0C:\a\b`, which joins to no absolute unix path),
    ///   or it arrived as the components a Windows host really encodes (`fs:\0C:\0/\0a\0b`) and
    ///   [`host_abs`](Self::host_abs) refuses it because this host would not encode it back.
    ///   Both are `None` for the same reason: there is no unix path to paint.
    ///
    /// `None` also for bytes this encoder never produces (malformed escapes, non-UTF-8 store
    /// members).
    #[must_use]
    pub fn decode(&self) -> Option<FsPath> {
        let (scheme, rest) = split_scheme(&self.bytes)?;
        // Each component was written as `\0` + body, so dropping the first separator and splitting
        // on the rest yields exactly the components, empty ones included (the `ar:` store root
        // ends with an empty member component).
        let body = rest.strip_prefix(&[SEP])?;
        let parts: Vec<&[u8]> = body.split(|b| *b == SEP).collect();
        if scheme == b"fs" {
            // One hop through the byte-exact form, so the `FsPath`'s lossy `relative` text is never
            // the thing a caller paints with (see [`host_abs`](Self::host_abs)).
            return self.host_abs().map(FsPath::from_abs);
        }
        if scheme == b"ar" {
            if parts.len() < 2 {
                return None;
            }
            let host = AbsPath::from_path(os_string_from_component(&unescape(parts[0])?)).ok()?;
            let nested = String::from_utf8(unescape(parts[1])?).ok()?;
            let mut inner = String::new();
            for part in &parts[2..] {
                if !inner.is_empty() {
                    inner.push('/');
                }
                inner.push_str(&String::from_utf8(unescape(part)?).ok()?);
            }
            let store = VfsKind::Archive {
                host,
                nested: (!nested.is_empty()).then_some(nested),
            };
            return FsPath::new(store, &inner).ok();
        }
        None
    }

    /// The host path a `fs:` key names: [`host`](Self::host) run backwards, **byte-exactly** on
    /// unix (§4 rule 6's guarantee, which [`decode`](Self::decode) cannot offer — its
    /// `FsPath::relative` is a `String`, so a raw `\xff` in a name arrives there as U+FFFD even
    /// though the key still holds the byte). This is the form the Size Tree paints, and the reason
    /// §12's facade does not go through `decode`.
    ///
    /// `None` for an `ar:` key (a member is not a host path), for bytes this encoder never produces
    /// (a malformed escape), and for §4 rule 7's second honest loss: a Windows-spelled host key on
    /// a unix host. The second case is *why* the answer is checked against [`host`](Self::host)
    /// before it is handed back — `PathBuf::push` **clears the buffer** when it is handed an
    /// absolute path, so the key of `C:/a/b` (`fs:\0C:\0/\0a\0b`: a drive, a root, two names)
    /// joins to `/a/b` on a unix host, which is an absolute path that names a *different*
    /// directory. A wrong label is §2's failure mode, not an honest loss, so the round trip —
    /// "would this host encode the answer back into the key it came from?" — is the guard, and it
    /// catches every spelling drift in one comparison (review finding 6).
    #[must_use]
    pub fn host_abs(&self) -> Option<AbsPath> {
        let rest = self.bytes.strip_prefix(SCHEME_FS)?;
        let body = rest.strip_prefix(&[SEP])?;
        let mut path = PathBuf::new();
        for part in body.split(|b| *b == SEP) {
            path.push(os_string_from_component(&unescape(part)?));
        }
        let abs = AbsPath::from_path(path).ok()?;
        if SizeKey::host(&abs) != *self {
            return None;
        }
        Some(abs)
    }

    /// The `ar:` prefix of the store whose host is `abs`: one component, so
    /// `[prefix, prefix+\1)` covers every (nested) store of that host and every member inside
    /// them — §9.2's "an archive subject invalidates the `ar:<host>` subtree", used by the
    /// service's invalidation.
    #[must_use]
    pub fn archive_host_prefix(abs: &AbsPath) -> Self {
        let mut bytes = SCHEME_AR.to_vec();
        push_component(
            &mut bytes,
            &component_bytes(abs.as_path().as_os_str()),
            false,
        );
        Self { bytes }
    }
}

impl std::fmt::Display for SizeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Test failure messages want to see the key; separators are drawn as `␀` so cut points are
        // visible.
        let mut out = String::new();
        for &byte in &self.bytes {
            match byte {
                SEP => out.push('\u{2400}'),
                0x20..=0x7e => out.push(char::from(byte)),
                other => out.push_str(&format!("\\{other:02x}")),
            }
        }
        f.write_str(&out)
    }
}

/// Append `\0` + the escaped component. `slash` selects the §4 rule 4 set: `%`, NUL, and — only
/// for components produced by splitting a `relative` string — `/`.
fn push_component(out: &mut Vec<u8>, raw: &[u8], slash: bool) {
    out.push(SEP);
    for &byte in raw {
        match byte {
            b'%' => out.extend_from_slice(b"%25"),
            SEP => out.extend_from_slice(b"%00"),
            b'/' if slash => out.extend_from_slice(b"%2F"),
            other => out.push(other),
        }
    }
}

/// The mirror of [`push_component`]'s escaping, for [`SizeKey::decode`]. Only the escapes the
/// encoder writes are accepted; anything else (`%zz`, a truncated pair) is `None`.
fn unescape(component: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(component.len());
    let mut ix = 0;
    while ix < component.len() {
        if component[ix] != b'%' {
            out.push(component[ix]);
            ix += 1;
            continue;
        }
        let hex = std::str::from_utf8(component.get(ix + 1..ix + 3)?).ok()?;
        let value = u8::from_str_radix(hex, 16).ok()?;
        if !matches!(value, b'%' | SEP | b'/') {
            // A byte the encoder writes verbatim must not arrive escaped: accepting `%61` would
            // give two encodings for one key, which is exactly the collision §4 rule 4 forbids.
            return None;
        }
        out.push(value);
        ix += 3;
    }
    Some(out)
}

/// The key bytes of one path component on this host (§4 rule 6: unix keeps the raw OS bytes so
/// `\xff` and `\xfe` cannot collide the way `to_string_lossy` allows; the non-unix arm writes the
/// UTF-16 units as little-endian bytes, whose zero high bytes the `%00` escape keeps separator-safe
/// and [`os_string_from_component`] pairs back exactly).
fn component_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let mut out = Vec::new();
        for unit in name.encode_wide() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }
}

/// The inverse of [`component_bytes`].
fn os_string_from_component(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(bytes.to_vec())
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::ffi::OsStringExt as _;
        let units: Vec<u16> = bytes
            .chunks(2)
            .filter_map(|pair| pair.first().copied().zip(pair.get(1).copied()))
            .map(|(lo, hi)| u16::from_le_bytes([lo, hi]))
            .collect();
        OsString::from_wide(&units)
    }
}

fn split_scheme(bytes: &[u8]) -> Option<(&'static [u8], &[u8])> {
    if let Some(rest) = bytes.strip_prefix(SCHEME_FS) {
        Some((b"fs", rest))
    } else if let Some(rest) = bytes.strip_prefix(SCHEME_AR) {
        Some((b"ar", rest))
    } else {
        None
    }
}

/// One cached directory total (§5). `redb` stores it as 32 fixed-width little-endian bytes: the 30
/// significant bytes plus a 2-byte reserved field written zero, so a future field costs no table
/// bump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeRecord {
    /// Σ `lstat().st_size` over the non-directory entries (Go's rule, design §15).
    pub bytes: u64,
    /// How many of those entries there were.
    pub files: u64,
    /// Descendant directories counted by the same walk (`0` = leaf).
    pub dirs: u32,
    /// Unix seconds: the max-age policy's anchor and the "when" a human sees.
    pub walked_at: i64,
    /// The `F_*` flags below.
    pub flags: u16,
}

/// Every child directory of this directory has a row, so one prefix scan of it is a complete
/// picture (design D6: [`SizeService::subtree_known`][crate reads this flag]).
pub const F_SUBTREE_KNOWN: u16 = 1;
/// A child could not be read, so `bytes` is a **lower bound** — never prune on this flag (§8.2:
/// rev 1 pruned on it, which would make one transient `EACCES` permanent).
pub const F_PARTIAL: u16 = 2;
/// The total was assembled from cached children (a pruned walk), not re-read from disk.
pub const F_FROM_CACHE: u16 = 4;

/// The significant bytes of the encoding (`bytes`..`flags` end); the record is padded to 32.
const RECORD_SIGNIFICANT: usize = 30;
/// The stored width, i.e. the significant bytes plus the two reserved ones.
const RECORD_WIDTH: usize = 32;

// The padding claim, checked at compile time: the significant fields plus the reserved pair are
// exactly the stored width, or `to_bytes` is writing past its story.
const _: () = assert!(RECORD_SIGNIFICANT + 2 == RECORD_WIDTH);

impl SizeRecord {
    /// Little-endian encoding: the 30 significant bytes, then two reserved zero bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; RECORD_WIDTH] {
        const fn put(out: &mut [u8], at: usize, value: u64, width: usize) -> usize {
            let wide = value.to_le_bytes();
            let mut n = 0usize;
            while n < width {
                out[at + n] = wide[n];
                n += 1;
            }
            at + width
        }
        let mut out = [0u8; RECORD_WIDTH];
        let mut ix = 0usize;
        ix = put(&mut out, ix, self.bytes, 8);
        ix = put(&mut out, ix, self.files, 8);
        ix = put(&mut out, ix, self.dirs as u64, 4);
        ix = put(&mut out, ix, self.walked_at as u64, 8);
        ix = put(&mut out, ix, self.flags as u64, 2);
        let _ = ix;
        // bytes 30..32 stay zero: the reserved field.
        out
    }

    /// Decode a full [`RECORD_WIDTH`]-byte record; `None` for any other length.
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() != RECORD_WIDTH {
            return None;
        }
        let g = |range: std::ops::Range<usize>| {
            let mut buf = [0u8; 8];
            let src = &data[range];
            buf[..src.len()].copy_from_slice(src);
            u64::from_le_bytes(buf)
        };
        Some(Self {
            bytes: g(0..8),
            files: g(8..16),
            dirs: g(16..20) as u32,
            walked_at: g(20..28) as i64,
            flags: g(28..30) as u16,
        })
    }

    /// `true` when `flag` is set.
    #[must_use]
    pub const fn has_flag(self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    /// `self` with `flag` added.
    #[must_use]
    pub const fn with_flag(self, flag: u16) -> Self {
        Self {
            flags: self.flags | flag,
            ..self
        }
    }

    /// `self` with `flag` removed.
    #[must_use]
    pub const fn without_flag(self, flag: u16) -> Self {
        Self {
            flags: self.flags & !flag,
            ..self
        }
    }

    /// The `(bytes, files)` pair the listing row renders — the same projection
    /// [`DirSizeStat::sizes`](crate::services::dirs::DirSizeStat::sizes) answers with, and the
    /// reason [`SizeRecord`] (which carries `dirs` and `flags`) stays below the service seam.
    #[must_use]
    pub const fn sizes(self) -> FileSizes {
        FileSizes {
            bytes: self.bytes,
            files: Some(self.files),
        }
    }
}

impl redb::Value for SizeRecord {
    type SelfType<'a> = SizeRecord;
    type AsBytes<'a> = [u8; RECORD_WIDTH];

    fn fixed_width() -> Option<usize> {
        Some(RECORD_WIDTH)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        // redb hands a fixed-width type exactly `fixed_width()` bytes; any other length is a bug
        // in the width claim above, and `unwrap` is banned outside tests, so a zero record — which
        // no walk of a real empty directory would ever write with `walked_at == 0` and flags 0 at
        // the same time — is the loud fallback.
        Self::from_bytes(data).unwrap_or(Self {
            bytes: 0,
            files: 0,
            dirs: 0,
            walked_at: 0,
            flags: 0,
        })
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'a,
        Self: 'b,
    {
        (*value).to_bytes()
    }

    fn type_name() -> redb::TypeName {
        // `TypeName::new` allocates, which redb only asks for at table-open time (§5: "fine at
        // open time, not const"). This string is the schema check: a layout change must bump
        // `SIZES`, and `TableTypeMismatch`/`TypeDefinitionChanged` is then reported at open.
        redb::TypeName::new("zenman.SizeRecord.v1")
    }
}

/// The one table (§5: one table, one query shape that matters). A layout change bumps the name;
/// an old `sizes_v1` is dropped by the manual reset verb, never automatically.
pub const SIZES: TableDefinition<&[u8], SizeRecord> = TableDefinition::new("sizes_v1");

/// Why the size file could not be opened, in the shapes the caller can tell apart (§14's table:
/// every one of them means "run memory-only", but the startup note names the reason). Shaped like
/// [`crate::store::sql::DbOpenError`], whose lesson is that only *some* failures are worth
/// retrying and none are worth aborting the session for.
#[derive(Debug, Error)]
pub enum SizeStoreError {
    /// Another handle exists: `DatabaseAlreadyOpen`, `LockProtocolMismatch`, or a transaction in
    /// progress on open.
    #[error("{path}: size cache database is busy ({why})")]
    Busy {
        /// What was opened.
        path: String,
        /// redb's words.
        why: String,
    },
    /// This open (or this batch) gave up by policy: the repair budget fired (`RepairAborted`), or
    /// the engine refused the `Durability::None` a lazy batch asked for. Retrying the open later is
    /// a plain second open.
    #[error("{path}: size cache unavailable ({why})")]
    Unavailable {
        /// What was opened.
        path: String,
        /// What gave up.
        why: String,
    },
    /// The file is not a usable redb database (`Storage(Corrupted)`). We never delete it.
    #[error("{path}: size cache file is corrupt ({why})")]
    Corrupt {
        /// What was opened.
        path: String,
        /// redb's words.
        why: String,
    },
    /// The table's stored types differ from [`SIZES`] (`TableTypeMismatch`, `TypeDefinitionChanged`,
    /// `UpgradeRequired`): a schema bump, which costs walks, not data.
    #[error("{path}: size cache schema changed ({why})")]
    Schema {
        /// What was opened.
        path: String,
        /// redb's words.
        why: String,
    },
    /// A plain I/O failure (missing directory, permissions, full disk).
    #[error("{path}: size cache I/O error ({why})")]
    Io {
        /// What was opened.
        path: String,
        /// The OS's or redb's words.
        why: String,
    },
}

impl SizeStoreError {
    /// Whether the caller should *retry the open later* rather than treat the file as unusable:
    /// only the two "another handle / we gave up" shapes are worth a second attempt (§14). The one
    /// caller is `services::sizes`'s worker, which re-opens on the next `flush()` when this says
    /// yes (§14's "retrying the open later is a plain second open"); a corrupt or schema-changed
    /// file is never retried, because a second open of a damaged file says the same thing.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Busy { .. } | Self::Unavailable { .. })
    }
}

/// The knobs of [`SizeStore::open`] (a struct, because the workspace denies
/// `clippy::too_many_arguments` and a bare boolean trail invites mistakes).
#[derive(Clone, Debug)]
pub struct SizeOpenOpts {
    /// The page-cache cap. redb's default is 1 GiB; it is an eviction cap, not a reservation, but
    /// the cache should not outgrow its welcome (§14).
    pub cache_bytes: usize,
    /// Wall-clock budget for the allocator-state rebuild every open performs (§14). When it fires
    /// the open fails with [`SizeStoreError::Unavailable`] and the file stays untouched.
    pub repair_budget: Duration,
}

impl Default for SizeOpenOpts {
    fn default() -> Self {
        Self {
            cache_bytes: 8 * 1024 * 1024,
            repair_budget: Duration::from_millis(250),
        }
    }
}

/// A batched write: point removes, whole-subtree range removes, and upserts, applied **in that
/// order** inside one write transaction (§9.3: the durable shape of an invalidation plus the
/// landing rows of a walk, one commit, at most one fsync).
///
/// Keys are raw [`SizeKey::bytes`] copies so the service can queue deletes for keys whose row it
/// no longer holds in memory.
#[derive(Clone, Debug, Default)]
pub struct SizeBatch {
    /// Exact keys to delete.
    pub removes: Vec<Vec<u8>>,
    /// `[lo, hi)` ranges to delete wholesale (one `retain_in` per range).
    pub subtree_removes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Keys to write. Applied last, so a row that was invalidated and re-walked inside one batch
    /// ends up stored.
    pub upserts: Vec<(Vec<u8>, SizeRecord)>,
    /// Force the `Durability::Immediate` commit even for an upsert-only batch: the shutdown and
    /// `flush()` paths are how a `Durability::None` commit becomes real (§9.3's rule otherwise
    /// lives here).
    pub force_durable: bool,
}

/// What a [`SizeBatch`] actually changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchReport {
    /// Rows deleted by point removes (keys that had no row do not count).
    pub removed_points: usize,
    /// Rows deleted by the subtree range removes.
    pub removed_ranges: usize,
    /// Rows written.
    pub upserted: usize,
    /// The durability this batch was *committed* with: `true` for `Immediate`, `false` for
    /// `Durability::None`. The worker needs it to know when a lazy batch still owes a promotion
    /// (§9.3), which is why the store reports the decision it made instead of the caller
    /// re-deriving the rule.
    pub durable: bool,
}

impl BatchReport {
    /// Both remove counts together: the number §9.3's "~depth deletes" claim is about.
    #[must_use]
    pub fn removed_total(&self) -> usize {
        self.removed_points + self.removed_ranges
    }
}

/// The store's size numbers (§14's compaction trigger and the future Settings panel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeStoreStats {
    /// Rows in the table.
    pub rows: u64,
    /// Stored key+value bytes plus indexing overhead, as redb counts them.
    pub approximate_live_bytes: u64,
    /// The file's size on disk, which never shrinks without compaction.
    pub file_bytes: u64,
}

/// One survivor of the `largest` scan, ordered so that the entry a full heap evicts is the one
/// that belongs least: fewest bytes, and on a bytes-tie the *later* key. The tie-break is the key
/// itself, not the position it happened to be scanned from, because `SizeKey`'s order **is**
/// pre-order (§4 rule 1) — which is what makes a row from the file and a row from the mirror
/// comparable at all, and what keeps the answer stable when the service merges those two sources
/// (`SizeService::largest`, `services/sizes.rs`, §12).
struct LargestEntry {
    bytes: u64,
    key: Vec<u8>,
    record: SizeRecord,
}

impl PartialEq for LargestEntry {
    fn eq(&self, other: &Self) -> bool {
        (self.bytes, &self.key) == (other.bytes, &other.key)
    }
}

impl Eq for LargestEntry {}

impl PartialOrd for LargestEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LargestEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // More bytes is greater; on a tie the pre-order-*earlier* key is greater, so the heap's
        // minimum — the eviction candidate under `Reverse` — is the later of two equal-sized rows.
        self.bytes
            .cmp(&other.bytes)
            .then_with(|| other.key.cmp(&self.key))
    }
}

/// The bounded top-`n` accumulator of §13: a min-heap of at most `n` [`LargestEntry`], so a 500 k-row
/// scan costs `n` key clones and not 500 k. The eviction decision is `bytes`-then-key, both of which
/// are decidable from the **borrowed** key, which is why [`push`](Self::push) takes `&[u8]` and
/// clones only a row that survives. Crate-internal because the seam above it is
/// [`SizeService::largest`](crate::services::sizes::SizeService::largest), not a store handle (§12).
pub(crate) struct LargestHeap {
    cap: usize,
    heap: BinaryHeap<std::cmp::Reverse<LargestEntry>>,
}

impl LargestHeap {
    /// A heap that keeps `cap` rows (`cap == 0` swallows every push, which is what §13's "no rows"
    /// answer is).
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap,
            heap: BinaryHeap::with_capacity(cap),
        }
    }

    /// Offer one row. A row that cannot beat the current worst survivor is dropped without copying
    /// its key — the allocation discipline the whole type exists for.
    pub(crate) fn push(&mut self, key: &[u8], record: SizeRecord) {
        if self.cap == 0 {
            return;
        }
        let full = self.heap.len() >= self.cap;
        if full && !self.beyond_worst(key, record.bytes) {
            return;
        }
        if full {
            self.heap.pop();
        }
        self.heap.push(std::cmp::Reverse(LargestEntry {
            bytes: record.bytes,
            key: key.to_vec(),
            record,
        }));
    }

    /// `true` when `(bytes, key)` belongs in the top-`n` ahead of the heap's minimum.
    fn beyond_worst(&self, key: &[u8], bytes: u64) -> bool {
        self.heap.peek().is_some_and(|std::cmp::Reverse(top)| {
            bytes > top.bytes || (bytes == top.bytes && key < top.key.as_slice())
        })
    }

    /// The survivors, descending by bytes, ties in pre-order.
    pub(crate) fn finish(self) -> Vec<(Vec<u8>, SizeRecord)> {
        let mut kept: Vec<LargestEntry> = self
            .heap
            .into_iter()
            .map(|std::cmp::Reverse(e)| e)
            .collect();
        kept.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.key.cmp(&b.key)));
        kept.into_iter().map(|e| (e.key, e.record)).collect()
    }
}

/// The owner of the `Database` (§7: one writer; readers get a [`SizeReader`]).
///
/// The `Database` lives in an `Arc` because redb's read transactions only need `&Database`, while
/// `compact` needs `&mut`: exclusivity is *proved*, not hoped for, by `Arc::get_mut` returning
/// `Some` — a live [`SizeReader`] clone means "not quiescent", and [`SizeStore::compact`] skips.
/// The worker thread owns this value; the service publishes only reader clones.
pub struct SizeStore {
    path: PathBuf,
    db: Arc<Database>,
    /// §9.3 observability: commits that asked redb for the `Immediate` (fsync) policy — batches
    /// containing a remove, and forced flushes. It counts *the policy applied*, not an observed
    /// syscall: redb gives no handle on the `fsync` itself, and mtime archaeology cannot tell an
    /// fsync from a write the OS chose to defer. See `SizeService`'s durability tests, which are
    /// written against that limit.
    durable_commits: AtomicUsize,
    /// Commits that asked for `Durability::None`, i.e. that skipped the fsync (upsert-only
    /// batches). Counted only when `set_durability` accepted the request, so a refused policy is
    /// never mistaken for the lazy commit that did not happen.
    lazy_commits: AtomicUsize,
}

impl SizeStore {
    /// Open (creating if absent) the size file, bounded in time, mapping every failure to a
    /// [`SizeStoreError`] the caller can note and survive (§14).
    ///
    /// # Errors
    ///
    /// Any [`SizeStoreError`]; see the variants' meanings. A failure never touches the file.
    pub fn open(path: &std::path::Path, opts: &SizeOpenOpts) -> Result<Self, SizeStoreError> {
        let shown = path.display().to_string();
        let mut builder = redb::Builder::new();
        builder.set_cache_size(opts.cache_bytes);
        // The repair budget is wall-clock inside the callback because `RepairSession` exposes only
        // `abort`/`progress` (§14). The callback fires repeatedly during the allocator rebuild.
        let started = Instant::now();
        let budget = opts.repair_budget;
        builder.set_repair_callback(move |session: &mut RepairSession| {
            // Poll first: the callback is the only place `progress()` exists, and §14's budget is
            // "wall-clock in the callback" — `RepairSession` exposes no page count to bound, so
            // the poll keeps the progress contract and the *stop* decision is the clock.
            let _progress = session.progress();
            if started.elapsed() >= budget {
                session.abort();
            }
        });
        // `create` makes the file when absent and opens it when present; it never truncates.
        let db = builder.create(path).map_err(|e| map_db_error(&shown, e))?;
        // Verify the table's types now, while the open is fresh (§5: a mismatch is a schema bump,
        // reported once at open, not an error surfacing per read later). A read transaction cannot
        // create the table, so "missing" is the fresh-file success case.
        let txn = db.begin_read().map_err(|e| map_txn_error(&shown, e))?;
        match txn.open_table(SIZES) {
            Ok(_table) => {}
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(map_table_error(&shown, e)),
        }
        drop(txn);
        Ok(Self {
            path: path.to_path_buf(),
            db: Arc::new(db),
            durable_commits: AtomicUsize::new(0),
            lazy_commits: AtomicUsize::new(0),
        })
    }

    /// The path this store was opened from.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// A read handle for the service to publish. Cheap to clone; redb's reads are MVCC snapshots
    /// that never block the writer (§7). Every clone defeats compaction until it is dropped —
    /// that is the point of the handle being an `Arc` proof. The handle keeps the store's path so
    /// its errors name the file a reader actually read (a field report with two sessions must not
    /// be ambiguous).
    #[must_use]
    pub fn reader(&self) -> SizeReader {
        SizeReader {
            db: Arc::clone(&self.db),
            shown: self.path.display().to_string(),
        }
    }

    /// Commits that asked for the `Immediate` (fsync) policy: batches containing a remove, and
    /// forced flushes. The policy applied, not a syscall observed — see the field comment.
    #[must_use]
    pub fn durable_commits(&self) -> usize {
        self.durable_commits.load(AtomicOrdering::Acquire)
    }

    /// Commits that asked for `Durability::None` and were granted it (upsert-only batches).
    #[must_use]
    pub fn lazy_commits(&self) -> usize {
        self.lazy_commits.load(AtomicOrdering::Acquire)
    }

    /// Apply one batch in one write transaction, committing `Durability::Immediate` when the batch
    /// contains any remove (or when [`SizeBatch::force_durable`]), `Durability::None` otherwise
    /// (§9.3: losing an upsert costs a re-walk, losing a delete re-materialises a wrong number).
    ///
    /// # Errors
    ///
    /// Any [`SizeStoreError`]; the batch is atomic, so a failure means nothing was applied.
    pub fn write_batch(&self, batch: &SizeBatch) -> Result<BatchReport, SizeStoreError> {
        let shown = self.path.display().to_string();
        let mut tx = self
            .db
            .begin_write()
            .map_err(|e| map_txn_error(&shown, e))?;
        let has_remove = !batch.removes.is_empty() || !batch.subtree_removes.is_empty();
        let durable = has_remove || batch.force_durable;
        let report = {
            let mut table = tx
                .open_table(SIZES)
                .map_err(|e| map_table_error(&shown, e))?;
            let mut removed_points = 0usize;
            for key in &batch.removes {
                if table
                    .remove(key.as_slice())
                    .map_err(|e| map_storage_error(&shown, e))?
                    .is_some()
                {
                    removed_points += 1;
                }
            }
            let mut removed_ranges = 0usize;
            for (lo, hi) in &batch.subtree_removes {
                let mut counted = 0usize;
                table
                    .retain_in(lo.as_slice()..hi.as_slice(), |_key, _value| {
                        // `false` for every key in the range: that *is* the range delete, and the
                        // predicate visits exactly the keys in it, so it is also the counter.
                        counted += 1;
                        false
                    })
                    .map_err(|e| map_storage_error(&shown, e))?;
                removed_ranges += counted;
            }
            for (key, record) in &batch.upserts {
                table
                    .insert(key.as_slice(), *record)
                    .map_err(|e| map_storage_error(&shown, e))?;
            }
            BatchReport {
                removed_points,
                removed_ranges,
                upserted: batch.upserts.len(),
                durable,
            }
        };
        if !durable {
            // `Immediate` is redb's default; only the lazy policy has to say so. A refusal is
            // propagated rather than swallowed: the caller must not be told "that batch was made
            // lazy" when the engine refused the policy, and the `lazy_commits` counter below is
            // only bumped once the request is accepted. Refusing the batch (nothing is committed,
            // so nothing is silently durable) is the honest reading of §9.3 — and the modes that
            // refuse are the multi-process ones this store never opens (`Durability::None` is
            // accepted in the exclusive mode §14 pins), so it is a stop, not a data-loss risk.
            tx.set_durability(redb::Durability::None)
                .map_err(|e| SizeStoreError::Unavailable {
                    path: shown.clone(),
                    why: format!("lazy commit refused: {e}"),
                })?;
        }
        tx.commit().map_err(|e| map_commit_error(&shown, e))?;
        if durable {
            self.durable_commits.fetch_add(1, AtomicOrdering::AcqRel);
        } else {
            self.lazy_commits.fetch_add(1, AtomicOrdering::AcqRel);
        }
        Ok(report)
    }

    /// Delete every row (`Maintenance ▸ Reset size cache`, §5: a schema bump costs walks, not
    /// data). Drops and re-creates the table rather than removing rows one by one — redb 5 has no
    /// `clear_table` (§19), and `delete_table` on an empty database is a no-op returning `false`.
    ///
    /// Crate-internal because it opens a **write transaction on the caller's thread**, which §7
    /// forbids for anything a UI thread can reach: steps 5/9 route it through the service and its
    /// worker before a user can press the reset verb.
    ///
    /// # Errors
    ///
    /// Any [`SizeStoreError`].
    // The reset verb's seam: nothing in the shipped build calls it until step 5 wires
    // `Maintenance ▸ Reset size cache`, and the tests are the only caller today.
    #[allow(dead_code)]
    pub(crate) fn clear(&self) -> Result<(), SizeStoreError> {
        let shown = self.path.display().to_string();
        let tx = self
            .db
            .begin_write()
            .map_err(|e| map_txn_error(&shown, e))?;
        tx.delete_table(SIZES)
            .map_err(|e| map_table_error(&shown, e))?;
        // A delete is durable (§9.3's rule applied to the biggest delete there is).
        tx.commit().map_err(|e| map_commit_error(&shown, e))?;
        self.durable_commits.fetch_add(1, AtomicOrdering::AcqRel);
        Ok(())
    }

    /// Delete every row whose `walked_at` is strictly older than `epoch_secs` (§13). Returns the
    /// number of rows deleted, in **one** write transaction whose `retain` deletes as it walks.
    ///
    /// The in-place delete is the point. The shape that reads the doomed keys into a `Vec` first is
    /// one more transaction and a peak allocation of every dead key in the cache, and the caller
    /// that matters — §13's age backstop, run at open before the compaction that shrinks the file
    /// (§14) — is exactly the call that can find hundreds of thousands of dead rows, in a store
    /// whose whole design brief is that it must not outgrow its welcome. `retain`'s predicate is
    /// both the decision and the counter, which is the same trick [`write_batch`](Self::write_batch)'s
    /// `retain_in` already uses for a range delete.
    ///
    /// Crate-internal because it opens a **write transaction on the caller's thread**, which §7
    /// forbids: `begin_write` blocks, so this must reach the UI only through the service's worker
    /// (`SizeService::prune_before`, §12/§13). A published reader is not in the way — redb's MVCC
    /// snapshots keep serving page reads from the pre-prune commit while this one runs.
    ///
    /// # Errors
    ///
    /// Any [`SizeStoreError`]. A cache with nothing old enough to delete commits nothing: an
    /// unproductive vacuum is not allowed to count as a durable write.
    pub(crate) fn prune_before(&self, epoch_secs: i64) -> Result<usize, SizeStoreError> {
        let shown = self.path.display().to_string();
        let tx = self
            .db
            .begin_write()
            .map_err(|e| map_txn_error(&shown, e))?;
        let removed = {
            let mut table = match tx.open_table(SIZES) {
                Ok(table) => table,
                // A fresh file has no table and therefore nothing old; the transaction has
                // changed nothing, so dropping it uncommitted is the honest end of the call.
                Err(TableError::TableDoesNotExist(_)) => return Ok(0),
                Err(e) => return Err(map_table_error(&shown, e)),
            };
            let mut removed = 0usize;
            table
                .retain(|_key, value| {
                    if value.walked_at < epoch_secs {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                })
                .map_err(|e| map_storage_error(&shown, e))?;
            removed
        };
        if removed == 0 {
            return Ok(0);
        }
        // A delete is durable (§9.3: losing one re-materialises a wrong number), and `Immediate`
        // is the policy a redb write transaction carries unless a batch asks for the lazy one —
        // which is why this commits directly instead of routing through `write_batch`.
        tx.commit().map_err(|e| map_commit_error(&shown, e))?;
        self.durable_commits.fetch_add(1, AtomicOrdering::AcqRel);
        Ok(removed)
    }

    /// Row count, live-byte estimate, and file size (§14: compaction runs when the live bytes
    /// fall under half the file).
    ///
    /// # Errors
    ///
    /// Any [`SizeStoreError`].
    pub fn stats(&self) -> Result<SizeStoreStats, SizeStoreError> {
        let shown = self.path.display().to_string();
        let tx = self.db.begin_read().map_err(|e| map_txn_error(&shown, e))?;
        let (rows, live_bytes) = match tx.open_table(SIZES) {
            Ok(table) => {
                let table_stats = table.stats().map_err(|e| map_storage_error(&shown, e))?;
                let n = table.len().map_err(|e| map_storage_error(&shown, e))?;
                drop(table);
                (n, table_stats.stored_bytes() + table_stats.metadata_bytes())
            }
            Err(TableError::TableDoesNotExist(_)) => (0, 0),
            Err(e) => return Err(map_table_error(&shown, e)),
        };
        drop(tx);
        let file_bytes = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok(SizeStoreStats {
            rows,
            approximate_live_bytes: live_bytes,
            file_bytes,
        })
    }

    /// Compact the file (`CompactionMode::Balanced`, §14), **only if this store holds the last
    /// handle in the process**: redb's `compact` needs `&mut Database`, and the exclusivity proof
    /// here is `Arc::get_mut` returning `Some`. A live [`SizeReader`] clone means "not quiescent",
    /// so the call skips (`Ok(false)`) rather than racing — §7's correction of rev 1's "at a
    /// moment when no read transaction is open", which was a race, not a policy. The caller (the
    /// worker, at the two quiescent points) decides *when* to try; this decides whether it may.
    ///
    /// # Errors
    ///
    /// A compaction that starts and fails returns a [`SizeStoreError`]; skipping is not an error.
    pub fn compact(&mut self) -> Result<bool, SizeStoreError> {
        let shown = self.path.display().to_string();
        let Some(db) = Arc::get_mut(&mut self.db) else {
            return Ok(false);
        };
        db.compact(redb::CompactionMode::Balanced)
            .map_err(|e| map_compaction_error(&shown, e))
    }

    /// `true` when [`compact`](Self::compact) would find the exclusivity proof to hold, i.e. this
    /// store is the only handle.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        Arc::strong_count(&self.db) == 1 && Arc::weak_count(&self.db) == 0
    }
}

/// The read-only half of the store, publishable to any number of readers while the worker owns
/// the writes (§7). Read transactions are opened and dropped inside each call: no snapshot
/// outlives a method, or it would pin space against page reuse.
#[derive(Clone)]
pub struct SizeReader {
    db: Arc<Database>,
    /// The file this handle reads, for the errors: a reader's failure ends up in a startup note or
    /// a field report, and two sessions must not both say `"sizes.redb"` (review B8/F10).
    shown: String,
}

impl SizeReader {
    /// Read many keys in **one** read transaction (§8's read-path rule: nothing per row). The
    /// keys are sorted for the lookup so siblings share leaf pages; the answer keeps the callers'
    /// order. No `AccessGuard` escapes: every value is decoded into an owned [`SizeRecord`] and the
    /// transaction is dropped before returning, so no snapshot pins space across a call.
    ///
    /// # Errors
    ///
    /// [`SizeStoreError`] on a storage failure; a missing table reads as "all misses".
    pub fn read_many(&self, keys: &[&SizeKey]) -> Result<Vec<Option<SizeRecord>>, SizeStoreError> {
        let mut answers: Vec<Option<SizeRecord>> = vec![None; keys.len()];
        if keys.is_empty() {
            return Ok(answers);
        }
        // One transaction, keys visited in byte order so siblings share leaf pages (§8's read
        // path); the answers go back into the callers' order.
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_by_key(|&ix| keys[ix].bytes());
        let shown = &self.shown;
        let tx = self.db.begin_read().map_err(|e| map_txn_error(shown, e))?;
        let table = match tx.open_table(SIZES) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(answers),
            Err(e) => return Err(map_table_error(shown, e)),
        };
        for ix in order {
            let record = table
                .get(keys[ix].bytes())
                .map_err(|e| map_storage_error(shown, e))?
                .map(|guard| guard.value());
            answers[ix] = record;
        }
        drop(tx);
        Ok(answers)
    }

    /// This key and its whole subtree, pre-order, capped at `limit` (§12's Size Tree read).
    ///
    /// # Errors
    ///
    /// As [`read_many`](Self::read_many).
    pub fn read_subtree(
        &self,
        root: &SizeKey,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, SizeRecord)>, SizeStoreError> {
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let shown = &self.shown;
        let tx = self.db.begin_read().map_err(|e| map_txn_error(shown, e))?;
        let table = match tx.open_table(SIZES) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(out),
            Err(e) => return Err(map_table_error(shown, e)),
        };
        let (lo, hi) = root.self_or_subtree_bounds();
        let range = table
            .range(lo.as_slice()..hi.as_slice())
            .map_err(|e| map_storage_error(shown, e))?;
        for item in range.take(limit) {
            let (key, value) = item.map_err(|e| map_storage_error(shown, e))?;
            out.push((key.value().to_vec(), value.value()));
        }
        drop(tx);
        Ok(out)
    }

    /// Every row in the table, pre-order, offered to `heap` (§13's full scan). The bound belongs to
    /// the caller, and the keys are handed over **borrowed**, so the scan allocates per
    /// **survivor**, never per row — the discipline [`LargestHeap`] exists to keep.
    ///
    /// Private because the seam above it is [`largest`](Self::largest) and, past that,
    /// [`SizeService::largest`](crate::services::sizes::SizeService::largest): a full scan belongs to
    /// a user-triggered verb on a job thread, never to a frame (§13).
    ///
    /// # Errors
    ///
    /// As [`read_many`](Self::read_many): a missing table is the empty success.
    fn scan_into(&self, heap: &mut LargestHeap) -> Result<(), SizeStoreError> {
        let shown = &self.shown;
        let tx = self.db.begin_read().map_err(|e| map_txn_error(shown, e))?;
        let table = match tx.open_table(SIZES) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(map_table_error(shown, e)),
        };
        for item in table.range(..).map_err(|e| map_storage_error(shown, e))? {
            let (key, value) = item.map_err(|e| map_storage_error(shown, e))?;
            heap.push(key.value(), value.value());
        }
        drop(tx);
        Ok(())
    }

    /// The `n` largest cached directories, descending by bytes, ties in pre-order (§13). The
    /// mirror-free form of [`SizeService::largest`](crate::services::sizes::SizeService::largest),
    /// which is what the store's own tests drive — and the form the service seeds its merge with,
    /// which is sound because a row outside the file's own top-`n` can never be in the top-`n` of
    /// the file *and* the mirror together.
    ///
    /// # Errors
    ///
    /// As [`read_many`](Self::read_many).
    pub(crate) fn largest(&self, n: usize) -> Result<Vec<(Vec<u8>, SizeRecord)>, SizeStoreError> {
        let mut heap = LargestHeap::new(n);
        self.scan_into(&mut heap)?;
        Ok(heap.finish())
    }

    /// The file this handle reads (a log line, not a user-facing string).
    #[must_use]
    pub fn path(&self) -> &str {
        &self.shown
    }
}

// --------------------------------------------------------------------------------  error mapping

fn map_db_error(path: &str, e: DatabaseError) -> SizeStoreError {
    match e {
        // Another handle exists (design §14: the single-instance guard makes this rare, and
        // `--no-daemon` after a crash can still do it).
        DatabaseError::DatabaseAlreadyOpen | DatabaseError::LockProtocolMismatch => {
            SizeStoreError::Busy {
                path: path.to_string(),
                why: e.to_string(),
            }
        }
        // Our own budget fired; a later retry is a plain second open.
        DatabaseError::RepairAborted => SizeStoreError::Unavailable {
            path: path.to_string(),
            why: e.to_string(),
        },
        // The file is from an older redb: a schema problem, not a corrupt one.
        DatabaseError::UpgradeRequired(version) => SizeStoreError::Schema {
            path: path.to_string(),
            why: format!("file format version {version}"),
        },
        // A leaked transaction of this process; like the other "a handle exists" case.
        DatabaseError::TransactionInProgress => SizeStoreError::Busy {
            path: path.to_string(),
            why: e.to_string(),
        },
        DatabaseError::Storage(StorageError::Corrupted(_)) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        DatabaseError::Storage(other) => map_storage_error(path, other),
        // `DatabaseError` is `#[non_exhaustive]`; a future variant describes a file we cannot
        // open, which is exactly the "note it and run memory-only" path.
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

fn map_table_error(path: &str, e: TableError) -> SizeStoreError {
    match e {
        TableError::TableTypeMismatch(_) | TableError::TypeDefinitionChanged { .. } => {
            SizeStoreError::Schema {
                path: path.to_string(),
                why: e.to_string(),
            }
        }
        TableError::Storage(StorageError::Corrupted(_)) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

fn map_txn_error(path: &str, e: TransactionError) -> SizeStoreError {
    match e {
        TransactionError::WouldBlock => SizeStoreError::Busy {
            path: path.to_string(),
            why: e.to_string(),
        },
        TransactionError::Storage(StorageError::Corrupted(_)) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

fn map_storage_error(path: &str, e: StorageError) -> SizeStoreError {
    match e {
        StorageError::Corrupted(_) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        // redb reports "the storage does not hold a redb database" (magic-number mismatch, bad
        // header) as an `Io` of kind `InvalidData` — `StorageError::not_a_database`, error.rs:145.
        // A file that is not ours is the Corrupt case (§14: note it, memory-only, leave it), not
        // a transient I/O failure worth another look.
        StorageError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidData => {
            SizeStoreError::Corrupt {
                path: path.to_string(),
                why: e.to_string(),
            }
        }
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

fn map_commit_error(path: &str, e: CommitError) -> SizeStoreError {
    match e {
        CommitError::Storage(StorageError::Corrupted(_)) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        CommitError::Storage(other) => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
        // A poisoned transaction means a panic crossed redb mid-batch; the session's crash guard
        // is the recovery story, and the batch did not happen.
        CommitError::TransactionPoisoned => SizeStoreError::Unavailable {
            path: path.to_string(),
            why: e.to_string(),
        },
        // `CommitError` is `#[non_exhaustive]`.
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

fn map_compaction_error(path: &str, e: CompactionError) -> SizeStoreError {
    match e {
        CompactionError::TransactionInProgress => SizeStoreError::Busy {
            path: path.to_string(),
            why: e.to_string(),
        },
        CompactionError::Storage(StorageError::Corrupted(_)) => SizeStoreError::Corrupt {
            path: path.to_string(),
            why: e.to_string(),
        },
        other => SizeStoreError::Io {
            path: path.to_string(),
            why: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host key of a unix-absolute test path — the only way a host directory can be named
    /// (F1 deleted the `FsPath` entry point, so a test cannot accidentally build a second key for
    /// the same directory).
    fn fs_key(text: &str) -> SizeKey {
        SizeKey::host(&AbsPath::from_path(text).expect("absolute test path"))
    }

    /// The `ar:` key of an archive-store path.
    fn ar_key(path: &FsPath) -> SizeKey {
        SizeKey::archive(path).expect("archive-store test path")
    }

    /// Reads go through a handle, never through a `SizeStore` convenience wrapper: a wrapper that
    /// clones the `Arc<Database>` transiently defeats `is_quiescent`, which is a real property the
    /// compaction test asserts.
    fn read(store: &SizeStore, keys: &[&SizeKey]) -> Vec<Option<SizeRecord>> {
        store.reader().read_many(keys).expect("read")
    }

    fn read_subtree(store: &SizeStore, root: &SizeKey, limit: usize) -> Vec<(Vec<u8>, SizeRecord)> {
        store.reader().read_subtree(root, limit).expect("scan")
    }

    /// The encoded bytes with the separators drawn, so a test can assert §4's table byte for byte.
    fn esc(key: &SizeKey) -> String {
        String::from_utf8_lossy(key.bytes()).replace('\0', "␄")
    }

    fn record(bytes: u64, walked_at: i64, flags: u16) -> SizeRecord {
        SizeRecord {
            bytes,
            files: bytes % 100,
            dirs: 0,
            walked_at,
            flags,
        }
    }

    fn tmp_dir(tag: &str) -> crate::scratch::Scratch {
        crate::scratch::Scratch::new(tag)
    }

    fn open_store(dir: &std::path::Path) -> SizeStore {
        SizeStore::open(
            &dir.join("sizes.redb"),
            &SizeOpenOpts {
                cache_bytes: 1024 * 1024,
                repair_budget: Duration::from_secs(5),
            },
        )
        .expect("open")
    }

    fn put(store: &SizeStore, key: &SizeKey, rec: SizeRecord) {
        store
            .write_batch(&SizeBatch {
                upserts: vec![(key.bytes().to_vec(), rec)],
                ..SizeBatch::default()
            })
            .expect("write");
    }

    // §4 rule 1: byte order is pre-order DFS — a child sorts directly after its parent, before
    // any sibling that merely shares the parent's name as a prefix.
    #[test]
    fn a_child_sorts_directly_after_its_parent_before_name_prefixed_siblings() {
        let mut keys: Vec<SizeKey> = ["/a", "/a.txt", "/a-b", "/a b", "/a/b"]
            .iter()
            .map(|t| fs_key(t))
            .collect();
        keys.sort();
        let order: Vec<String> = keys
            .iter()
            .map(|k| k.decode().expect("decodes").to_string())
            .collect();
        assert_eq!(
            order,
            ["/a", "/a/b", "/a b", "/a-b", "/a.txt"],
            "the separator (0x00) sorts below space (0x20), '-' (0x2D) and '.' (0x2E), so the \
             subtree of /a is contiguous: /a, /a/b, then the name-prefixed siblings"
        );
    }

    // §4's table, byte for byte.
    #[test]
    fn the_encoding_is_scheme_plus_nul_prefixed_components() {
        assert_eq!(esc(&fs_key("/a/b")), "fs:␄/␄a␄b");
        // A unix host has no Prefix component; the root is its own component.
        assert_eq!(esc(&fs_key("/")), "fs:␄/");
        assert_eq!(esc(&fs_key("/a b/c")), "fs:␄/␄a b␄c");
    }

    #[test]
    fn windows_store_roots_stay_distinct_keys_on_every_host() {
        // §4 rule 5's cross-volume fold: `C:/a`, `D:/a`, a UNC share and the extended-length form
        // must never share a key. Built through `AbsPath::from_windows`, which stores the text
        // verbatim, so this holds on a unix host (where each spelling is one opaque component)
        // and on a Windows host (where they split into prefix + root + name).
        let mut seen: Vec<Vec<u8>> = Vec::new();
        for text in ["C:/a", "D:/a", "\\\\nas\\share\\a", "\\\\?\\C:\\a"] {
            let abs = AbsPath::from_windows(text).expect("windows-absolute");
            let key = SizeKey::host(&abs);
            assert!(
                !seen.contains(&key.bytes().to_vec()),
                "{text} collides with an earlier root: {key}"
            );
            seen.push(key.bytes().to_vec());
        }
    }

    // §4 rule 4: the escape set, and the collision it prevents.
    #[test]
    fn a_member_named_with_a_nul_or_a_percent_cannot_become_a_split_pair() {
        let host = AbsPath::from_path("/x.zip").expect("absolute");
        // The member `a\0b` (which `clean_internal_path` lets through, `archive/vfs.rs:49-54`) …
        let nul_member = FsPath::archive(host.clone(), None, "a\0b").expect("store path");
        // … versus the two-segment member `a/b`, versus a member literally named `a%2Fb`.
        let pair = FsPath::archive(host.clone(), None, "a/b").expect("store path");
        let literal = FsPath::archive(host, None, "a%2Fb").expect("store path");
        let nul_key = ar_key(&nul_member);
        assert_eq!(esc(&nul_key), "ar:␄/x.zip␄␄a%00b", "the NUL is escaped");
        assert_eq!(esc(&ar_key(&pair)), "ar:␄/x.zip␄␄a␄b");
        assert_eq!(
            esc(&ar_key(&literal)),
            "ar:␄/x.zip␄␄a%252Fb",
            "a literal % is re-escaped, so `%2F` text cannot impersonate an escaped `/`"
        );
        assert_ne!(nul_key, ar_key(&pair));
        assert_ne!(ar_key(&literal), ar_key(&pair));
    }

    // §4's table: the outer archive and the nested archive are different keys.
    #[test]
    fn the_outer_and_nested_archive_stores_are_distinct() {
        let host = AbsPath::from_path("/x.zip").expect("absolute");
        let outer = FsPath::archive(host.clone(), None, "docs/x").expect("store path");
        let nested =
            FsPath::archive(host, Some("inner.zip".to_string()), "docs/x").expect("store path");
        assert_eq!(esc(&ar_key(&outer)), "ar:␄/x.zip␄␄docs␄x");
        assert_eq!(esc(&ar_key(&nested)), "ar:␄/x.zip␄inner.zip␄docs␄x");
        assert_ne!(ar_key(&outer), ar_key(&nested));
    }

    // §4 rule 6, the `to_string_lossy` comparison: `\xff` and `\xfe` must not fold.
    #[test]
    fn a_non_utf8_unix_name_survives_and_does_not_collide() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            let a = AbsPath::from_path(OsString::from_vec(b"/tmp/\xff".to_vec())).expect("valid");
            let b = AbsPath::from_path(OsString::from_vec(b"/tmp/\xfe".to_vec())).expect("valid");
            let ka = SizeKey::host(&a);
            let kb = SizeKey::host(&b);
            assert_ne!(
                ka, kb,
                "to_string_lossy would fold both to U+FFFD (DirToken::of)"
            );
            assert_eq!(SizeKey::host(&a), ka, "encoding is deterministic");
            // The raw byte is what the key holds …
            assert!(
                ka.bytes().ends_with(b"\xff"),
                "the component is the OS bytes, not a rendering: {ka}"
            );
            // … and `decode()` is a display helper, not an inverse, for exactly this case
            // (`FsPath::relative` is a `String`, so the answer carries U+FFFD and re-encoding it
            // gives a *different* key — the row itself stays keyed by the real bytes).
            let lossy = ka.decode().expect("lossy but well-formed");
            assert_eq!(
                lossy
                    .host_abs()
                    .map(|abs| SizeKey::host(&abs))
                    .expect("re-encodable")
                    .bytes(),
                b"fs:\0/\0tmp\0\xef\xbf\xbd",
                "the lossy path re-encodes to the replacement-character key, never to `ka`"
            );
        }
    }

    /// The claim `services/dirs.rs` used to pin against its own (now deleted) `DirSizeStatKey`:
    /// the same directory reached through a path that needed cleaning is ONE row, not two.
    ///
    /// It belongs here rather than there because the reason it holds is the key's construction:
    /// [`SizeKey::host`] takes an [`AbsPath`], and `AbsPath` is cleaned by construction (§4 rule 5),
    /// so a `/a/./b` spelling can never reach the encoder to disagree with `/a/b` in the first place.
    #[test]
    fn a_cleaned_spelling_is_the_same_row_as_the_clean_one() {
        let clean = SizeKey::host(&AbsPath::from_path("/a/b").expect("absolute"));
        let dirty = SizeKey::host(&AbsPath::from_path("/a/./b").expect("cleans to /a/b"));
        assert_eq!(clean, dirty, "one directory, one key");
        assert_eq!(
            clean,
            SizeKey::host(&AbsPath::from_path("/a/b/.").expect("cleans too")),
            "a trailing '.' is the same directory"
        );
        // Not a vacuous equality: the child of that directory is a different row.
        assert_ne!(
            clean,
            SizeKey::host(&AbsPath::from_path("/a/b/c").expect("absolute"))
        );
    }

    // F1: one key per path. `SizeKey::of` used to route an `Fs`-store `FsPath` through
    // `host_abs()`/`to_relative()` (lossy text, prefix-dropping), so the same directory reached
    // through the two entry points got two different keys — and the bare `fs:` scheme, which §4
    // rule 3 forbids as a row, was the fallback. Neither is constructible now that `host` is the
    // only host entry point.
    #[test]
    fn no_entry_point_invents_a_second_key_for_one_directory() {
        // Every host path, however spelled, keys through `host` alone; the shapes that used to
        // disagree (`/a`, a Windows spelling on a unix host, a non-UTF-8 name) each get one key,
        // and none of them has the ancestor the old `of` invented.
        for text in ["/a", "/a/b", "/", "/My Docs"] {
            let abs = AbsPath::from_path(text).expect("absolute");
            let key = SizeKey::host(&abs);
            assert_eq!(key, SizeKey::host(&abs), "deterministic");
            assert!(
                !key.is_bare_scheme(),
                "{text} produced the scheme-alone key"
            );
            assert!(
                key.ancestors().all(|a| !a.ends_with(b"fs:")),
                "§4 rule 3: the bare scheme is never an ancestor ({text})"
            );
        }
        // An `Fs`-store `FsPath` cannot be keyed at all: `archive` refuses it (and a debug build
        // says so), which is what makes the F1 mistake an assert problem instead of a
        // wrong-number problem. `host` is the only way, and it is lossless.
        #[cfg(debug_assertions)]
        {
            let as_store =
                FsPath::resolve("/a", std::path::Path::new("/cwd"), None).expect("store path");
            assert!(matches!(as_store.store, VfsKind::Fs));
            let refused = std::panic::catch_unwind(|| SizeKey::archive(&as_store));
            assert!(
                refused.is_err(),
                "a debug build asserts on the wrong entry point"
            );
        }
        // And the store-space entry point is exact: the same archive path keys identically twice,
        // and differently from the host file it lives in.
        let zip = FsPath::archive(AbsPath::from_path("/x.zip").expect("h"), None, "docs")
            .expect("store path");
        let member = SizeKey::archive(&zip).expect("archive key");
        assert_eq!(member, ar_key(&zip));
        assert_ne!(
            member,
            SizeKey::host(&AbsPath::from_path("/x.zip").expect("h"))
        );
    }

    // F1/§9.5: the bare-scheme key is unrepresentable from a path, and a hand-made one is refused
    // by the encoder's own predicate so the denial list can be checked against it.
    #[test]
    fn the_bare_scheme_is_recognised_and_never_produced() {
        for raw in [b"fs:".to_vec(), b"ar:".to_vec()] {
            assert!(
                SizeKey::from_raw(raw.clone()).is_bare_scheme(),
                "{} is a scheme, not a path",
                String::from_utf8_lossy(&raw)
            );
        }
        assert!(!fs_key("/").is_bare_scheme(), "`/` is one component");
        assert!(
            !ar_key(
                &FsPath::archive(AbsPath::from_path("/x.zip").expect("h"), None, "")
                    .expect("store")
            )
            .is_bare_scheme()
        );
        // `ancestors` never yields it (§4 rule 3), so a chain delete cannot reach "the whole world".
        assert!(fs_key("/a/b/c").ancestors().all(|a| !a.ends_with(b"fs:")));
    }

    // F12: the honest shape of `decode()` on a host key it cannot invert.
    #[cfg(unix)]
    #[test]
    fn a_windows_formed_host_key_does_not_decode_on_a_unix_host() {
        let abs = AbsPath::from_windows("C:/a/b").expect("windows form");
        let key = SizeKey::host(&abs);
        assert_eq!(
            esc(&key),
            "fs:␄C:\\a\\b",
            "one opaque component (§4 rule 5)"
        );
        assert_eq!(
            key.decode(),
            None,
            "the joined text is not an absolute unix path, so there is no `FsPath` to hand back: \
             the row is still correct, the display name is simply unavailable"
        );
    }

    /// The other Windows spelling, and the one the doc used to promise: a key **written by a
    /// Windows host** for `C:/a/b`, read on a unix one. Its components are `C:`, `/`, `a`, `b`,
    /// and `PathBuf::push` clears the buffer when it is handed `/` — so the join answers `/a/b`, an
    /// absolute unix path that may exist and is a different directory (review finding 6: a wrong
    /// label, not §4 rule 7's honest loss). The round trip through `SizeKey::host` is what refuses
    /// it, and this is the case the UNC-shaped test above could not see.
    #[cfg(unix)]
    #[test]
    fn a_key_written_on_windows_decodes_to_no_path_on_unix() {
        let carried = SizeKey::from_raw(b"fs:\0C:\0/\0a\0b".to_vec());
        assert_eq!(
            esc(&carried),
            "fs:␄C:␄/␄a␄b",
            "the four-component spelling `SizeKey::host` writes on a Windows host"
        );
        assert_eq!(
            carried.host_abs(),
            None,
            "the joined text is `/a/b`, which this host would encode as something else entirely"
        );
        assert_eq!(
            carried.decode(),
            None,
            "and `decode`'s `fs:` arm goes through `host_abs`, so it says so too"
        );
        // The UNC shape, spelled the way a Windows host spells it: the joined text is not even
        // absolute here, and both guards agree.
        let unc = SizeKey::from_raw(b"fs:\0\\\\nas\\share\0/\0a".to_vec());
        assert_eq!(
            unc.host_abs(),
            None,
            "a UNC share is not a unix path either"
        );
        // …and the guard costs nothing to a key this host wrote: `host` then `host_abs` is the
        // identity, drive-relative spellings included.
        for text in ["/", "/a", "/a/b/c", "/My Docs/x-1"] {
            let key = fs_key(text);
            assert_eq!(
                key.host_abs().map(|abs| SizeKey::host(&abs)),
                Some(key.clone()),
                "{text} round-trips through `host_abs` on its own host"
            );
            assert_eq!(
                key.host_abs().map(|abs| abs.to_string_lossy().to_owned()),
                Some(text.to_string()),
                "and the answer is the path itself"
            );
        }
    }

    // §4 rule 3: ancestors are the cut points, the scheme alone is never one.
    #[test]
    fn ancestors_lists_exactly_the_strict_parents() {
        let deep = fs_key("/a/b/c/d");
        let got: Vec<Vec<u8>> = deep.ancestors().map(<[u8]>::to_vec).collect();
        let want: Vec<Vec<u8>> = ["fs:\0/", "fs:\0/\0a", "fs:\0/\0a\0b", "fs:\0/\0a\0b\0c"]
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
        assert_eq!(got, want);
        // The root row has no ancestors ("the whole world" is not a row, §4 rule 3) …
        assert_eq!(fs_key("/").ancestors().count(), 0);
        // … and one level below it, `/` is the only one.
        let root = fs_key("/");
        assert_eq!(
            fs_key("/a").ancestors().collect::<Vec<_>>(),
            vec![root.bytes()]
        );
    }

    #[test]
    fn subtree_ranges_cover_descendants_only() {
        let parent = fs_key("/a");
        let (lo, hi) = parent.subtree_bounds();
        let inside = |k: &SizeKey| k.bytes() >= lo.as_slice() && k.bytes() < hi.as_slice();
        assert!(inside(&fs_key("/a/b")));
        assert!(inside(&fs_key("/a/b/c")));
        assert!(
            !inside(&parent),
            "the strict subtree excludes the subject itself"
        );
        assert!(
            !inside(&fs_key("/a.txt")),
            "a name-prefixed sibling stays out"
        );
        assert!(!inside(&fs_key("/a b")));
        assert!(!inside(&fs_key("/ab")));
        assert!(!inside(&fs_key("/z")));
        // "self or subtree" adds exactly the subject.
        let (slo, shi) = parent.self_or_subtree_bounds();
        assert!(parent.bytes() >= slo.as_slice() && parent.bytes() < shi.as_slice());
    }

    #[test]
    fn ancestor_or_self_is_component_checked() {
        let a = fs_key("/a");
        assert!(a.is_ancestor_or_self(&a));
        assert!(a.is_ancestor_or_self(&fs_key("/a/b")));
        assert!(!a.is_ancestor_or_self(&fs_key("/a.txt")));
        assert!(!fs_key("/a/b").is_ancestor_or_self(&a), "direction matters");
    }

    // §4 rule 7: decode round-trips, host and store.
    #[test]
    fn decode_round_trips_host_and_store_paths() {
        for text in ["/", "/a", "/a/b/c", "/My Docs/x-1"] {
            let key = fs_key(text);
            assert_eq!(key.decode().map(|f| f.to_string()), Some(text.to_string()));
        }
        let host = AbsPath::from_path("/x.zip").expect("absolute");
        let store = FsPath::archive(host, Some("n.7z".to_string()), "docs/x").expect("store path");
        let key = ar_key(&store);
        assert_eq!(key.decode(), Some(store));
        // The store root round-trips to the store root (the empty member component included).
        let root = FsPath::archive(AbsPath::from_path("/x.zip").expect("host"), None, "")
            .expect("store path");
        let root_key = ar_key(&root);
        assert_eq!(root_key.decode(), Some(root.clone()));
        // And the store root is a strict ancestor of its members (§4 rule 3 works for `ar:` too
        // because the nested field keeps the cut-point lattice connected).
        let member =
            FsPath::archive(AbsPath::from_path("/x.zip").expect("h"), None, "docs").expect("m");
        let member_key = ar_key(&member);
        assert!(member_key.ancestors().any(|a| a == root_key.bytes()));
    }

    #[test]
    fn a_windows_spelled_unix_path_is_one_opaque_component() {
        // §4 rule 5's tail: on a unix host `C:\a\b` is stored verbatim, so it must behave as one
        // component with no parent cut-point (an invalidation of a made-up `C:` "root" can never
        // reach it, which is a lost hit, not a wrong number).
        #[cfg(unix)]
        {
            let abs = AbsPath::from_windows("C:/a/b").expect("windows form");
            let key = SizeKey::host(&abs);
            assert_eq!(esc(&key), "fs:␄C:\\a\\b");
            assert_eq!(key.ancestors().count(), 0, "no interior cut points to fake");
        }
    }

    #[test]
    fn display_is_readable_for_test_messages() {
        assert_eq!(fs_key("/a").to_string(), "fs:␀/␀a");
    }

    // --------------------------------------------------------------------------------  SizeRecord

    #[test]
    fn a_record_round_trips_through_its_32_byte_encoding() {
        let r = SizeRecord {
            bytes: 0x0102_0304_0506_0708,
            files: 0x1122_3344_5566_7788,
            dirs: 0xAABB_CCDD,
            walked_at: -1_700_000_000,
            flags: F_SUBTREE_KNOWN | F_FROM_CACHE,
        };
        let wide = r.to_bytes();
        assert_eq!(wide.len(), RECORD_WIDTH);
        assert_eq!(
            &wide[RECORD_SIGNIFICANT..],
            &[0, 0],
            "the reserved bytes are written zero"
        );
        assert_eq!(SizeRecord::from_bytes(&wide), Some(r));
        assert_eq!(
            <SizeRecord as redb::Value>::fixed_width(),
            Some(RECORD_WIDTH)
        );
        assert!(
            SizeRecord::from_bytes(&wide[..31]).is_none(),
            "a short buffer is not a record"
        );
    }

    #[test]
    fn a_full_width_record_decodes_for_boundary_values() {
        let cases = [
            SizeRecord {
                bytes: 0,
                files: 0,
                dirs: 0,
                walked_at: 0,
                flags: 0,
            },
            SizeRecord {
                bytes: u64::MAX,
                files: u64::MAX,
                dirs: u32::MAX,
                walked_at: i64::MIN,
                flags: u16::MAX,
            },
            SizeRecord {
                bytes: 1,
                files: u64::MAX,
                dirs: 0,
                walked_at: i64::MAX,
                flags: F_PARTIAL,
            },
        ];
        for r in cases {
            assert_eq!(SizeRecord::from_bytes(&r.to_bytes()), Some(r));
            // And through the redb `Value` pair, which is what the table stores.
            let wide = <SizeRecord as redb::Value>::as_bytes(&r);
            assert_eq!(wide.as_ref(), &r.to_bytes()[..]);
            assert_eq!(<SizeRecord as redb::Value>::from_bytes(wide.as_ref()), r);
        }
    }

    #[test]
    fn flag_helpers_add_has_and_clear() {
        let r = record(10, 1, 0).with_flag(F_SUBTREE_KNOWN);
        assert!(r.has_flag(F_SUBTREE_KNOWN));
        assert!(!r.has_flag(F_PARTIAL));
        assert_eq!(r.without_flag(F_SUBTREE_KNOWN).flags, 0);
    }

    // --------------------------------------------------------------------------------  the store

    #[test]
    fn a_fresh_file_opens_and_reads_empty() {
        let dir = tmp_dir("sizes-fresh");
        let store = open_store(dir.path());
        assert!(read(&store, &[]).is_empty());
        assert!(read(&store, &[&fs_key("/a")]).iter().all(Option::is_none));
        let stats = store.stats().expect("stats");
        assert_eq!(stats.rows, 0);
        assert!(stats.file_bytes > 0, "the file exists after create");
    }

    #[test]
    fn rows_survive_a_reopen_and_read_many_keeps_the_callers_order() {
        let dir = tmp_dir("sizes-reopen");
        {
            let store = open_store(dir.path());
            // An upsert-only batch is lazy; force it durable so the reopen can see the rows (the
            // §9.3 rule itself is the next tests' subject).
            store
                .write_batch(&SizeBatch {
                    upserts: vec![
                        (fs_key("/a").bytes().to_vec(), record(11, 1, 0)),
                        (
                            fs_key("/a/b").bytes().to_vec(),
                            record(22, 1, F_SUBTREE_KNOWN),
                        ),
                    ],
                    force_durable: true,
                    ..SizeBatch::default()
                })
                .expect("write");
        }
        let store = open_store(dir.path());
        let keys = [fs_key("/a/b"), fs_key("/missing"), fs_key("/a")];
        let refs: Vec<&SizeKey> = keys.iter().collect();
        let got = read(&store, &refs);
        assert_eq!(got[0], Some(record(22, 1, F_SUBTREE_KNOWN)));
        assert_eq!(got[1], None);
        assert_eq!(got[2], Some(record(11, 1, 0)));
    }

    // §9.3: a batch containing any remove is durable; an upsert-only batch is not. Observed
    // through the store's commit counters (the cheap, deterministic half), and by what a reopen
    // of a *forced* batch can show (the expensive half).
    #[test]
    fn a_batch_with_a_remove_commits_immediate_and_an_upsert_only_batch_does_not() {
        let dir = tmp_dir("sizes-durability");
        let store = open_store(dir.path());
        put(&store, &fs_key("/a"), record(1, 1, 0));
        assert_eq!(store.durable_commits(), 0);
        assert_eq!(store.lazy_commits(), 1, "upsert-only skipped the fsync");
        store
            .write_batch(&SizeBatch {
                removes: vec![fs_key("/a").bytes().to_vec()],
                ..SizeBatch::default()
            })
            .expect("remove");
        assert_eq!(store.durable_commits(), 1, "any remove forces Immediate");
        assert_eq!(store.lazy_commits(), 1, "and did not also count as lazy");
        let report = store
            .write_batch(&SizeBatch {
                subtree_removes: vec![("fs:\0/".into(), "fs:\0/\x7f".into())],
                ..SizeBatch::default()
            })
            .expect("range remove of nothing");
        assert_eq!(report.removed_total(), 0, "the row was already gone");
        assert_eq!(
            store.durable_commits(),
            2,
            "an empty-hit range is still a remove"
        );
    }

    // What this can prove: the counters of §9.3's *policy* (which commit asked for the fsync), and
    // that a forced batch is in the file. It cannot prove that a lazy batch dies — redb promotes a
    // pending non-durable commit when the `Database` drops (`redb5/src/db.rs:2195-2204`), which the
    // second assertion below states out loud instead of hiding. A real power-cut test needs a
    // harness this repo does not have (§18).
    #[test]
    fn a_forced_commit_is_on_disk_and_a_clean_drop_promotes_the_lazy_one() {
        let dir = tmp_dir("sizes-flush-survive");
        {
            let store = open_store(dir.path());
            put(&store, &fs_key("/lazy"), record(7, 1, 0));
            store
                .write_batch(&SizeBatch {
                    upserts: vec![(fs_key("/kept").bytes().to_vec(), record(9, 1, 0))],
                    force_durable: true,
                    ..SizeBatch::default()
                })
                .expect("flush");
            assert_eq!(
                store.durable_commits(),
                1,
                "the forced batch asked for the fsync"
            );
            assert_eq!(store.lazy_commits(), 1, "and `put` alone did not");
        }
        let again = open_store(dir.path());
        assert_eq!(
            read(&again, &[&fs_key("/kept")])[0].map(|r| r.bytes),
            Some(9),
            "the forced commit is on disk"
        );
        assert_eq!(
            read(&again, &[&fs_key("/lazy")])[0].map(|r| r.bytes),
            Some(7),
            "a lazy commit is *also* visible after a clean shutdown: redb's `Database::drop` \
             promotes it, so a reopen is not a crash test (the policy itself is pinned by the \
             counters above and by the worker's timing test in `services::sizes`)"
        );
    }

    #[test]
    fn subtree_removes_delete_a_whole_range_and_count_them() {
        let dir = tmp_dir("sizes-subtree");
        let store = open_store(dir.path());
        for text in ["/a", "/a/b", "/a/b/c", "/a.txt"] {
            put(&store, &fs_key(text), record(1, 1, 0));
        }
        let parent = fs_key("/a");
        let (lo, hi) = parent.subtree_bounds();
        let report = store
            .write_batch(&SizeBatch {
                subtree_removes: vec![(lo, hi)],
                ..SizeBatch::default()
            })
            .expect("range remove");
        assert_eq!(
            report.removed_ranges, 2,
            "/a/b and /a/b/c, not /a, not /a.txt"
        );
        assert_eq!(report.removed_total(), 2);
        assert_eq!(store.stats().expect("stats").rows, 2);
    }

    #[test]
    fn removes_apply_before_upserts_inside_one_batch() {
        let dir = tmp_dir("sizes-order");
        let store = open_store(dir.path());
        put(&store, &fs_key("/a"), record(1, 1, 0));
        // A batch that removes the row and re-adds a newer one in the same commit: the upsert
        // wins (the row was invalidated and re-walked inside the coalescing window).
        let report = store
            .write_batch(&SizeBatch {
                removes: vec![fs_key("/a").bytes().to_vec()],
                upserts: vec![(fs_key("/a").bytes().to_vec(), record(2, 2, 0))],
                ..SizeBatch::default()
            })
            .expect("mixed batch");
        assert_eq!(report.removed_points, 1);
        assert_eq!(report.upserted, 1);
        assert_eq!(read(&store, &[&fs_key("/a")])[0].map(|r| r.bytes), Some(2));
    }

    #[test]
    fn read_subtree_returns_pre_order_rows_including_the_root() {
        let dir = tmp_dir("sizes-scan");
        let store = open_store(dir.path());
        for text in ["/a", "/a/b", "/a/b/c", "/a.txt", "/a/z"] {
            put(&store, &fs_key(text), record(text.len() as u64, 1, 0));
        }
        let names = |rows: Vec<(Vec<u8>, SizeRecord)>| -> Vec<String> {
            rows.into_iter()
                .map(|(k, _)| SizeKey::from_raw(k).decode().expect("decodes").to_string())
                .collect()
        };
        assert_eq!(
            names(read_subtree(&store, &fs_key("/a"), 10)),
            ["/a", "/a/b", "/a/b/c", "/a/z"],
            "pre-order; /a.txt is not under /a"
        );
        assert_eq!(
            names(read_subtree(&store, &fs_key("/a"), 2)),
            ["/a", "/a/b"]
        );
    }

    #[test]
    fn largest_returns_descending_bytes_with_ties_in_pre_order() {
        let dir = tmp_dir("sizes-largest");
        let store = open_store(dir.path());
        // Two 500-byte ties (`/b`, `/b/a` — the tie-break is the key, i.e. pre-order) and one
        // bigger, plus noise below the cut.
        put(&store, &fs_key("/b"), record(500, 1, 0));
        put(&store, &fs_key("/b/a"), record(500, 1, 0));
        put(&store, &fs_key("/c"), record(900, 1, 0));
        put(&store, &fs_key("/d"), record(1, 1, 0));
        // The read seam, not the writer: §12's scan belongs to the published reader handle, and a
        // `SizeStore` method would tempt a caller on the UI thread to open a second read snapshot.
        let reader = store.reader();
        let top = reader.largest(2).expect("largest");
        let values: Vec<u64> = top.iter().map(|(_, r)| r.bytes).collect();
        assert_eq!(values, [900, 500], "descending by bytes");
        assert_eq!(
            SizeKey::from_raw(top[1].0.clone())
                .decode()
                .expect("key")
                .to_string(),
            "/b",
            "the first tie in pre-order wins the slot"
        );
        assert_eq!(reader.largest(0).expect("zero").len(), 0);
        assert_eq!(reader.largest(99).expect("all").len(), 4);
    }

    #[test]
    fn prune_before_deletes_exactly_the_stale_rows() {
        let dir = tmp_dir("sizes-prune");
        let store = open_store(dir.path());
        put(&store, &fs_key("/old"), record(1, 100, 0));
        put(&store, &fs_key("/new"), record(1, 200, 0));
        put(&store, &fs_key("/edge"), record(1, 150, 0));
        assert_eq!(
            store.prune_before(150).expect("prune"),
            1,
            "strictly older only"
        );
        assert_eq!(
            store.prune_before(151).expect("prune"),
            1,
            "/edge aged past 151"
        );
        let rows = read_subtree(&store, &fs_key("/"), 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(store.prune_before(i64::MAX).expect("prune all"), 1);
        assert_eq!(store.stats().expect("stats").rows, 0);
    }

    #[test]
    fn clear_drops_the_table_and_reads_empty_after() {
        let dir = tmp_dir("sizes-clear");
        let store = open_store(dir.path());
        put(&store, &fs_key("/a"), record(1, 1, 0));
        store.clear().expect("clear");
        assert_eq!(store.stats().expect("stats").rows, 0);
        assert_eq!(
            read(&store, &[&fs_key("/a")])[0],
            None,
            "a fresh table after delete_table"
        );
    }

    #[test]
    fn a_second_handle_on_the_same_path_is_busy() {
        let dir = tmp_dir("sizes-busy");
        let first = open_store(dir.path());
        let second = SizeStore::open(&dir.path().join("sizes.redb"), &SizeOpenOpts::default());
        match second {
            Err(SizeStoreError::Busy { .. }) => {}
            Err(other) => panic!("expected Busy, got {other}"),
            Ok(_store) => panic!("the second open should have been refused"),
        }
        assert!(
            first.is_quiescent(),
            "the failed open did not take a handle"
        );
    }

    #[test]
    fn compaction_requires_being_the_last_handle() {
        let dir = tmp_dir("sizes-compact");
        let mut store = open_store(dir.path());
        for ix in 0..200u32 {
            put(
                &store,
                &SizeKey::from_raw(format!("fs:\0/\0fill{ix:03}").into_bytes()),
                record(4000 + u64::from(ix), 1, 0),
            );
        }
        let before = store.stats().expect("before");
        store
            .write_batch(&SizeBatch {
                subtree_removes: vec![("fs:\0/\0fill".into(), "fs:\0/\0fill\x7f".into())],
                ..SizeBatch::default()
            })
            .expect("delete all of it");
        // A published reader defeats the exclusivity proof: skipping is not failing (§7).
        let reader = store.reader();
        assert!(!store.is_quiescent());
        assert!(!store.compact().expect("a skip is not an error"));
        drop(reader);
        assert!(store.is_quiescent());
        // Now the quiescent compaction of §14: live bytes are near zero against a file that grew.
        let ran = store.compact().expect("compaction runs as the last handle");
        let after = store.stats().expect("after");
        assert!(
            ran,
            "200 freed pages of file against an empty table must compact"
        );
        assert!(
            after.file_bytes <= before.file_bytes,
            "compaction cannot grow the file: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn a_garbage_file_is_reported_corrupt_and_survives_untouched() {
        let dir = tmp_dir("sizes-garbage");
        let path = dir.path().join("sizes.redb");
        std::fs::write(&path, b"this is not a redb database, it is a text file").expect("write");
        let e = SizeStore::open(&path, &SizeOpenOpts::default()).map(|_store| ());
        assert!(
            matches!(e, Err(SizeStoreError::Corrupt { .. })),
            "expected Corrupt, got {e:?}"
        );
        // §14: the file is never deleted on our own say-so.
        assert!(path.exists(), "the failed open must leave the file alone");
    }

    #[test]
    fn a_truncated_database_is_not_reported_as_busy() {
        let dir = tmp_dir("sizes-trunc");
        let path = dir.path().join("sizes.redb");
        {
            let store = SizeStore::open(&path, &SizeOpenOpts::default()).expect("open");
            put(&store, &fs_key("/a"), record(1, 1, 0));
            store
                .write_batch(&SizeBatch {
                    removes: vec![fs_key("/a").bytes().to_vec()],
                    ..SizeBatch::default()
                })
                .expect("durable, so the file really has pages");
        }
        let len = std::fs::metadata(&path).expect("meta").len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("reopen")
            .set_len(len / 2)
            .expect("truncate");
        let e = SizeStore::open(&path, &SizeOpenOpts::default()).map(|_store| ());
        // Which stage notices depends on redb's header checks, but a damaged file must never look
        // like a lock (retrying damage is the spinner §14 refuses).
        assert!(
            !matches!(e, Err(SizeStoreError::Busy { .. })),
            "a damaged file must not look like a lock: {e:?}"
        );
    }

    #[test]
    fn a_type_changed_table_is_a_schema_error_at_open() {
        // Write the table's name with the *wrong* value type, the way a future schema bump's
        // leftover would look, and check the open maps it to `Schema` (design §5: memory-only,
        // file left alone, walks are the cost).
        let dir = tmp_dir("sizes-schema");
        let path = dir.path().join("sizes.redb");
        {
            let db = redb::Builder::new()
                .set_cache_size(1024 * 1024)
                .create(&path)
                .expect("create");
            let foreign: TableDefinition<&[u8], u64> = TableDefinition::new("sizes_v1");
            let tx = db.begin_write().expect("write");
            {
                let mut t = tx.open_table(foreign).expect("foreign table");
                t.insert(b"x".as_slice(), &1u64).expect("insert");
            }
            tx.commit().expect("commit");
        }
        let e = SizeStore::open(&path, &SizeOpenOpts::default());
        match e {
            Err(SizeStoreError::Schema { .. }) => {}
            Err(other) => panic!("expected Schema, got {other}"),
            Ok(_store) => panic!("the type-mismatched table must refuse the open"),
        }
        assert!(path.exists(), "the refused file stays");
    }

    #[test]
    fn stats_counts_rows_and_bytes() {
        let dir = tmp_dir("sizes-stats");
        let store = open_store(dir.path());
        put(&store, &fs_key("/a"), record(1, 1, 0));
        put(&store, &fs_key("/b"), record(2, 1, 0));
        let stats = store.stats().expect("stats");
        assert_eq!(stats.rows, 2);
        assert!(stats.approximate_live_bytes > 0);
        assert!(
            stats.file_bytes >= 4096,
            "redb's minimum file is page-sized"
        );
    }
}

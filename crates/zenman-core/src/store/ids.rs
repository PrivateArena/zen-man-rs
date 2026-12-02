//! The identity of a stored row: one generator, one format, no authority.
//!
//! A row the user can reorder, edit or delete has to be *addressed* by something that survives the
//! edit. An index does not: the row under position 3 changes the moment a row above it is removed,
//! which is exactly the defect the Quick Launch card grew in part 1 of
//! `docs/quick-launch-plan.md` (a card holding a stale index wrote its draft into whichever row had
//! slid into that slot). Custom actions learned this earlier — Go keyed them by a 16-hex id
//! (`api/actions.go:18-22`), and the port kept that key. Quick Launch rows have no Go shape to
//! inherit, so they take the same key rather than inventing a second scheme: one generator for
//! every stored row that needs an identity (see [`crate::store::config::QuickLaunch::id`]).
//!
//! The format is Go's: 16 lowercase hex characters. The producer is not — see [`generate_id`].

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A new stored-row id: 16 hex characters, the shape Go's `crypto/rand` id had
/// (`api/actions.go:18-22`).
///
/// The port has no RNG in its dependency graph, and adding one for a *menu key* is not worth the
/// supply-chain surface; ids are never a secret and never an authority (a wrong id is a
/// `NotFound`). This is a splitmix64 over the clock, the pid and a monotonic counter — distinct
/// across threads and processes without coordination, which is the only property the caller needs.
///
/// The one property it does *not* have is unpredictability, and nothing may want it: an id keys a
/// row in the user's own settings file, it does not authorise anything. A caller that mints an id
/// for a row it is about to write (see [`crate::session::Session::add_quick_launch`]) is the
/// intended use; a caller that treats a leaked id as a compromise has misread it.
#[must_use]
pub fn generate_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(0));
    let mut x = nanos
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (u64::from(std::process::id()) << 32);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let mut out = String::with_capacity(16);
    let _ = write!(out, "{x:016x}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_sixteen_lowercase_hex_characters_like_go_s() {
        let id = generate_id();
        assert_eq!(id.len(), 16, "Go's `uuid.New().String()[:16]` width: {id}");
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "hex, lowercase, no punctuation: {id}"
        );
    }

    #[test]
    fn a_hundred_thousand_ids_never_repeat() {
        // The property the callers actually rely on: distinct within one process, across threads,
        // without coordination. The counter is the guarantee; the clock and pid only separate
        // *processes*.
        let ids: std::collections::HashSet<String> = (0..100_000).map(|_| generate_id()).collect();
        assert_eq!(ids.len(), 100_000, "every id in one process is distinct");
    }
}

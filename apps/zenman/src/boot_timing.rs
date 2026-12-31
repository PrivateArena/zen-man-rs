//! Opt-in boot timing.
//!
//! The default boot log says what the binary chose, but not how long each choice took. This module
//! adds only a monotonic clock and one `println!` per mark, and it stays silent unless `--boot-timing`
//! or `ZENMAN_BOOT_TIMING` asks for it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static ENABLED: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

/// Turn boot timing on or off. The clock starts here, as close to `main` as the caller can get.
pub(crate) fn init(on: bool) {
    if on {
        START.get_or_init(Instant::now);
    }
    ENABLED.store(on, Ordering::Relaxed);
}

/// Print the elapsed time since [`init`], when timing is enabled.
pub(crate) fn mark(label: &str) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let ms = START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1_000.0;
    println!("boot time: {ms:.1} ms {label}");
}

//! Step 2 of `.scratch/PLAN_file-picker.md`: painting a **user-supplied** icon.
//!
//! Three things are proven here and nowhere else:
//!
//! * a stored name in the user cache wins over the built-in match and the role fallback
//!   ([`icons::glyph_for_action`]);
//! * a name the cache cannot draw — never installed, or primed and missed — still falls back by
//!   role, so the migrated-Go-emoji behaviour `icons.rs` asserts stays true through the `Glyph`
//!   detour;
//! * **priming reads the engine once per name, ever** — asserted honestly, by moving the file on
//!   disk between two `prime` calls and asking the cache whether it noticed. A second read would
//!   answer differently; this is the guard that keeps a per-frame caller off the disk.
//!
//! The IO here is the *test's* (rule 7): the fixture installs through `Session::install_icon`,
//! the sanctioned engine seam, and deletes through `std::fs` to stage the "file went away" case.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use zenman_core::store::config::CustomAction;
use zenman_ui::icons::{self, Glyph};

/// The fixture directory `common::session(tag)` opens over — spelled the same way `common` does,
/// so the test can pre-clean it (a warm `target/tmp` would otherwise hand `install_icon` a
/// collision and the asserted name would be `picked-src-2.svg`).
fn session_dir(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("zenman-ui-fixtures")
        .join(format!("zenman-ui-test-{tag}"))
}

fn action(icon: &str, role: &str) -> CustomAction {
    CustomAction {
        name: "Step 2".into(),
        icon: icon.into(),
        role: role.into(),
        ..Default::default()
    }
}

#[test]
fn a_remembered_user_icon_wins_over_the_builtin_and_the_fallback() {
    // A name that is *not* a registry name, so the only thing that can answer for it is the cache.
    let name = "step2-remembered.svg";
    icons::remember(
        name,
        Arc::from(
            br#"<svg xmlns="http://www.w3.org/2000/svg"><path fill="currentColor"/></svg>"#
                .to_vec(),
        ),
    );
    let glyph = icons::glyph_for_action(&action(name, "dirs"));
    assert_eq!(glyph, Glyph::User(name.to_string()));
    assert_eq!(glyph.label(), name, "the a11y name is the stored name");
    assert!(!glyph.is_builtin());
}

#[test]
fn an_unknown_user_name_still_falls_back_by_role() {
    // Never remembered, never primed: there are no bytes, so a `User` glyph would paint a hole.
    let glyph = icons::glyph_for_action(&action("step2-never-there.svg", "dirs"));
    assert_eq!(glyph, Glyph::Builtin("folder"), "the role says folders");
    // And the migrated-Go emoji keeps its old answer through the `Glyph` detour.
    assert_eq!(
        icons::glyph_for_action(&action("⚡", "")),
        Glyph::Builtin("file")
    );
}

#[test]
fn the_picker_list_still_resolves_every_entry_to_its_own_glyph() {
    // The built-in grid is untouched by step 2: every `ACTION_ICONS` name must still win over
    // the fallback *as a built-in*, and must still be in the compiled-in set.
    for name in icons::ACTION_ICONS {
        assert!(
            icons::set().contains(name),
            "ACTION_ICONS offers `{name}`, which cannot be drawn"
        );
        assert_eq!(
            icons::glyph_for_action(&action(name, "files")),
            Glyph::Builtin(name),
            "`{name}` must resolve as a built-in, not fall back"
        );
    }
}

#[test]
fn priming_reaches_the_engine_once_per_name_ever() {
    let tag = "user-icons-prime";
    common::remove_tree(&session_dir(tag));
    let session = common::session(tag);

    // Install through the engine's own door: the name that comes back is the name the config
    // would hold, extension and all.
    let picked = session_dir(tag).join("picked-src.svg");
    std::fs::write(
        &picked,
        br#"<svg xmlns="http://www.w3.org/2000/svg"><path fill="currentColor"/></svg>"#,
    )
    .expect("the picked file is writable");
    let name = session.install_icon(&picked).expect("a small SVG installs");
    assert_eq!(
        name, "picked-src.svg",
        "the stored name carries its extension"
    );

    // First prime: the cache was empty, so the engine is asked, and the bytes arrive.
    icons::prime(&session, &name);
    assert!(icons::is_user_icon(&name), "a stored icon primes");

    // Delete the stored file and prime again. A second read would miss now, and the *observable*
    // fact under test is that the cache does not notice the deletion: the entry stands, so the
    // second `prime` never reached the filesystem.
    std::fs::remove_file(session.paths().icons_dir().join(&name))
        .expect("the stored icon is removable");
    icons::prime(&session, &name);
    assert!(
        icons::is_user_icon(&name),
        "the second prime re-read the engine (a miss would have replaced the cached glyph)"
    );

    // The other half: a name that is *not* there primes to a miss marker, and the marker holds —
    // even after the file appears, a second prime must not read again, which is what stops a
    // missing icon costing a stat every frame.
    let ghost = "step2-ghost.png";
    icons::prime(&session, ghost);
    assert!(
        !icons::is_user_icon(ghost),
        "a missing icon is not drawable"
    );
    std::fs::write(session.paths().icons_dir().join(ghost), b"\x89PNG fake").expect("writable");
    icons::prime(&session, ghost);
    assert!(
        !icons::is_user_icon(ghost),
        "the miss marker was replaced — the name was read a second time"
    );
}

//! Step 1 of `.scratch/PLAN_file-picker.md`: the user-icon store (`services::icons`).
//!
//! The properties the plan promises: the format is decided by the bytes and never by the picked
//! name, the stored name is sanitised and collision-suffixed, the copy is atomic, the size cap is
//! enforced on both sides of the store, and a name can never walk out of the icons directory on the
//! read path. Every tree is a `scratch::Scratch` (removed on drop, reaped if the run dies), named
//! `zenman-icons-<case>` per `scratch.rs`.

use std::fs;
use std::path::Path;

use zenman_core::error::{CoreError, PathReject};
use zenman_core::services::icons;

// Scratch naming, recursive delete and stale-tree reaping: the shared test-support module.
#[path = "../src/scratch.rs"]
mod scratch;

/// A fresh tree named `zenman-icons-<case>-<pid>-<seq>`.
fn scratch(tag: &str) -> scratch::Scratch {
    scratch::Scratch::new(&format!("icons-{tag}"))
}

/// The eight-byte PNG signature; the store sniffs it and nothing else about "being a PNG".
const PNG_HEAD: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn png_bytes() -> Vec<u8> {
    let mut v = PNG_HEAD.to_vec();
    v.extend_from_slice(b"the rest is not a valid chunk, and the store does not care");
    v
}

const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="16" height="16"/></svg>"#;

/// Write a picked file into `dir` and return its path.
fn pick(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).expect("the picked file is written");
    path
}

#[test]
fn an_svg_is_stored_under_its_svg_name() {
    let root = scratch("install-svg");
    let icons = root.join("icons");
    let src = pick(&root, "logo.svg", SVG.as_bytes());
    let name = icons::install(&src, &icons).expect("an SVG is accepted");
    assert_eq!(name, "logo.svg");
    assert_eq!(
        fs::read(icons.join("logo.svg")).expect("stored"),
        SVG.as_bytes()
    );
    // The write left no `.tmp` survivor behind.
    assert!(!icons.join("logo.svg.tmp").exists());
}

#[test]
fn a_png_is_stored_under_its_png_name() {
    let root = scratch("install-png");
    let icons = root.join("icons");
    let src = pick(&root, "photo.png", &png_bytes());
    let name = icons::install(&src, &icons).expect("a PNG is accepted");
    assert_eq!(name, "photo.png");
    assert_eq!(
        fs::read(icons.join("photo.png")).expect("stored"),
        png_bytes()
    );
}

#[test]
fn an_oversized_file_is_refused_before_it_is_copied() {
    let root = scratch("oversize");
    let icons = root.join("icons");
    // 300 KiB of PNG-headed bytes: past `ICON_MAX_BYTES`, and the head is valid, so only the size
    // check may answer.
    let mut big = png_bytes();
    big.resize(300 * 1024, b'0');
    assert!(big.len() > icons::ICON_MAX_BYTES);
    let src = pick(&root, "big.png", &big);
    let err = icons::install(&src, &icons).expect_err("300 KiB is not an icon");
    assert!(
        matches!(
            &err,
            CoreError::CapacityExceeded { what, limit }
                if *what == "icon bytes" && *limit == icons::ICON_MAX_BYTES
        ),
        "{err}"
    );
    assert!(
        !icons.join("big.png").exists(),
        "a refused icon must not land in the store"
    );
}

#[test]
fn a_file_that_is_neither_png_nor_svg_is_refused() {
    let root = scratch("bad-format");
    let icons = root.join("icons");
    let src = pick(&root, "notes.txt", b"not an image, only prose");
    let err = icons::install(&src, &icons).expect_err("prose is not an icon");
    assert!(
        matches!(&err, CoreError::Unsupported { what } if *what == "icon format"),
        "{err}"
    );
    // A PNG *header* under an .svg name is still a sniffed PNG — but an all-text `.svg` claiming
    // to be a document (`<svg` absent) is refused like any other text.
    let almost = pick(
        &root,
        "fake.svg",
        b"<?processing instruction, not a prolog?>",
    );
    assert!(matches!(
        icons::install(&almost, &icons),
        Err(CoreError::Unsupported { .. })
    ));
}

#[test]
fn the_sniff_wins_over_the_picked_extension() {
    let root = scratch("sniff-wins");
    let icons = root.join("icons");
    // A PNG lying about being an SVG …
    let liar = pick(&root, "lie.svg", &png_bytes());
    let name = icons::install(&liar, &icons).expect("the bytes decide");
    assert_eq!(name, "lie.png", "the stored extension is the sniffed one");
    // … and an SVG lying about being a PNG.
    let reverse = pick(&root, "trick.png", SVG.as_bytes());
    let name = icons::install(&reverse, &icons).expect("the bytes decide again");
    assert_eq!(name, "trick.svg");
    assert!(!icons.join("lie.svg").exists());
    assert!(!icons.join("trick.png").exists());
}

#[test]
fn an_svg_prolog_or_a_bom_before_it_is_accepted_as_svg() {
    let root = scratch("svg-prolog");
    let icons = root.join("icons");
    let body = b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
    let src = pick(&root, "prolog.svg", body);
    assert_eq!(
        icons::install(&src, &icons)
            .expect("a prolog is an SVG (the name lies not: .svg wins by agreement, not by claim)"),
        "prolog.svg"
    );
    let mut bommed = vec![0xEF, 0xBB, 0xBF];
    bommed.extend_from_slice(b"  \n  ");
    bommed.extend_from_slice(SVG.as_bytes());
    let src = pick(&root, "bommed", &bommed);
    assert_eq!(
        icons::install(&src, &icons).expect("a BOM and whitespace precede an SVG"),
        "bommed.svg",
        "the extension is added when the pick had none"
    );
}

#[test]
fn a_taken_name_gains_a_suffix() {
    let root = scratch("collision");
    let icons = root.join("icons");
    let first = pick(&root, "icon.svg", SVG.as_bytes());
    assert_eq!(icons::install(&first, &icons).expect("first"), "icon.svg");
    // Two more picks of the same basename (the picker has no memory of the store).
    fs::remove_file(&first).expect("the pick is gone");
    let second = pick(&root, "icon.svg", SVG.as_bytes());
    assert_eq!(
        icons::install(&second, &icons).expect("second"),
        "icon-2.svg"
    );
    fs::remove_file(&second).expect("the pick is gone");
    let third = pick(&root, "icon.svg", b"<svg/>");
    assert_eq!(icons::install(&third, &icons).expect("third"), "icon-3.svg");
}

#[test]
fn read_returns_what_was_installed() {
    let root = scratch("roundtrip");
    let icons = root.join("icons");
    let src = pick(&root, "round.png", &png_bytes());
    let name = icons::install(&src, &icons).expect("installed");
    let bytes: std::sync::Arc<[u8]> = icons::read(&icons, &name).expect("read back");
    assert_eq!(&*bytes, png_bytes().as_slice());
}

#[test]
fn read_refuses_names_that_are_not_plain_components() {
    let root = scratch("read-traversal");
    let icons = root.join("icons");
    fs::create_dir_all(&icons).expect("the store exists");
    // The classic escapes, plus a glob: none may reach the filesystem, so none may report a miss
    // either — they fail as `InvalidPath` before any `stat`.
    for name in [
        "../outside.svg",
        "/etc/passwd",
        ".",
        "..",
        "a*b.svg",
        "sub/dir.svg",
    ] {
        let err = icons::read(&icons, name).expect_err("the name is refused");
        assert!(
            matches!(&err, CoreError::InvalidPath { reason, .. }
                if !matches!(reason, PathReject::NoHome)),
            "{name} was not an InvalidPath: {err}"
        );
    }
}

#[test]
fn read_of_a_missing_icon_is_not_found() {
    let root = scratch("read-missing");
    let icons = root.join("icons");
    fs::create_dir_all(&icons).expect("the store exists");
    let err = icons::read(&icons, "nope.svg").expect_err("nothing was installed");
    assert!(matches!(&err, CoreError::NotFound { .. }), "{err}");
}

#[test]
fn installing_a_file_that_already_lives_in_the_store_does_not_copy_it() {
    let root = scratch("self-install");
    let icons = root.join("icons");
    let src = pick(&root, "seed.svg", SVG.as_bytes());
    let name = icons::install(&src, &icons).expect("first install");
    assert_eq!(name, "seed.svg");
    // Re-picking the *stored* file must return the same name and leave the bytes (and the file's
    // inode — nothing was rewritten) alone, not produce `seed-2.svg`.
    let stored = icons.join("seed.svg");
    let before = fs::metadata(&stored).expect("stored");
    let again = icons::install(&stored, &icons).expect("re-install");
    assert_eq!(again, "seed.svg");
    assert!(!icons.join("seed-2.svg").exists(), "no self-copy happened");
    let after = fs::metadata(&stored).expect("still stored");
    assert_eq!(before.len(), after.len());
    assert_eq!(fs::read(&stored).expect("read"), SVG.as_bytes());
}

#[test]
fn a_basename_the_validator_refuses_is_refused_not_invented() {
    let root = scratch("bad-name");
    let icons = root.join("icons");
    // Valid PNG bytes, so the sniff passes and the *name* is what fails: a glob basename is never a
    // legal destination (plan F19), and the store must not paper over it with a generated name.
    let glob = pick(&root, "bad*.png", &png_bytes());
    let err = icons::install(&glob, &icons).expect_err("a glob name is refused");
    assert!(
        matches!(
            &err,
            CoreError::InvalidPath {
                reason: PathReject::Wildcard,
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn a_dotfile_pick_keeps_its_hidden_stem_and_gains_the_sniffed_extension() {
    // `file_stem(".hidden.svg")` is `.hidden`: the leading dot is part of the name, not an
    // extension — hidden-ness survives the store, the claimed extension does not.
    let root = scratch("dotfile");
    let icons = root.join("icons");
    let src = pick(&root, ".hidden.svg", &png_bytes());
    let name = icons::install(&src, &icons).expect("a dotfile name is a name");
    assert_eq!(name, ".hidden.png", "hidden-ness stays, the lie does not");
}

#[test]
fn icons_dir_sits_next_to_the_config_file() {
    // The portable-layout promise: the icons directory is derived from `config.json`'s parent, so
    // moving the layout moves the icons with it.
    let paths = zenman_core::SessionPaths::new(
        "/layout/config.json",
        "/layout/action.log",
        None,
        "/layout/probe",
    );
    assert_eq!(paths.icons_dir(), std::path::PathBuf::from("/layout/icons"));
}

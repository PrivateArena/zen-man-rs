//! The SVG icon registry (plan §5.7 `icons.rs` row).
//!
//! The bytes are the repository's own `assets/icons/*.svg` — authored for this project, MIT OR
//! Apache-2.0, recorded in `ATTRIBUTION.md` in the same commit as the files (house rule 3). They
//! reach egui through [`craft_ui::icons::SvgIconSet`], which rewrites `currentColor`/`stroke-width`
//! at load time; `apps/zenman` installs `egui_extras`' SVG loader before the first frame (it has
//! since step 1).
//!
//! Alongside the compiled-in set lives the **user-icon cache**: bytes the engine installed from a
//! user pick (`.scratch/PLAN_file-picker.md` step 2), keyed by the stored name `Session::install_icon`
//! returns and painted through the same entry point, [`paint_glyph`]. This crate still opens no file:
//! the bytes arrive via [`zenman_core::session::Session::read_icon`] in [`prime`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use egui::{Color32, Image, ImageSource, Rect, Ui, Vec2, load::Bytes};

use zenman_core::entry::FileEntry;
use zenman_core::services::actions::{Role, roles};
use zenman_core::store::config::{CustomAction, QuickLaunch};

/// Every shipped icon, name → bytes. The names are the plan row's registry; a test asserts every
/// name used anywhere in code exists in the set (`set().contains`).
static ICONS: &[(&str, &[u8])] = &[
    (
        "archive",
        include_bytes!("../../../assets/icons/archive.svg"),
    ),
    (
        "arrow-up",
        include_bytes!("../../../assets/icons/arrow-up.svg"),
    ),
    ("audio", include_bytes!("../../../assets/icons/audio.svg")),
    (
        "chevron-down",
        include_bytes!("../../../assets/icons/chevron-down.svg"),
    ),
    (
        "chevron-left",
        include_bytes!("../../../assets/icons/chevron-left.svg"),
    ),
    (
        "chevron-right",
        include_bytes!("../../../assets/icons/chevron-right.svg"),
    ),
    (
        "chevron-up",
        include_bytes!("../../../assets/icons/chevron-up.svg"),
    ),
    ("close", include_bytes!("../../../assets/icons/close.svg")),
    ("code", include_bytes!("../../../assets/icons/code.svg")),
    ("copy", include_bytes!("../../../assets/icons/copy.svg")),
    ("cut", include_bytes!("../../../assets/icons/cut.svg")),
    (
        "database",
        include_bytes!("../../../assets/icons/database.svg"),
    ),
    ("disk", include_bytes!("../../../assets/icons/disk.svg")),
    (
        "document",
        include_bytes!("../../../assets/icons/file-text.svg"),
    ),
    ("drive", include_bytes!("../../../assets/icons/drive.svg")),
    ("edit", include_bytes!("../../../assets/icons/pencil.svg")),
    ("eject", include_bytes!("../../../assets/icons/eject.svg")),
    (
        "external-link",
        include_bytes!("../../../assets/icons/external-link.svg"),
    ),
    ("file", include_bytes!("../../../assets/icons/file.svg")),
    ("folder", include_bytes!("../../../assets/icons/folder.svg")),
    (
        "folder-open",
        include_bytes!("../../../assets/icons/folder-open.svg"),
    ),
    ("font", include_bytes!("../../../assets/icons/font.svg")),
    ("grid", include_bytes!("../../../assets/icons/grid.svg")),
    ("grip", include_bytes!("../../../assets/icons/grip.svg")),
    (
        "history",
        include_bytes!("../../../assets/icons/history.svg"),
    ),
    ("home", include_bytes!("../../../assets/icons/home.svg")),
    ("image", include_bytes!("../../../assets/icons/image.svg")),
    ("info", include_bytes!("../../../assets/icons/info.svg")),
    ("link", include_bytes!("../../../assets/icons/link.svg")),
    ("list", include_bytes!("../../../assets/icons/list.svg")),
    ("menu", include_bytes!("../../../assets/icons/menu.svg")),
    ("paste", include_bytes!("../../../assets/icons/paste.svg")),
    ("plus", include_bytes!("../../../assets/icons/plus.svg")),
    ("quad", include_bytes!("../../../assets/icons/quad.svg")),
    (
        "refresh",
        include_bytes!("../../../assets/icons/refresh.svg"),
    ),
    ("search", include_bytes!("../../../assets/icons/search.svg")),
    (
        "select-all",
        include_bytes!("../../../assets/icons/select-all.svg"),
    ),
    (
        "select-none",
        include_bytes!("../../../assets/icons/select-none.svg"),
    ),
    (
        "settings",
        include_bytes!("../../../assets/icons/settings.svg"),
    ),
    ("split", include_bytes!("../../../assets/icons/split.svg")),
    ("star", include_bytes!("../../../assets/icons/star.svg")),
    (
        "terminal",
        include_bytes!("../../../assets/icons/terminal.svg"),
    ),
    ("trash", include_bytes!("../../../assets/icons/trash.svg")),
    ("tree", include_bytes!("../../../assets/icons/tree.svg")),
    (
        "workspace",
        include_bytes!("../../../assets/icons/workspace.svg"),
    ),
    ("video", include_bytes!("../../../assets/icons/video.svg")),
];

/// Extension → glyph, the plan row's `ICON_BY_EXT`. Lower-case extension, no dot. The fallback for
/// an unknown extension is `"file"`; step 8's `entry_row` is the consumer, and the row tests live
/// there — this table is the single source.
pub const ICON_BY_EXT: &[(&str, &str)] = &[
    ("rs", "code"),
    ("py", "code"),
    ("js", "code"),
    ("ts", "code"),
    ("go", "code"),
    ("c", "code"),
    ("h", "code"),
    ("cpp", "code"),
    ("sh", "terminal"),
    ("bash", "terminal"),
    ("json", "code"),
    ("toml", "code"),
    ("ron", "code"),
    ("yaml", "code"),
    ("yml", "code"),
    ("md", "document"),
    ("txt", "document"),
    ("log", "document"),
    ("pdf", "document"),
    ("png", "image"),
    ("jpg", "image"),
    ("jpeg", "image"),
    ("gif", "image"),
    ("webp", "image"),
    ("svg", "image"),
    ("mp3", "audio"),
    ("flac", "audio"),
    ("wav", "audio"),
    ("ogg", "audio"),
    ("mp4", "video"),
    ("mkv", "video"),
    ("webm", "video"),
    ("zip", "archive"),
    ("7z", "archive"),
    ("rar", "archive"),
    ("tar", "archive"),
    ("gz", "archive"),
    ("xz", "archive"),
    ("ttf", "font"),
    ("otf", "font"),
    ("woff", "font"),
    ("woff2", "font"),
    ("db", "database"),
    ("sqlite", "database"),
];

/// The process-wide icon set (an immutable `Craft` catalog kept in a `OnceLock`, per
/// `craft_ui::icons`' own instructions).
#[must_use]
pub fn set() -> &'static craft_ui::icons::SvgIconSet {
    static SET: OnceLock<SvgIconSetHolder> = OnceLock::new();
    &SET.get_or_init(|| {
        SvgIconSetHolder(craft_ui::icons::SvgIconSet::new(
            ICONS,
            craft_ui::icons::SvgStyle {
                current_color: "#ffffff",
                stroke_width: Some("1.75"),
            },
            "bytes://zenman-icons/",
            "file",
        ))
    })
    .0
}

/// Newtype so the `OnceLock` can hold the set without leaking the constructor.
struct SvgIconSetHolder(craft_ui::icons::SvgIconSet);

/// The icon as an `egui::Image` with the set's shared bytes (no re-decode, `SvgIconSet::source`).
#[must_use = "an `Image` draws nothing until it is added to a `Ui`"]
pub fn image(name: &str, size: f32, tint: Color32) -> Image<'static> {
    let source: ImageSource<'static> = set().source(name);
    Image::new(source)
        .max_size(Vec2::splat(size))
        .tint(tint)
        .show_loading_spinner(false)
}

/// Paint an icon centred in `rect`, tinted `tint` — **paint-only** (plan §9.2 step 8: `ui.put`
/// allocates a rect, and the last-allocated overlapping rect wins hover/click in this egui fork,
/// so decoration over a row's interaction rect would steal its clicks). Interactivity comes from
/// the caller's own `ui.interact`/button, never from this call.
pub fn paint(ui: &mut Ui, rect: Rect, name: &str, size: f32, tint: Color32) {
    paint_source(ui, rect, set().source(name), size, tint);
}

/// The centring and the `Image` build every painted glyph shares.
fn paint_source(ui: &mut Ui, rect: Rect, source: ImageSource<'static>, size: f32, tint: Color32) {
    let side = size.min(rect.width()).min(rect.height());
    let centred = Rect::from_center_size(rect.center(), Vec2::splat(side));
    Image::new(source)
        .max_size(Vec2::splat(side))
        .tint(tint)
        .show_loading_spinner(false)
        .paint_at(ui, centred);
}

// --------------------------------------------------------------------------------------- user icons

/// The URI prefix of the user-icon cache. It **must** differ from the built-in set's
/// `bytes://zenman-icons/`: egui caches a texture per URI, and [`craft_ui::icons::SvgIconSet`] asks
/// for a prefix unique per set — a shared prefix would let a stored glyph collide with a built-in
/// URI and paint the wrong bytes out of the wrong cache.
const USER_URI_PREFIX: &str = "bytes://zenman-user-icons/";

/// The `currentColor` stand-in written into user SVGs — the same white
/// [`craft_ui::icons::SvgIconSet::new`] writes into the embedded set, because egui's tint
/// *multiplies* the rendered pixels and a black glyph stays black under any theme colour.
const USER_SVG_FILL: &str = "#ffffff";

/// One cache slot: `Some` is a drawable source, `None` is the **miss marker** — “the engine was
/// asked and had nothing” — which is what keeps a missing or deleted icon from costing a read
/// every frame.
type UserSlot = Option<ImageSource<'static>>;

/// The process-wide user-icon cache, keyed by the **stored name**
/// [`Session::install_icon`](zenman_core::session::Session::install_icon) returns. A stored name
/// already carries its extension (`logo.svg`, collision-suffixed `logo-2.png`) and is never
/// reused, so the key doubles as the URI's tail and as the extension the egui loaders pick by.
static USER_ICONS: OnceLock<Mutex<HashMap<String, UserSlot>>> = OnceLock::new();

/// Lock the cache; a poisoned map is adopted, because the worst it can hold is one half-written
/// slot and the worst outcome of reading a poisoned map is one glyph missing — the same reasoning
/// (and the same shape) as `zenman-core`'s private `lock`.
fn user_lock() -> std::sync::MutexGuard<'static, HashMap<String, UserSlot>> {
    USER_ICONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The cache entry for one stored name: URI built once, bytes shared, and — for an SVG —
/// `currentColor` rewritten to white so the caller's tint can do its multiplication. The
/// substitution is a plain `replace` on at most
/// [`ICON_MAX_BYTES`](zenman_core::services::icons::ICON_MAX_BYTES) bytes and it runs once per
/// icon here, never per frame in [`paint_glyph`].
fn prepare(name: &str, bytes: Arc<[u8]>) -> ImageSource<'static> {
    let bytes = if name.ends_with(".svg") {
        let svg = String::from_utf8_lossy(&bytes).replace("currentColor", USER_SVG_FILL);
        Arc::from(svg.into_bytes().into_boxed_slice())
    } else {
        bytes
    };
    ImageSource::Bytes {
        uri: format!("{USER_URI_PREFIX}{name}").into(),
        bytes: Bytes::Shared(bytes),
    }
}

/// Put one stored icon's bytes in the cache under its stored `name`.
///
/// Step 4 calls this the moment a `Browse…` pick has been installed, so the editor's preview
/// paints the new glyph without waiting for a frame of [`prime`]; tests call it to stand a primed
/// cache up without a session.
pub fn remember(name: &str, bytes: Arc<[u8]>) {
    let source = prepare(name, bytes);
    user_lock().insert(name.to_owned(), Some(source));
}

/// Read one stored icon into the cache — **once per name, ever**. The cache is the guard: a name
/// that has been asked for before, drawable or missed, returns without touching the engine, so a
/// per-frame caller costs a lock and a hash lookup at worst and a disk read never.
///
/// The read is the engine's ([`Session::read_icon`](zenman_core::session::Session::read_icon)):
/// this crate neither opens files nor builds paths, and a name the engine refuses — invalid, past
/// the cap, not there — is remembered as a miss for the life of the process.
pub fn prime(session: &zenman_core::session::Session, name: &str) {
    if user_lock().contains_key(name) {
        return;
    }
    let slot = session
        .read_icon(name)
        .ok()
        .map(|bytes| prepare(name, bytes));
    // `or_insert`, not `insert`: a racing priming of the same name (two panes' worth of painters
    // is fictional today, cheap to keep fictional tomorrow) must not overwrite a drawable entry
    // with a late-arriving miss.
    user_lock().entry(name.to_owned()).or_insert(slot);
}

/// `true` when `name` is a **cached, drawable** user icon. A miss marker answers `false` — the
/// question is “can this be painted”, not “was it ever asked about”.
#[must_use]
pub fn is_user_icon(name: &str) -> bool {
    user_lock().get(name).is_some_and(Option::is_some)
}

/// The cached source for one stored name; `None` for a miss marker or a never-seen name.
fn user_source(name: &str) -> Option<ImageSource<'static>> {
    user_lock().get(name).cloned().flatten()
}

/// The icon one row will draw: a name in the compiled-in registry, or the stored name of a user
/// icon whose bytes are in the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Glyph {
    /// A name in [`KNOWN_ICONS`], drawn through [`set`].
    Builtin(&'static str),
    /// The stored name of a user icon, extension included (`logo.svg`). [`glyph_for_action`] only
    /// ever hands one out for a name whose bytes are cached, so it can always be painted.
    User(String),
}

impl Glyph {
    /// The name to *say* — the a11y label, tooltip text, anywhere a plain `&str` is wanted where
    /// the bytes themselves would be wrong. A user glyph reads as its stored name, extension and
    /// all: it is the string the config holds and the user recognises.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Builtin(name) => name,
            Self::User(name) => name,
        }
    }

    /// `true` for [`Self::Builtin`]. The editor needs the answer to keep a user pick from
    /// lighting up a built-in grid cell that merely shares the stem.
    #[must_use]
    pub fn is_builtin(&self) -> bool {
        matches!(self, Self::Builtin(_))
    }
}

impl From<&'static str> for Glyph {
    fn from(name: &'static str) -> Self {
        Self::Builtin(name)
    }
}

/// [`icon_for_action`] as a [`Glyph`]: a stored user icon whose bytes are in the cache wins, then
/// the registry name, then the role-derived stand-in.
///
/// A name that was never installed — or that priming could not read — cannot win, because there
/// would be nothing to paint; that is what keeps a migrated Go emoji (and every other non-name)
/// falling through to its role glyph instead of painting a hole.
#[must_use]
pub fn glyph_for_action(action: &CustomAction) -> Glyph {
    let wanted = action.icon.trim();
    if is_user_icon(wanted) {
        return Glyph::User(wanted.to_owned());
    }
    Glyph::Builtin(icon_for_action(action))
}

/// [`glyph_for_action`]'s sibling for a Quick Launch row: the user's stored icon when its bytes are
/// in the cache, and the terminal otherwise.
///
/// The fallback is fixed rather than read from the row, the way an action's is: a Quick Launch entry
/// is a program to run, so there is no context to infer a kind from — `docs/quick-launch-plan.md` §3
/// draws every row without a stored glyph as a terminal, and the editor's live preview calls this
/// same helper so what it shows is what the drawer will show.
#[must_use]
pub fn glyph_for_quick_launch(entry: &QuickLaunch) -> Glyph {
    let wanted = entry.icon.trim();
    if is_user_icon(wanted) {
        return Glyph::User(wanted.to_owned());
    }
    Glyph::Builtin("terminal")
}

/// Paint a [`Glyph`] centred in `rect` — [`paint`]'s contract for the whole icon world, built-in
/// and user alike: **paint-only**, interaction belongs to the caller's own `ui.interact`/button.
/// A [`Glyph::User`] whose bytes are not (or no longer) cached paints the `"file"` stand-in,
/// which is the same answer [`icon_for_action`] would have given for a name with no bytes.
pub fn paint_glyph(ui: &mut Ui, rect: Rect, glyph: &Glyph, size: f32, tint: Color32) {
    let source = match glyph {
        Glyph::Builtin(name) => set().source(name),
        Glyph::User(name) => user_source(name).unwrap_or_else(|| set().source("file")),
    };
    paint_source(ui, rect, source, size, tint);
}

/// The glyph for one directory row (plan row: this **replaces the `📁/📄/🔗` emoji scheme**).
///
/// Symlinks win over their target's kind: Go's row showed the link glyph because its `is_dir` is
/// the lstat answer, and the port keeps the row identical while `open` follows (plan §6.2 row 2).
#[must_use]
pub fn icon_for(entry: &FileEntry) -> &'static str {
    if entry.is_symlink {
        return "link";
    }
    if entry.is_dir {
        return "folder";
    }
    let ext = entry
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    ICON_BY_EXT
        .iter()
        .find(|(needle, _)| *needle == ext.as_str())
        .map_or("file", |(_, icon)| *icon)
}

/// Every name this crate and the binary may pass to [`image`]/[`paint`]; the test below asserts
/// each is in the set (plan §5.7 `icons.rs` "Done when").
pub const KNOWN_ICONS: &[&str] = &[
    "archive",
    "arrow-up",
    "audio",
    "chevron-down",
    "chevron-left",
    "chevron-right",
    "chevron-up",
    "close",
    "code",
    "copy",
    "cut",
    "database",
    "disk",
    "document",
    "drive",
    "edit",
    "eject",
    "external-link",
    "file",
    "folder",
    "folder-open",
    "font",
    "grid",
    "grip",
    "history",
    "home",
    "image",
    "info",
    "link",
    "list",
    "menu",
    "paste",
    "plus",
    "quad",
    "refresh",
    "search",
    "select-all",
    "select-none",
    "settings",
    "split",
    "star",
    "terminal",
    "trash",
    "tree",
    "video",
    "workspace",
];

/// The image files an `Icon` `Browse…` will take — the formats
/// [`zenman_core::services::icons::install`] sniffs, spelled once because both cards that offer a
/// stored icon (the action editor and the Quick Launch editor) open the shell's picker with it, and
/// the snapshot scene that draws one of those cards names it too.
pub const ICON_EXTS: &[&str] = &["svg", "png"];

/// The names the custom-action editor offers as an icon picker.
///
/// A curated subset of [`KNOWN_ICONS`], in the order a reader looks for a thing in: the whole set is
/// chrome (`chevron-*`, `close`, `menu`, `quad`) and picking one of those for an action would draw a
/// caret where a program was meant to be. Every name here is asserted to be a real asset — they are
/// registry names, so `document` and not the `file-text.svg` file it is drawn from.
pub const ACTION_ICONS: &[&str] = &[
    "file",
    "document",
    "folder",
    "folder-open",
    "archive",
    "terminal",
    "code",
    "edit",
    "copy",
    "paste",
    "cut",
    "trash",
    "external-link",
    "link",
    "star",
    "home",
    "search",
    "settings",
    "history",
    "image",
    "video",
    "audio",
    "database",
    "disk",
    "drive",
    "eject",
    "tree",
    "list",
    "grid",
    "select-all",
    "arrow-up",
    "info",
    "font",
];

/// The row icon of one custom action: the user's own choice when it names a real asset, and a
/// stand-in read from the contexts the action appears in otherwise.
///
/// Go stored an emoji here (`custom_actions.icon`) and drew it with the browser's font; this shell
/// draws SVGs, so a stored name that is not an asset falls back rather than painting a hole. That is
/// also why the fallback reads [`roles`] instead of the raw string: `"files|dirs"` is the common
/// value and matching the whole string drew a `file` glyph on a folders-and-files action.
#[must_use]
pub fn icon_for_action(action: &CustomAction) -> &'static str {
    let wanted = action.icon.trim();
    if let Some(name) = KNOWN_ICONS.iter().copied().find(|known| *known == wanted) {
        return name;
    }
    let bits = roles(action);
    if bits == vec![Role::Background] {
        "terminal"
    } else if bits.contains(&Role::Dirs) && !bits.contains(&Role::Files) {
        "folder"
    } else {
        "file"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_icon_resolves() {
        let set = set();
        for name in KNOWN_ICONS {
            assert!(
                set.contains(name),
                "`{name}` is in KNOWN_ICONS but not the set"
            );
        }
    }

    #[test]
    fn the_fallback_exists() {
        assert!(set().contains("file"));
        // An unknown name still yields a source (the fallback's bytes under the requested URI).
        let src = set().source("does-not-exist");
        match src {
            ImageSource::Bytes { uri, bytes } => {
                assert!(uri.starts_with("bytes://zenman-icons/"));
                assert!(
                    matches!(bytes, egui::load::Bytes::Shared(_)),
                    "the fallback must carry shared bytes"
                );
            }
            _ => panic!("SvgIconSet must produce shared bytes"),
        }
    }

    #[test]
    fn icon_for_covers_dirs_links_and_extensions() {
        let dir = FileEntry {
            name: "photos".into(),
            is_dir: true,
            is_symlink: false,
            size: 0,
            mod_time: None,
            mode: String::new(),
            rel_path: String::new(),
            depth: 0,
            files_count: None,
        };
        assert_eq!(icon_for(&dir), "folder");
        let mut link = dir.clone();
        link.is_symlink = true;
        assert_eq!(icon_for(&link), "link");
        let mut archive = dir.clone();
        archive.is_dir = false;
        archive.name = "a.zip".into();
        assert_eq!(icon_for(&archive), "archive");
        let mut upper = archive.clone();
        upper.name = "A.ZIP".into();
        assert_eq!(
            icon_for(&upper),
            "archive",
            "extension match is case-folded"
        );
        let mut plain = archive.clone();
        plain.name = "README".into();
        assert_eq!(icon_for(&plain), "file");
        let mut dotted = archive.clone();
        dotted.name = ".dotfile".into();
        assert_eq!(icon_for(&dotted), "file");
    }

    #[test]
    fn every_extension_target_is_a_known_icon() {
        for (_, icon) in ICON_BY_EXT {
            assert!(
                set().contains(icon),
                "ICON_BY_EXT points at missing icon `{icon}`"
            );
        }
    }

    #[test]
    fn the_action_picker_only_offers_real_assets() {
        let mut seen: Vec<&str> = Vec::new();
        for name in ACTION_ICONS {
            assert!(
                KNOWN_ICONS.contains(name) && set().contains(name),
                "ACTION_ICONS offers `{name}`, which cannot be drawn"
            );
            assert!(!seen.contains(name), "ACTION_ICONS lists `{name}` twice");
            seen.push(name);
        }
    }

    #[test]
    fn an_action_takes_its_icon_or_one_from_its_contexts() {
        let mut action = CustomAction {
            name: "Open".into(),
            ..Default::default()
        };
        // Nothing chosen: the contexts say. Go's `""` and `"both"` mean files *and* folders, which the
        // old whole-string match read as a file.
        assert_eq!(icon_for_action(&action), "file");
        action.role = "dirs".into();
        assert_eq!(icon_for_action(&action), "folder");
        action.role = "background".into();
        assert_eq!(icon_for_action(&action), "terminal");
        action.role = "files|dirs".into();
        assert_eq!(icon_for_action(&action), "file");
        // A chosen asset wins, and an emoji from a migrated Go config is ignored, not drawn.
        action.icon = "terminal".into();
        assert_eq!(icon_for_action(&action), "terminal");
        action.icon = "⚡".into();
        assert_eq!(icon_for_action(&action), "file");
    }
}

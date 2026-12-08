//! Typing over a pane: the two ways a keystroke that is not a chord moves the view, and the name
//! rules both of them share.
//!
//! # The two tiers
//!
//! * [`TypeAhead`] — bare letters, no modifier, no dialog up. The characters accumulate into a
//!   buffer, the buffer picks a row of the pane's visual order, and the **cursor jumps there**.
//!   Nothing is hidden: every row of the listing stays on screen, which is what makes it the fast
//!   path when the user can already see roughly where the thing is. This is Windows Explorer's
//!   type-to-search, and it is the reason [`crate::keymap`] refuses to bind a bare letter other
//!   than <kbd>H</kbd>.
//! * [`Filter`] — <kbd>Ctrl+I</kbd> opens a text field in the pane, and whatever is in it
//!   **hides** the rows of the loaded listing whose name does not contain it. It is the middle tier
//!   between type-ahead and the <kbd>Ctrl+F</kbd> dialog: narrower than the list, but it never asks
//!   the engine to walk anything, so it never leaves the folder that is on screen.
//!
//! A buffer is per-tab and per-frame-expiring; a filter is per-tab and survives a scroll but not a
//! navigation ([`Tab::navigate_to`](crate::state::Tab::navigate_to)), because the folder it was
//! spelled for is gone.
//!
//! # The matching rules
//!
//! Type-ahead is **prefix-first**, in three weakening tiers: the name's first characters; then the
//! start of any **word** of it — a word being a run of alphanumerics separated by anything else,
//! which makes a space, a `-`, a `_` and the dot before an extension all seams, so `my-report.txt`
//! answers <kbd>r</kbd> as readily as <kbd>txt</kbd>; then a plain substring, the last resort. The
//! tiering is what keeps <kbd>a</kbd> on `apple` when `sea-apple` is listed too.
//! The filter is a substring, which is what the quick-find dialog's default mode means.
//!
//! Both compare case-insensitively without allocating per row: the needle is lowered once by the
//! caller and each name is folded a character at a time
//! ([`ci_starts_with`] / [`ci_contains`]). A [`RowOrder`](crate::panels::file_pane::RowOrder) is
//! built every frame for every pane, so a `to_lowercase` per row would be a fresh `String` per row
//! per frame.

use egui::Event;

/// How long a type-ahead buffer stays open after its last keystroke — long enough to type a name,
/// short enough that a stray keystroke cannot redirect a later arrow key. Explorer's buffer is
/// system-tunable; this shell fixes one number, in seconds, on the `egui::InputState::time` clock.
pub const TYPE_AHEAD_TIMEOUT: f64 = 1.5;

// ---------------------------------------------------------------------------------------- type-ahead

/// The type-ahead buffer of one tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TypeAhead {
    /// The folded (lowercased) characters typed so far, in order.
    text: String,
    /// `InputState::time` at the keystroke that ended the current run — the timeout's origin.
    at: f64,
}

impl TypeAhead {
    /// An empty buffer, already expired.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The buffer's contents, empty when nothing is pending.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// `true` when there is something on screen to show: a non-empty buffer inside the timeout.
    #[must_use]
    pub fn is_live(&self, now: f64) -> bool {
        !self.text.is_empty() && now - self.at <= TYPE_AHEAD_TIMEOUT
    }

    /// Time left before the buffer expires — the repaint deadline the pane asks egui for so the
    /// indicator goes away even while nobody types. `None` when there is nothing to expire.
    #[must_use]
    pub fn remaining(&self, now: f64) -> Option<f64> {
        if self.text.is_empty() {
            return None;
        }
        Some((TYPE_AHEAD_TIMEOUT - (now - self.at)).max(0.0))
    }

    /// Note one keystroke: append the character and restart the timeout. Returns the whole buffer,
    /// which is the needle the caller must match.
    pub fn push(&mut self, c: char, now: f64) -> &str {
        self.text.extend(c.to_lowercase());
        self.at = now;
        &self.text
    }

    /// Append an already-folded needle (the caller has decided the buffer's contents), restarting
    /// the timeout. Used to replace the buffer with a longer or shorter variant of itself.
    pub fn set(&mut self, text: impl Into<String>, now: f64) {
        self.text = text.into();
        self.at = now;
    }

    /// Drop the last character, keeping the timeout running — <kbd>Backspace</kbd> in the buffer.
    /// Answers `false` when there was nothing left to drop.
    pub fn truncate(&mut self, now: f64) -> bool {
        if self.text.pop().is_none() {
            return false;
        }
        self.at = now;
        true
    }

    /// Forget the buffer (the last <kbd>Escape</kbd> rung, a navigation, a tab switch).
    pub fn clear(&mut self) {
        self.text.clear();
    }

    /// Expire the buffer if its timeout has passed; `true` when it was dropped.
    pub fn expire(&mut self, now: f64) -> bool {
        if self.text.is_empty() {
            return false;
        }
        if self.is_live(now) {
            return false;
        }
        self.clear();
        true
    }
}

// ----------------------------------------------------------------------------------------- filter

/// The in-pane filter of one tab: the bar's visibility and its text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    /// The bar is drawn and its field is the intended target of the keyboard.
    open: bool,
    /// The text, exactly as typed — only [`Filter::needle`] decides what part of it matters.
    text: String,
    /// The field was asked to take the keyboard and has not painted yet.
    want_focus: bool,
    /// The field owned the keyboard as of the last frame it was drawn.
    ///
    /// The keyboard's owner is decided in the logic pass, which runs *after* egui's
    /// `Memory::begin_pass` — and that pass is what surrenders a focused field on a bare
    /// <kbd>Escape</kbd>. So the frame <kbd>Escape</kbd> lands in is a frame in which the field is
    /// already unfocused, and the only evidence that the key was meant for the bar is the previous
    /// frame's claim. Recorded by `panels::file_pane::filter_row`, read by
    /// [`ZenApp::handle_keys`](crate::app::ZenApp::handle_keys).
    had_focus: bool,
}

impl Filter {
    /// A closed, empty filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The bar's text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// `true` while the bar is drawn.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// `true` when the field should take the keyboard the next time it is drawn.
    #[must_use]
    pub fn wants_focus(&self) -> bool {
        self.want_focus
    }

    /// `true` when the field owned the keyboard as of the last frame it was drawn.
    #[must_use]
    pub fn had_focus(&self) -> bool {
        self.had_focus
    }

    /// Record who owns the keyboard this frame, from the draw. A bar the user clicked away from
    /// stops claiming it, which is what hands <kbd>Escape</kbd> back to the selection.
    pub fn set_had_focus(&mut self, focused: bool) {
        self.had_focus = focused;
    }

    /// `true` when rows are being hidden, which is `text` non-empty: an open bar with nothing in it
    /// shows the whole listing.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.text.trim().is_empty()
    }

    /// Open the bar and ask for its keyboard. Idempotent, and it does not touch the text —
    /// <kbd>Ctrl+I</kbd> on an open bar is a no-op rather than a wipe.
    pub fn open(&mut self) {
        self.open = true;
        self.want_focus = true;
    }

    /// Take the focus request (the field has asked for it), so the next frame leaves it alone.
    pub fn took_focus(&mut self) {
        self.want_focus = false;
    }

    /// Ask for the keyboard again without opening or emptying anything — the bar's own
    /// <kbd>Escape</kbd> rung, which egui has just answered by dropping the focus on the floor.
    pub fn ask_focus(&mut self) {
        self.want_focus = true;
    }

    /// Put text in the bar, opening it. The filter test's seam.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.open = true;
    }

    /// Empty the text, keeping the bar open.
    pub fn clear_text(&mut self) {
        self.text.clear();
    }

    /// Hide the bar and empty it: a closed bar never keeps a filter nobody can see.
    pub fn close(&mut self) {
        self.open = false;
        self.text.clear();
        self.want_focus = false;
        self.had_focus = false;
    }

    /// Leave the bar alone if it was open, close it if it was not — <kbd>Ctrl+I</kbd>.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// The folded needle, `None` when nothing is being hidden. Lowered **once per order build**,
    /// which is the whole point of the type-ahead/filter split with [`ci_contains`].
    #[must_use]
    pub fn needle(&self) -> Option<String> {
        let text = self.text.trim();
        (!text.is_empty()).then(|| text.to_lowercase())
    }

    /// `true` when a row named `name` survives this filter — the per-row question the order
    /// builder asks. A needle lowered by [`Filter::needle`] must be handed to [`ci_contains`]
    /// directly; this convenience folds the needle itself and is for callers off the frame path.
    #[must_use]
    pub fn keeps(&self, name: &str) -> bool {
        match self.needle() {
            Some(needle) => ci_contains(name, &needle),
            None => true,
        }
    }
}

// -------------------------------------------------------------------------------------- name rules

/// Case-insensitive `starts_with` over a **pre-folded** needle, without allocating: each haystack
/// character is folded through [`char::to_lowercase`] as it is consumed, which also covers the
/// one-letter-to-two expansions (`İ` → `i̇`) a plain `eq_ignore_ascii_case` loop would get wrong.
#[must_use]
pub fn ci_starts_with(hay: &str, needle_lower: &str) -> bool {
    let mut hay = hay.chars().flat_map(char::to_lowercase);
    for want in needle_lower.chars() {
        match hay.next() {
            Some(got) if got == want => {}
            _ => return false,
        }
    }
    true
}

/// Case-insensitive `contains` over a pre-folded needle, allocating nothing: a scan of the start
/// positions crossed with [`ci_starts_with`]. The needle is a few characters, so the worst case is
/// a couple of passes over the name.
#[must_use]
pub fn ci_contains(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    hay.char_indices()
        .any(|(ix, _)| ci_starts_with(&hay[ix..], needle_lower))
}

/// The tiers [`jump_target`] tries, in order — see the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    /// The name starts with the needle.
    Prefix,
    /// A **word** of the name starts with it — `my-report` and `my report` both answer <kbd>r</kbd>,
    /// and so does `report.pdf` to <kbd>p</kbd>: the dot is a seam, so an extension is a word.
    Word,
    /// The name contains it anywhere.
    Contains,
}

/// `true` when `name` answers `needle_lower` at the strength of `tier`.
fn answers(name: &str, needle_lower: &str, tier: Tier) -> bool {
    match tier {
        Tier::Prefix => ci_starts_with(name, needle_lower),
        Tier::Word => name
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| ci_starts_with(word, needle_lower)),
        Tier::Contains => ci_contains(name, needle_lower),
    }
}

/// The row a buffer names, walking `0..len` **cyclically from `from`**, answering the first hit of
/// the strongest tier that has one.
///
/// Scanning from the cursor rather than from the top is what makes the same letter twice mean "the
/// next one": the caller passes one past the cursor for that step, and the cursor itself when the
/// buffer has just grown a character (a longer needle can still name the row the cursor is already
/// on — <kbd>a</kbd> onto `apple`, then <kbd>p</kbd> staying on it).
///
/// `from` past the end (a page that shrank under the cursor) is treated as the top, and a blank
/// needle answers `None`.
///
/// The rows a keystroke may land on, in the order they are on screen: `name_at` answers one row's
/// display name, `None` for a row that has no name (a group header, a tree root).
///
/// The caller's `order` argument is the frame's [`RowOrder`](crate::panels::file_pane::RowOrder),
/// which owns its page `Arc` and therefore outlives the closure.
#[must_use]
pub fn jump_target<'a, F>(len: usize, name_at: F, from: usize, needle: &str) -> Option<usize>
where
    F: Fn(usize) -> Option<&'a str>,
{
    if len == 0 || needle.trim().is_empty() {
        return None;
    }
    let start = from.min(len.saturating_sub(1));
    for tier in [Tier::Prefix, Tier::Word, Tier::Contains] {
        for step in 0..len {
            let ix = (start + step) % len;
            if name_at(ix).is_some_and(|name| answers(name, needle, tier)) {
                return Some(ix);
            }
        }
    }
    None
}

// ----------------------------------------------------------------------------------------- events

/// The printable characters of this frame's events, in order, ready for the type-ahead buffer.
///
/// `egui-winit` pushes [`Event::Text`] for a pressed key only when no <kbd>Ctrl</kbd>/<kbd>Cmd</kbd>
/// was down (`egui-winit/src/lib.rs:3223-3241`), so <kbd>Ctrl+F</kbd> cannot type an `f`; the
/// remaining side-effects are <kbd>Alt</kbd> and the <kbd>Cmd</kbd> twins on the platforms that let
/// them through, which are excluded by reading the modifier strip off the **key event the text
/// belongs to** — the frame's end-of-queue strip is already cleared by a quick tap, which is the
/// same trap [`crate::keymap::KeyMap::lookup_events_flagged`] walks around.
#[must_use]
pub fn typed_chars(events: &[Event]) -> Vec<char> {
    let mut out = Vec::new();
    let mut blocked = false;
    for event in events {
        match event {
            Event::Key {
                pressed, modifiers, ..
            } => {
                if *pressed {
                    blocked = modifiers.alt || modifiers.command || modifiers.mac_cmd;
                }
            }
            Event::Text(text) => {
                if blocked {
                    continue;
                }
                out.extend(
                    text.chars()
                        .filter(|c| !c.is_control() && (!c.is_whitespace() || *c == ' ')),
                );
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers};

    /// A fixed list of names, the way a pane's order holds them.
    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// `jump_target` over a `Vec<String>`, by index.
    fn jump(list: &[String], from: usize, needle: &str) -> Option<usize> {
        jump_target(
            list.len(),
            |ix| list.get(ix).map(String::as_str),
            from,
            needle,
        )
    }

    #[test]
    fn the_fold_is_case_free_and_the_caller_folds_the_needle() {
        assert!(ci_starts_with("Report.txt", "rep"));
        assert!(!ci_starts_with("report.txt", "REP"));
        assert!(!ci_starts_with("report.txt", "ort"));
        assert!(ci_contains("report.txt", "ort"));
        assert!(ci_contains("report.txt", "report.txt"));
        assert!(!ci_contains("report", "porter"));
        // The one-letter-to-two expansion: `İ` folds to `i̇`, so `i` is its second character.
        assert!(ci_starts_with("İstanbul", "i"));
        assert!(ci_contains("İstanbul", "s"));
    }

    #[test]
    fn a_letter_lands_on_the_prefix_before_the_word_before_the_substring() {
        let list = names(&["orange.txt", "my-report.txt", "report.pdf"]);
        // `r` starts the name `report.pdf` and also the word `report` of the row before it: the
        // prefix tier is asked first, and the whole list is asked before the scan weakens, so the
        // earlier *weaker* answer cannot win.
        assert_eq!(jump(&list, 0, "r"), Some(2));
        assert_eq!(
            jump(&list, 1, "r"),
            Some(2),
            "even from the weaker answer's row"
        );
        // `re` is a prefix of one row only.
        assert_eq!(jump(&list, 0, "re"), Some(2));
        // `p` is a word start in exactly one name — the extension `p.df`… `pdf` — and a substring
        // in the row before it. The word tier is asked first, so the nearer substring loses.
        assert_eq!(
            jump(&list, 0, "p"),
            Some(2),
            "`report.pdf` answers through its extension, ahead of `my-report.txt`'s substring"
        );
        // `rt` is no prefix and no word start anywhere: only then does the substring answer, and it
        // answers the first row that holds it.
        assert_eq!(jump(&list, 0, "rt"), Some(1));
    }

    #[test]
    fn a_word_start_is_an_answer_where_the_name_does_not_begin_with_it() {
        let list = names(&["arrow.txt", "my-report.txt"]);
        assert_eq!(
            jump(&list, 0, "r"),
            Some(1),
            "`arrow` contains an r and loses to the word that starts with one"
        );
        // A space, a dash, an underscore and the dot before an extension are all seams.
        let list = names(&["ab.txt", "a_b.txt"]);
        assert_eq!(
            jump(&list, 0, "b"),
            Some(1),
            "`a_b` has a word starting with b, which beats `ab`'s substring"
        );
        let list = names(&["my-file.txt", "x.txt"]);
        assert_eq!(
            jump(&list, 0, "file"),
            Some(0),
            "a dash's right half is a word"
        );
        assert_eq!(
            jump(&list, 0, "txt"),
            Some(0),
            "an extension is a word, and the scan takes the nearer row of a tie"
        );
    }

    #[test]
    fn the_scan_is_cyclic_and_starts_where_the_cursor_stands() {
        let list = names(&["doc.txt", "dove.txt", "readme.md"]);
        assert_eq!(jump(&list, 0, "do"), Some(0));
        // One past the cursor is how the shell asks for "the next one".
        assert_eq!(
            jump(&list, 1, "do"),
            Some(1),
            "`dove` is the next `do` after `doc`"
        );
        // … and the wrap reaches back to the top, which is what makes three presses cycle.
        assert_eq!(jump(&list, 2, "do"), Some(0), "the scan wraps");
        assert_eq!(jump(&list, 0, "zz"), None, "nothing answers `zz`");
        assert_eq!(jump(&list, 0, ""), None, "an empty needle is not a request");
        assert_eq!(jump_target(0, |_| None as Option<&str>, 0, "d"), None);
        // A cursor past the end (a page that shrank) is the top, not a panic.
        assert_eq!(jump(&list, 9, "do"), Some(0));
        // A row with no name (a header, a tree root) is skipped, not matched against nothing.
        let named = |ix: usize| match ix {
            0 => Some("beta"),
            2 => Some("alpha"),
            _ => None,
        };
        assert_eq!(jump_target(3, named, 0, "a"), Some(2));
    }

    #[test]
    fn the_buffer_grows_shrinks_and_expires() {
        let mut buf = TypeAhead::new();
        assert!(!buf.is_live(0.0), "an empty buffer is never live");
        assert_eq!(
            buf.push('D', 1.0),
            "d",
            "the buffer is folded as it is taken"
        );
        assert_eq!(buf.push('o', 2.0), "do");
        assert!(buf.is_live(2.5));
        // The timeout runs from the **last** keystroke, not from the first character.
        assert_eq!(buf.remaining(2.5), Some(TYPE_AHEAD_TIMEOUT - 0.5));
        assert!(!buf.expire(2.5));
        assert!(!buf.expire(3.49));
        assert!(
            buf.expire(3.51),
            "a moment past the timeout is the buffer's end, and it empties itself"
        );
        assert_eq!(buf.text(), "");
        assert!(
            !buf.truncate(4.0),
            "an expired buffer is an empty one: nothing left to drop"
        );
        buf.set("apple", 5.0);
        assert!(buf.truncate(5.0));
        assert_eq!(buf.text(), "appl");
        assert!(buf.is_live(5.5), "a dropped character keeps the run alive");
        buf.clear();
        assert_eq!(
            buf.remaining(5.5),
            None,
            "a cleared buffer needs no repaint"
        );
    }

    #[test]
    fn an_empty_needle_hides_nothing_and_a_written_one_hides_the_rest() {
        let mut filter = Filter::new();
        assert!(!filter.is_open() && !filter.is_active());
        assert!(filter.keeps("anything"));
        assert_eq!(filter.needle(), None);
        filter.open();
        assert!(filter.is_open());
        assert!(
            !filter.is_active(),
            "an empty bar is an open bar, not a narrowed one"
        );
        filter.set_text("  Do ");
        assert_eq!(
            filter.needle().as_deref(),
            Some("do"),
            "the needle is trimmed and folded"
        );
        assert!(filter.keeps("docs"));
        assert!(!filter.keeps("README"));
        filter.clear_text();
        assert!(filter.is_open() && !filter.is_active());
        filter.set_text("do");
        filter.close();
        assert!(
            !filter.is_open() && filter.text().is_empty(),
            "a closed bar keeps nothing hidden"
        );
    }

    #[test]
    fn ctrl_i_opens_a_bar_and_closes_it_again() {
        let mut filter = Filter::new();
        filter.toggle();
        assert!(filter.is_open() && filter.wants_focus());
        filter.took_focus();
        assert!(
            !filter.wants_focus(),
            "the request is spent once the field has asked"
        );
        filter.set_text("do");
        filter.toggle();
        assert!(!filter.is_open() && filter.text().is_empty());
        filter.toggle();
        assert!(filter.is_open(), "and open again, blank");
    }

    #[test]
    fn the_focus_claim_is_the_last_frame_s() {
        let mut filter = Filter::new();
        filter.open();
        assert!(
            !filter.had_focus(),
            "a bar that has never painted owns nothing"
        );
        filter.took_focus();
        // The frame the field is drawn in: egui gives it the keyboard, and the draw says so.
        filter.set_had_focus(true);
        // `Escape`: egui surrenders the focus in its own event pass, so the draw that follows will
        // report `false` — but the logic pass, which is what has to decide who the key was for,
        // still holds the previous frame's claim. That is the whole reason the field exists.
        assert!(
            filter.had_focus(),
            "the claim is the last frame's, and it is enough"
        );
        filter.set_had_focus(false);
        assert!(
            !filter.had_focus(),
            "a bar the user clicked away from owns nothing"
        );
        filter.open();
        filter.close();
        assert!(!filter.had_focus(), "and a closed bar owns nothing, ever");
    }

    /// The shape of a keystroke as `egui-winit` sends it: a key press carrying its modifier strip,
    /// then the text. Only the strip is what `typed_chars` reads; the key it rides on is the letter's
    /// own so the pair reads like a real frame.
    fn key(ch: char, modifiers: Modifiers) -> Event {
        let key = match ch.to_ascii_uppercase() {
            'A' => Key::A,
            'B' => Key::B,
            'D' => Key::D,
            'F' => Key::F,
            other => panic!("the helper knows no key for {other:?}"),
        };
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn only_an_unmodified_key_is_a_letter() {
        let none = Modifiers::NONE;
        let events = [key('d', none), Event::Text("d".into())];
        assert_eq!(typed_chars(&events), vec!['d']);
        // `Alt` reaches `Event::Text` on the platforms that let it; a menu chord is not a letter.
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let events = [key('f', alt), Event::Text("f".into())];
        assert!(
            typed_chars(&events).is_empty(),
            "Alt+F is a chord, not a character"
        );
        // `Ctrl` is eaten upstream (egui-winit pushes no text for it), so a stray text event under a
        // held Ctrl is not re-checked here — but a *released* key must not block the next one.
        let events = [
            key('a', alt),
            Event::Text("a".into()),
            key('b', none),
            Event::Text("b".into()),
        ];
        assert_eq!(typed_chars(&events), vec!['b']);
    }

    #[test]
    fn a_frame_may_carry_several_characters_and_a_space_survives() {
        let events = [Event::Text("my ".into()), Event::Text("file".into())];
        assert_eq!(
            typed_chars(&events),
            vec!['m', 'y', ' ', 'f', 'i', 'l', 'e']
        );
        // Control characters are not names: a stray tab or newline is nobody's file.
        assert!(typed_chars(&[Event::Text("\n\t".into())]).is_empty());
    }
}

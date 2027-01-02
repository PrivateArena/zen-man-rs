//! The Transfer Center panel (Transfer Center plan §3.3, milestone M0: "what is going on").
//!
//! One modeless `egui::Area` per paste/move job, anchored bottom-right and self-stacking — the
//! `dialogs/extract.rs` family exactly: a tick that polls state, a show that paints pixels, and a
//! panel that survives a modal because it is on the foreground layer but never grabs the keyboard.
//!
//! The data flow is the Kevat-proven one (`.scratch/KEVAT_APP_STUDY.md` §3.1): the panel **polls**
//! the shell-side [`JobSlot`](crate::jobs_ui::JobSlot) counters that `route` keeps, never a per-file
//! callback. [`observe`] rides the same event fan-out `JobsUi::tick` already drains, so every paste
//! route — the menu, the chord, the drag-drop, `run_paste_with` — opens a panel for free and no call
//! site has to know this module exists. [`tick`] refreshes and requests the repaint; [`show`] draws.
//!
//! The wording rules are Kevat §3.3: a phase-aware headline so no stage reads as hung, monospace for
//! every live figure, thousands separators, the current file truncated **keeping its tail**, and an
//! honest omission of a pair whose total is unknown rather than a placeholder `0 of 0`.
//!
//! Cancel is the engine's own terminal cancel (`Session::cancel`, the seam `Command::CancelJob`
//! uses), aimed at this panel's job id; a cancelled paste keeps its prefix, and the panel says so
//! from the terminal event's own words (contract: `contract_ops.rs` pins the keep-the-prefix rule).

use std::time::Duration;

use egui::{Align2, Area, Order, ProgressBar, RichText, Ui, Vec2};

use zenman_core::events::EngineEvent;
use zenman_core::jobs::{JobId, JobKind, JobOutcome, JobPhase, JobStatus};
use zenman_core::session::Origin;

use crate::app::ZenApp;
use crate::theme::Tokens;
use crate::widgets::disk_meter::format_size;
use crate::widgets::toast;

/// The repaint floor while a panel is live (Kevat study §3.2: a live progress window is a 100 ms
/// ticker, never a 60 Hz poller — the engine's own coalescing is what actually moves the numbers).
const LIVE_TICK: Duration = Duration::from_millis(100);

/// The current-file line's budget, in chars — long enough for a deep rel-path's tail, short enough
/// that the panel never grows the way an unbounded label would.
const CURRENT_MAX_CHARS: usize = 48;

/// One paste/move the shell started, and what it last reported.
#[derive(Clone, Debug)]
pub struct TransferPanel {
    /// The engine's job id (also the panel's `Area` identity).
    pub id: JobId,
    /// The correlation origin the receipt answered with.
    pub origin: Origin,
    /// The job's own label, already worded ("Paste 3 item(s)" / "Move …").
    pub label: String,
    /// What it is (a paste covers cut, copy and link — plan §2).
    pub kind: JobKind,
    /// Last reported fraction, 0..=1.
    pub frac: f32,
    /// Spinner rather than bar (no total is knowable yet).
    pub spinner: bool,
    /// The stage the walk is in.
    pub phase: JobPhase,
    /// The file the walk is on right now.
    pub current: Option<String>,
    /// Items done so far.
    pub files_done: u64,
    /// Known item total, `None` while the walk cannot know one.
    pub files_total: Option<u64>,
    /// Bytes done so far.
    pub bytes_done: u64,
    /// Known byte total — `None` all of M0 (the totals land as counts; the bar runs on files).
    pub bytes_total: Option<u64>,
    /// Still running.
    pub live: bool,
    /// The terminal line, once the job finished.
    pub summary: Option<String>,
    /// The terminal failure, once there is one (rendered error text, never a placeholder).
    pub error: Option<String>,
}

impl TransferPanel {
    /// The panel's stable area id (scoped to the job, so two pastes are two panels).
    #[must_use]
    pub fn area_id(&self, scope: egui::Id) -> egui::Id {
        scope.with(("zenman-transfer", self.id.0))
    }

    /// The headline row, phase-aware so no stage reads as hung (Kevat §3.3's wording rule).
    #[must_use]
    pub fn headline(&self) -> String {
        match self.phase {
            JobPhase::Counting => "Counting files…".to_string(),
            JobPhase::Transferring => self.label.clone(),
            JobPhase::Removing => "Removing the originals…".to_string(),
        }
    }

    /// The figures line: `1,204 of 15,902 files · 3.2 GB of 40 GB`, each pair omitted when its
    /// total is unknown — the honest absence, not a `0 of 0` (plan D11's rule).
    #[must_use]
    pub fn figures(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(total) = self.files_total {
            parts.push(format!(
                "{} of {} files",
                thousands(self.files_done),
                thousands(total)
            ));
        }
        if let Some(total) = self.bytes_total {
            parts.push(format!(
                "{} of {}",
                format_size(self.bytes_done),
                format_size(total)
            ));
        }
        parts.join(" · ")
    }
}

/// Mirror one event: open a panel when a paste starts, fold the terminal state into it when it
/// finishes. Called from `JobsUi::tick`'s loop, where every engine event already fans out — which
/// is what makes every paste route covered without touching a single call site.
pub fn observe(app: &mut ZenApp, event: &EngineEvent) {
    match event {
        EngineEvent::JobStarted {
            id,
            kind,
            label,
            origin,
        } if *kind == JobKind::Paste => {
            if !app.transfers.iter().any(|panel| panel.id == *id) {
                app.transfers.push(TransferPanel {
                    id: *id,
                    origin: *origin,
                    label: label.clone(),
                    kind: *kind,
                    frac: 0.0,
                    spinner: true,
                    phase: JobPhase::default(),
                    current: None,
                    files_done: 0,
                    files_total: None,
                    bytes_done: 0,
                    bytes_total: None,
                    live: true,
                    summary: None,
                    error: None,
                });
            }
        }
        EngineEvent::JobFinished {
            id,
            kind,
            outcome,
            error,
            ..
        } if *kind == JobKind::Paste => {
            if let Some(panel) = app.transfers.iter_mut().find(|panel| panel.id == *id) {
                settle_terminal(panel, outcome, error.as_deref());
            }
        }
        _ => {}
    }
}

/// Fold a terminal event's words into the panel (the toast already carries the same sentence; the
/// panel keeps it **after** the toast expires, which is the whole reason the panel exists).
fn settle_terminal(
    panel: &mut TransferPanel,
    outcome: &JobOutcome,
    error: Option<&zenman_core::error::CoreError>,
) {
    panel.live = false;
    // The bar lands where `route` lands its slot: full. A cancelled job's bar reads "stopped at
    // the prefix", and the summary line is the sentence that says so — matching the pre-existing
    // `JobFinished` behaviour of pinning `frac` to 1.0 rather than freezing it mid-walk.
    panel.frac = 1.0;
    panel.spinner = false;
    if !outcome.summary.is_empty() {
        panel.summary = Some(outcome.summary.clone());
    }
    let problem = match outcome.status {
        JobStatus::Done | JobStatus::Partial => None,
        // The same preference order `route` uses for its error toast: the typed error's own
        // words, then the outcome's rendered text, then the status as the last honest word.
        _ => Some(
            error
                .map(|e| e.user_message())
                .or_else(|| outcome.error.clone())
                .unwrap_or_else(|| format!("{}", outcome.status)),
        ),
    };
    panel.error = problem;
}

/// Terminal panels a user has not closed are kept, newest first, up to this cap — beyond it the
/// oldest terminal panel retires itself (a stack of fifty finished panels is a wall, and the
/// stack offset grows with the count). Live panels are never pruned.
const TERMINAL_KEPT: usize = 3;

/// Poll every panel once per frame (the shell's `logic`, next to the extract poll). The counters
/// come from the slot `route` keeps — by **job id**, the one key both tables agree on. Terminal
/// panels refresh too, once: the last coalesced `JobProgress` and the `JobFinished` drain in the
/// same batch, so the numbers the finish lands with are only in the slot after `observe` has
/// already called the panel terminal.
pub fn tick(app: &mut ZenApp, ctx: &egui::Context) {
    // Retire the oldest finished panels before refreshing the survivors.
    let terminal: Vec<usize> = app
        .transfers
        .iter()
        .enumerate()
        .filter(|(_, panel)| !panel.live)
        .map(|(ix, _)| ix)
        .collect();
    if terminal.len() > TERMINAL_KEPT {
        let drop: Vec<JobId> = terminal[..terminal.len() - TERMINAL_KEPT]
            .iter()
            .map(|ix| app.transfers[*ix].id)
            .collect();
        app.transfers.retain(|panel| !drop.contains(&panel.id));
    }
    let mut any_live = false;
    for panel in &mut app.transfers {
        match app
            .jobs
            .foreground
            .iter()
            .chain(app.jobs.by_origin.values())
            .find(|slot| slot.id == panel.id)
        {
            Some(slot) => {
                panel.frac = slot.frac;
                panel.spinner = slot.spinner;
                panel.phase = slot.phase;
                panel.current = slot.current.clone();
                panel.files_done = slot.files_done;
                panel.files_total = slot.files_total;
                panel.bytes_done = slot.bytes_done;
                panel.bytes_total = slot.bytes_total;
                if panel.live {
                    panel.live = slot.live;
                }
                if !panel.live && panel.summary.is_none() && panel.error.is_none() {
                    // Terminal without `observe` having folded a sentence (a finished job the
                    // event loop never got to): say finished rather than spin forever.
                    panel.summary = Some("transfer finished".to_string());
                }
            }
            // A vanished job stops claiming to be live (extract's rule verbatim): the engine
            // forgot it, so the panel must not keep promising.
            None => {
                if panel.live {
                    panel.live = false;
                    if panel.summary.is_none() && panel.error.is_none() {
                        panel.summary = Some("transfer finished".to_string());
                    }
                }
            }
        }
        any_live |= panel.live;
    }
    if any_live {
        ctx.request_repaint_after(LIVE_TICK);
    }
}

/// Ask the engine to stop one transfer — the panel's primary affordance, the same seam
/// `Command::CancelJob` uses, but aimed at **this** id instead of the newest live slot.
pub fn cancel(app: &mut ZenApp, id: JobId, label: &str) {
    let word = if app.session.cancel(id) {
        "cancelling"
    } else {
        "already finished:"
    };
    app.notices
        .post(toast::Level::Info, format!("{word} {label}"));
}

/// Draw every panel, oldest first, stacked up from the bottom-right (`tick` owns the data, this the
/// pixels; both are called from the shell, never from a pane).
pub fn show(app: &mut ZenApp, ui: &mut Ui, tokens: &Tokens) {
    let width = tokens.action_log_width;
    let mut close = Vec::new();
    // Index-based: a panel's own button may mutate `app.transfers` (cancel) or remove it (close),
    // and an iterator borrow would forbid exactly that.
    for ix in 0..app.transfers.len() {
        let panel = app.transfers[ix].clone();
        let rows = app.transfers.len().max(1);
        // Stack oldest-to-newest upward: one `dialog_gap` per panel below this one (extract's rule,
        // mirrored to the corner this family owns).
        let below = (rows - ix - 1) as f32;
        let offset_y = below * tokens.dialog_gap;
        let id = panel.area_id(ui.scope_id());
        let mut clicked_close = false;
        let mut clicked_cancel = false;
        Area::new(id)
            .anchor(
                Align2::RIGHT_BOTTOM,
                Vec2::new(-tokens.dialog_padding, -offset_y - tokens.dialog_gap),
            )
            .order(Order::Foreground)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                crate::dialogs::confirm::modal_frame(tokens, ui, width, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(panel.headline())
                                .color(tokens.text_main)
                                .strong(),
                        );
                    });
                    let figures = panel.figures();
                    if !figures.is_empty() {
                        // Monospace for every live figure (Kevat §3.3): the numbers must not jump
                        // between widths as they tick.
                        ui.label(RichText::new(figures).color(tokens.text_muted).monospace());
                    }
                    let bar = if panel.spinner && panel.live {
                        0.0
                    } else {
                        panel.frac
                    };
                    ui.add(ProgressBar::new(bar).animate(panel.live));
                    if let Some(current) = &panel.current {
                        ui.label(
                            RichText::new(shorten_tail(current, CURRENT_MAX_CHARS))
                                .color(tokens.text_muted),
                        );
                    }
                    if let Some(summary) = &panel.summary {
                        ui.label(RichText::new(summary).color(tokens.text_main));
                    }
                    if let Some(error) = &panel.error {
                        ui.label(RichText::new(error).color(tokens.danger));
                    }
                    ui.horizontal(|ui| {
                        if panel.live
                            && ui
                                .button(RichText::new("Cancel").color(tokens.danger))
                                .clicked()
                        {
                            clicked_cancel = true;
                        }
                        if !panel.live
                            && ui
                                .button(RichText::new("Close").color(tokens.text_main))
                                .clicked()
                        {
                            clicked_close = true;
                        }
                    });
                });
            });
        if clicked_cancel {
            cancel(app, panel.id, &panel.label);
        }
        if clicked_close {
            close.push(ix);
        }
    }
    // Removed last, so the indices above were still the drawing order.
    for ix in close.into_iter().rev() {
        if app.transfers.len() > ix {
            app.transfers.remove(ix);
        }
    }
}

/// The tail-keeping truncation (Kevat's `shorten()` idea): the *end* of a path is what identifies
/// the file, so a clipped label clips from the front and marks the cut with one ellipsis.
#[must_use]
fn shorten_tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 2 {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(chars[chars.len() - (max_chars - 1)..].iter());
    out
}

/// `15902` → `15,902` — the thousands separator the figures line prints its counts with.
/// Shared with the status bar's file-count readout (`panels::status_bar`).
#[must_use]
pub(crate) fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (ix, c) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_separates_groups_of_three() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_204), "1,204");
        assert_eq!(thousands(15_902), "15,902");
        assert_eq!(thousands(1_000_000), "1,000,000");
    }

    #[test]
    fn the_current_line_keeps_its_tail() {
        assert_eq!(shorten_tail("short/name.txt", 48), "short/name.txt");
        let long = "/media/jang/home/Deve/zen-man-rs/crates/zenman-ui/deeply/nested/leaf.bin";
        let cut = shorten_tail(long, 16);
        assert!(cut.starts_with('…'), "the cut is marked: {cut}");
        assert!(
            cut.ends_with("leaf.bin"),
            "the identifying end survives: {cut}"
        );
        assert_eq!(cut.chars().count(), 16);
    }

    #[test]
    fn figures_omit_a_pair_whose_total_is_unknown() {
        let mut panel = TransferPanel {
            id: JobId(1),
            origin: Origin(1),
            label: "Paste 3 item(s)".into(),
            kind: JobKind::Paste,
            frac: 0.0,
            spinner: true,
            phase: JobPhase::Transferring,
            current: None,
            files_done: 1_204,
            files_total: Some(15_902),
            bytes_done: 0,
            bytes_total: None,
            live: true,
            summary: None,
            error: None,
        };
        assert_eq!(panel.figures(), "1,204 of 15,902 files");
        panel.bytes_total = Some(40_000_000_000);
        panel.bytes_done = 3_200_000_000;
        assert_eq!(panel.figures(), "1,204 of 15,902 files · 3.2 GB of 40.0 GB");
        panel.files_total = None;
        assert_eq!(panel.figures(), "3.2 GB of 40.0 GB");
        panel.bytes_total = None;
        assert_eq!(panel.figures(), "");
        assert_eq!(panel.headline(), "Paste 3 item(s)");
        panel.phase = JobPhase::Counting;
        assert_eq!(panel.headline(), "Counting files…");
        panel.phase = JobPhase::Removing;
        assert_eq!(panel.headline(), "Removing the originals…");
    }
}

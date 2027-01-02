//! Job/event plumbing for the shell (plan §5.7 `jobs_ui.rs` row).
//!
//! The single place that resolves an `Origin` to `(PaneSlot, TabId)` — the plan §4.3 correlation
//! rule — so a finished listing updates *its* tab's spinner and *its* tab's error, and four tabs on
//! one directory stay four independent stories.

use std::collections::HashMap;
use std::time::Duration;

use zenman_core::events::EngineEvent;
use zenman_core::jobs::{JobId, JobKind, JobPhase, JobStatus};
use zenman_core::session::Origin;

use crate::app::ZenApp;
use crate::state::{AppModel, TabId};
use crate::widgets::toast;

/// One live or just-finished job, as the shell knows it.
#[derive(Clone, Debug)]
pub struct JobSlot {
    /// Engine identity.
    pub id: JobId,
    /// The correlation key it answers to.
    pub origin: Origin,
    /// What it is.
    pub kind: JobKind,
    /// The widget label, already worded.
    pub label: String,
    /// Which pane asked (resolved from the origin when the job started).
    pub pane: Option<zenman_core::store::config::PaneSlot>,
    /// Which tab asked, when a tab did.
    pub tab: Option<TabId>,
    /// Last reported fraction, 0..=1 (0 when the total is unknown).
    pub frac: f32,
    /// Spinner rather than bar (an uncapped walk).
    pub spinner: bool,
    /// Still running.
    pub live: bool,
    /// The item the job is on right now — the one filename a progress event carries
    /// (Transfer Center plan §5-M0: kept, no longer dropped).
    pub current: Option<String>,
    /// Bytes reported done so far.
    pub bytes_done: u64,
    /// Known byte total, `None` while the walk cannot know one.
    pub bytes_total: Option<u64>,
    /// Items reported done so far.
    pub files_done: u64,
    /// Known item total, `None` while the walk cannot know one.
    pub files_total: Option<u64>,
    /// The transfer stage the job is in (`JobPhase::default()` for jobs that do not track phases).
    pub phase: JobPhase,
}

/// The shell's job view state.
#[derive(Clone, Debug, Default)]
pub struct JobsUi {
    /// Jobs in start order, for the status strip.
    pub foreground: Vec<JobSlot>,
    /// The correlation table: origin → slot (plan §4.3).
    pub by_origin: HashMap<Origin, JobSlot>,
}

impl JobsUi {
    /// Register a job the shell itself started, binding its origin to the asking tab.
    pub fn track(
        &mut self,
        info: zenman_core::jobs::JobInfo,
        pane: Option<zenman_core::store::config::PaneSlot>,
        tab: Option<TabId>,
    ) {
        let slot = JobSlot {
            id: info.id,
            origin: info.origin,
            kind: info.kind,
            label: info.label,
            pane,
            tab,
            frac: 0.0,
            spinner: true,
            live: true,
            current: None,
            bytes_done: 0,
            bytes_total: None,
            files_done: 0,
            files_total: None,
            phase: JobPhase::default(),
        };
        self.by_origin.insert(slot.origin, slot.clone());
        self.foreground.push(slot);
    }

    /// Drain the engine and route every event (plan row: `tick(app, ctx)`), then keep the loop
    /// alive if anything is still running.
    pub fn tick(app: &mut ZenApp, ctx: &egui::Context) {
        let events = app.session.poll();
        if !events.is_empty() {
            // Something answered: repaint now so the answer shows this frame, not after the TTL.
            ctx.request_repaint();
        }
        for event in events {
            // Step 14b: the log panel refreshes on its own event, so an action you just took shows
            // up on the next frame and not up to 5 s later (plan §5.8's named improvement on Go).
            if matches!(event, EngineEvent::LogAppended { .. }) {
                app.log.mark_dirty();
            }
            // The quick-find dialog owns this answer (step 11b): it goes to the dialog's lane,
            // where the stale-origin rule filters it — never to a tab.
            if let EngineEvent::SearchReady {
                origin,
                job,
                result,
            } = event
            {
                crate::dialogs::quick_find::deliver(app, origin, job, result);
                continue;
            }
            // The Search Manager follows the job, not its timer (plan §5.8's 1 s poll stays as the
            // fallback for a watcher's changes, which are not this session's events).
            if matches!(event, EngineEvent::IndexChanged { .. }) {
                crate::dialogs::search_manager::notify(app);
            }
            // §11.3: the open Properties card answers its `calculating…` row from these two events,
            // because the walk's number travels inside them (`DirSizeReady` carries the
            // `DirSizeStat`; the terminal `JobFinished` says when there will be none). The card
            // therefore never reads the size cache to find out whether it may stop waiting — the
            // poll this replaces cost a `redb` read transaction every frame the dialog was open.
            match &event {
                EngineEvent::DirSizeReady { path, stat } => {
                    crate::dialogs::properties::size_answered(app, path, stat);
                }
                EngineEvent::JobFinished {
                    kind: JobKind::DirSize,
                    origin,
                    outcome,
                    ..
                } if !matches!(outcome.status, JobStatus::Done) => {
                    crate::dialogs::properties::walk_aborted(app, *origin);
                }
                _ => {}
            }
            // Transfer Center M0: the paste panels mirror the events before `route` consumes them
            // — this loop is the fan-out every paste route already flows through, which is what
            // lets the panel cover the menu, the chord, the drag and `run_paste_with` at once.
            crate::panels::transfer::observe(app, &event);
            let notices = route(&mut app.jobs, &mut app.model, event);
            for (level, text) in notices {
                app.notices.post(level, text);
            }
        }
        let _ = keep_polling(app, ctx);
    }

    /// The live count, for the status strip.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.foreground.iter().filter(|slot| slot.live).count()
    }
}

/// What one event produced for the user: notices to post (kept as data so `tick` can borrow
/// `app.notices` afterwards, and so a test can assert the words without a context).
type Routed = Vec<(toast::Level, String)>;

/// Route one event (plan §5.7 `route`): the single place origin → tab resolution happens.
pub fn route(jobs: &mut JobsUi, model: &mut AppModel, event: EngineEvent) -> Routed {
    let mut notices = Routed::new();
    match event {
        EngineEvent::JobStarted {
            id,
            kind,
            label,
            origin,
        } => {
            if !jobs.by_origin.contains_key(&origin) {
                jobs.foreground.push(JobSlot {
                    id,
                    origin,
                    kind,
                    label,
                    pane: None,
                    tab: None,
                    frac: 0.0,
                    spinner: true,
                    live: true,
                    current: None,
                    bytes_done: 0,
                    bytes_total: None,
                    files_done: 0,
                    files_total: None,
                    phase: JobPhase::default(),
                });
            }
        }
        EngineEvent::JobProgress {
            id,
            origin,
            progress,
        } => {
            // The counters are *kept* now (plan §5-M0): the transfer panel reads them off the slot,
            // and the fraction comes from core's own bytes-then-files fallback so the bar answers
            // on whichever total the walk can prove (`fraction()` is `None` only when it can prove
            // neither — that, not a zero fraction, is the spinner's test).
            let fraction = progress.fraction();
            let frac = fraction.unwrap_or(0.0);
            let spinner = fraction.is_none();
            if let Some(slot) = jobs.by_origin.get_mut(&origin) {
                slot.frac = frac;
                slot.spinner = spinner;
                slot.current = progress.current.clone();
                slot.bytes_done = progress.bytes_done;
                slot.bytes_total = progress.total_bytes;
                slot.files_done = progress.files_done;
                slot.files_total = progress.total_files;
                slot.phase = progress.phase;
            }
            // …and into every foreground copy of the same job — `track` and `JobStarted` push
            // *copies*, so a counter written only to the correlation table is invisible to the
            // status bar and the pane spinners that read `foreground`.
            for slot in jobs.foreground.iter_mut().filter(|s| s.id == id) {
                slot.frac = frac;
                slot.spinner = spinner;
                slot.current = progress.current.clone();
                slot.bytes_done = progress.bytes_done;
                slot.bytes_total = progress.total_bytes;
                slot.files_done = progress.files_done;
                slot.files_total = progress.total_files;
                slot.phase = progress.phase;
            }
        }
        EngineEvent::DirPageReady { origin, path, page } => {
            let slot = jobs.by_origin.get_mut(&origin);
            if let Some((_, tab)) = slot
                .and_then(|s| s.tab)
                .and_then(|id| find_tab_mut(model, id))
            {
                // A flat listing is *always* this event (`page_dir` turns a flat miss into a
                // `JobKind::List` job), including its `LoadMore` pages — so the append that
                // `ZenApp::list_at` does synchronously for a cached page has to happen here too.
                // `loaded_so_far > entries.len()` is the data-side test for "this is page two or
                // later" (a first page's `loaded_so_far` is its own length).
                if tab.loading_more && page.loaded_so_far > page.entries.len() {
                    tab.append_page(page);
                    tab.loading_more = false;
                } else {
                    tab.total = page.total_count;
                    tab.has_more = page.has_more;
                    tab.entries = page;
                    // A swap replaces every row, so every size the tab had resolved is now a
                    // number for a row that may not exist: drop the map and re-read it (§10.2).
                    // `set_page` is not used because it also resets the scroller's load-more
                    // latch, which this path has never touched.
                    tab.sizes.clear();
                    tab.sizes_partial.clear();
                    tab.sizes_stale = true;
                    // …and the two halves `set_page` owes besides the map, which this bypass used to
                    // skip. **The stamp:** §7's rule is that a page swap invalidates the cached
                    // order, and this site did not write it — the observable mask is that the line
                    // above sets `sizes_stale`, `refresh_stale_sizes` runs later in the same logic
                    // pass (before `tick_size_trees`, so before any order is rebuilt) and
                    // `resolve_tab_sizes` ends with `note_sizes_changed` on **every** return path,
                    // for every tab of every pane, shown or not. So the order *was* stamped, by a
                    // second site one call away — "not yet broken" rather than "correct", and the
                    // unit test `a_page_swapped_by_route_stamps_the_tree_like_set_page_does` calls
                    // `route` alone, where nothing else is left to do it. (The other half — the
                    // §15 root forget — runs below the path-adoption check, with its own note on
                    // why it sits there.)
                    tab.tree.invalidate();
                    // The reload keeps what still exists (plan F21); keys are listing-relative paths.
                    tab.prune_selection();
                }
                tab.pending.remove(&origin);
                if tab.path != path {
                    // A page for another path is a race the correlation rule exists to ignore —
                    // but `path` here is the truth of what was listed, so keep the tab honest.
                    // And a tab that moved has a folder it did not have: the tree's keys are
                    // spelled against the root it is leaving, so they go with it (§12's reset,
                    // the same one `navigate_to` makes).
                    tab.path = path;
                    tab.tree.reset();
                }
                // §15 step 5's **root half** — “forget the opened nodes the fresh listing no
                // longer names” (B2), which nothing else in the crate does for the tab's own
                // folder. It sits *after* the adoption check above on purpose: the question
                // “which opened nodes does this page not name?” is only meaningful against the
                // tree that is answering for this path. On the adoption branch the reset just
                // discarded every node, so the forget is a no-op there; running it *before* the
                // adoption (as it used to) decided the question against the OLD root's tree and
                // let `reset()` clean up the mistake by accident — harmless, but a reader had to
                // re-derive that. Same page, same tree, same answer as before on the normal path.
                tab.forget_gone_root_children();
                tab.error = None;
                if let Some(pane) = jobs.by_origin.get(&origin).and_then(|s| s.pane)
                    && let Some(p) = model.panes.get_mut(&pane)
                {
                    p.loading.remove(&origin);
                }
            } else {
                // Nobody is waiting on it (a background refresh, or the asking tab closed): the
                // core cache already holds the page, so dropping the event loses nothing.
            }
        }
        EngineEvent::JobFinished {
            id,
            kind: _,
            origin,
            outcome,
            payload,
            error,
        } => {
            // The correlation-table copy is marked terminal (a route that only flipped one copy
            // left every tracked job spinning forever — the copies are why the mark has to be
            // explicit here).
            let slot = jobs.by_origin.get_mut(&origin).map(|s| {
                s.live = false;
                s.frac = 1.0;
                (s.pane, s.tab)
            });
            // `by_origin` keeps the terminal slot — it is the correlation table, and the transfer
            // panel, the Properties card and the "did this tab ask twice?" tests all read a
            // *finished* job back out of it. `foreground` is the live strip, and every reader of it
            // (the status-bar pill and its `live[0].label`, the pane spinners in `dock_content`,
            // `live_count`, `CancelJob`) filters on `live` first, so the terminal copy there is
            // the leak plan §2 names: drop it once the terminal handling above has run.
            jobs.foreground.retain(|slot| slot.origin != origin);
            // A size walk that came back — whatever it came back with — stops being a reason to
            // drop the next ask for the same directory (§11.2). By **job id**, because that is what
            // this event names and the only thing that tells this walk's row apart from another
            // walk the same tab has in flight; `DirSizeReady` marks the rows stale, this clears the
            // wait, and a *failed* walk clears it too (the alternative is a door that never reopens).
            if let Some((_, tab)) = slot
                .and_then(|(_, tab)| tab)
                .and_then(|id| find_tab_mut(model, id))
            {
                tab.pending_size.remove(&id);
            }
            match outcome.status {
                JobStatus::Done => {
                    // A directory page job already delivered its answer as `DirPageReady`; the summary
                    // toast is noise, and a 24-tab restore would otherwise post 24 of them.
                    //
                    // A paste that did not do all it was asked keeps quiet here too: core sends the same
                    // sentence again as a `Warn` notice that names the destination, and a green
                    // "1 placed, 0 skipped, 1 failed" stacked over the amber one reads as a success with
                    // a footnote. The amber notice is the one that should be on screen.
                    let half_done = matches!(
                        &payload,
                        zenman_core::events::JobPayload::Paste(report) if report.incomplete()
                    );
                    if !matches!(payload, zenman_core::events::JobPayload::DirPage(_)) && !half_done
                    {
                        notices.push((toast::Level::Success, outcome.summary));
                    }
                    // Core's amber line counts what did not arrive ("0 placed, 1 skipped") but
                    // cannot say why. When the skips are brief C's `SamePlace` ones — the entry
                    // already sitting in the folder it was pasted into — add the honest sentence,
                    // named off the report's own skipped-outcome reasons.
                    if half_done
                        && let zenman_core::events::JobPayload::Paste(report) = &payload
                        && let Some(words) = same_place_words(report)
                    {
                        notices.push((toast::Level::Info, words));
                    }
                }
                JobStatus::Partial => {
                    notices.push((toast::Level::Warning, outcome.summary));
                }
                JobStatus::Failed | JobStatus::Cancelled | JobStatus::TimedOut => {
                    let text = error
                        .as_ref()
                        .map(|e| e.user_message())
                        .or(outcome.error.clone())
                        .unwrap_or_else(|| format!("job {:?} failed", id));
                    let asking = slot.and_then(|(_, tab)| tab);
                    // The toast is for a failure the user can see: a job no tab owns still
                    // speaks up, and a job a tab owns speaks up only while that tab is the
                    // shown tab of its pane. A background tab rooted at a deleted directory
                    // re-runs its List job on every F5, and a toast about a folder the user
                    // cannot see is the noise this gate removes — the error itself stays on the
                    // tab, which is where a hidden tab's failure belongs (the synchronous page
                    // failure at `app.rs`'s open path sets `tab.error` and posts nothing).
                    let shown = asking.is_some_and(|tab| model.tab_is_shown(tab));
                    if let Some(tab) = asking
                        && let Some((_, asking_tab)) = find_tab_mut(model, tab)
                    {
                        // The error belongs to the asking tab only (plan §5.6: Go showed the last
                        // error globally and it followed the user between panes). `Arc` because
                        // `CoreError` is not `Clone` (plan §9.2, step 3).
                        asking_tab.error = error.clone();
                        asking_tab.pending.remove(&origin);
                    }
                    if asking.is_none() || shown {
                        notices.push((toast::Level::Error, text));
                    }
                    if let Some(pane) = slot
                        .and_then(|(pane, _)| pane)
                        .and_then(|pane| model.panes.get_mut(&pane))
                    {
                        pane.loading.remove(&origin);
                    }
                }
            }
            for warning in outcome.warnings {
                notices.push((toast::Level::Warning, warning));
            }
        }
        EngineEvent::Notice { level, message } => {
            let mapped = match level {
                zenman_core::events::NoticeLevel::Info => toast::Level::Info,
                zenman_core::events::NoticeLevel::Warn => toast::Level::Warning,
                zenman_core::events::NoticeLevel::Error => toast::Level::Error,
            };
            notices.push((mapped, message));
        }
        // Step 11a's search rows are addressed to a dialog, not to a tab: `dialogs/quick_find` (step 11b)
        // consumes them where it owns the `Origin`, and the jobs strip has already stopped its spinner on
        // the terminal `JobFinished`, so routing them here would be a second owner for one answer.
        EngineEvent::SearchReady { .. } => {}
        EngineEvent::IndexChanged { .. } | EngineEvent::LogAppended { .. } => {
            // The index's shape is step 12's UI; the log panel's own refresh is raised in `tick`,
            // before the event is moved into `route`.
        }
        // §10.4: a walk that lands while a pane is open must reach the row. The tab cannot be
        // named from here (`DirSizeReady` is a broadcast with no `Origin`), so every tab whose
        // listing contains the walked directory is marked, and the next logic pass reads the
        // cache back once per tab (`ZenApp::refresh_stale_sizes`, which runs in the *same* pass
        // that routed this event — `JobsUi::tick` already asked for the repaint, and `logic`
        // precedes `ui`, so the row paints the number this frame). The *gesture* — the hold, the
        // progress ring, the pending-row bookkeeping — is design §11 and a later step; this is
        // only the "the number arrives" half of it.
        EngineEvent::DirSizeReady { path, .. } => {
            model.mark_sizes_stale(&path);
        }
        EngineEvent::DirChanged {
            path,
            cause,
            origin,
        } => {
            // The reload queue, not a reload: `ZenApp::reload_stale` drains it once per frame, so ten
            // of these (a paste through a subtree, a watcher burst) cost one re-list per tab. Every
            // tab listing `path` *or anything inside it* is marked (plan §4.3's invalidation rule).
            //
            // `cause` does not change the answer here, and that is a deliberate deviation from plan
            // §4.1's "resets or refreshes quietly": a reload already keeps scroll and the path-keyed
            // selection, so the quiet form *is* the only form. The origin still matters to the
            // spinner, and `Tab::pending` is the tab's own record of it.
            let _ = (cause, origin);
            model.mark_stale(&path);
            // …and the **size** mark, which is a different set of tabs. `mark_stale` asks "who is
            // listing `path`, or something inside it?", and the tab that shows `path` as a *row*
            // answers no — it lists the parent. That tab is exactly the one whose number §9.2 just
            // deleted, because a mutation invalidates the changed directory **and every ancestor of
            // it**, so the row next door is the one left painting a total the engine threw away
            // (review finding 1; §10.6's "invalidation is the mirror's job and it is synchronous",
            // which is only true of the layers that ask the mirror again). `mark_sizes_stale` is the
            // test that reaches it: "a tab that can show a row for this path".
            //
            // Archive stores are skipped, twice over: a member's `host_abs` is the *container*, and
            // §1.8 keeps archive rows out of the size map altogether — marking on it would re-read
            // an unrelated host page every time a zip is touched. The Size Tree queue sits inside
            // the same guard for that reason and its own: a member is never a *node* of a tree, and
            // the mode is refused on an archive tab in the first place.
            if !matches!(path.store, zenman_core::path::VfsKind::Archive { .. })
                && let Some(abs) = path.host_abs()
            {
                model.mark_sizes_stale(&abs);
                // …and the **node** mark, the third question one `DirChanged` answers. `mark_stale`
                // asks "who *lists* `path`, or something inside it?", and a Size Tree tab showing
                // `path` as an opened node answers no — it lists `path`'s parent. That tab has rows
                // on screen for the directory that just changed: the deleted file is still painted,
                // the new one is missing, and no size pass fixes either (§2's "a row painted is a
                // row the engine believes" is about rows as well as numbers). The queue is drained
                // by `ZenApp::refresh_stale_tree_nodes`, which reads only the nodes that are
                // actually open; an event naming a folder nobody opened answers nothing here.
                model.mark_tree_stale(&abs);
            }
        }
        EngineEvent::ClipboardChanged { .. } => {
            // The clipboard badge is step 10's UI, so there is nothing to route here yet.
        }
    }
    notices
}

/// The honest sentence for a paste report whose skips were sources already sitting in the
/// destination ([`SkipReason::SamePlace`](zenman_core::ops::paste::SkipReason::SamePlace)):
/// "'test' is already here — nothing was pasted", or "… — it was left alone" when the same
/// paste also placed others. `None` when nothing was skipped for that reason (the generic
/// count line is then the whole story).
fn same_place_words(report: &zenman_core::ops::paste::PasteReport) -> Option<String> {
    use zenman_core::ops::paste::{PasteOutcome, SkipReason};
    let names: Vec<String> = report
        .outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            PasteOutcome::Skipped {
                source,
                reason: SkipReason::SamePlace,
                ..
            } => Some(
                source
                    .rel()
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let listed = names
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let (verb, pronoun) = if names.len() == 1 {
        ("is", "it was")
    } else {
        ("are", "they were")
    };
    let tail = if report.placed_any() {
        format!("{pronoun} left alone")
    } else {
        "nothing was pasted".to_string()
    };
    Some(format!("{listed} {verb} already here — {tail}"))
}

/// Ask the engine whether the loop must stay alive, and say for how long (plan F14).
#[must_use]
pub fn keep_polling(app: &ZenApp, ctx: &egui::Context) -> bool {
    if let Some(wait) = app.session.wants_repaint() {
        ctx.request_repaint_after(wait.max(REPAINT_CADENCE));
        return true;
    }
    false
}

/// The floor of the repaint delay: `wants_repaint` may answer "now"; the loop still coalesces to
/// roughly one frame (plan §2.2: 16 ms).
pub const REPAINT_CADENCE: Duration = Duration::from_millis(16);

/// Locate a tab by id across the pane grid (the plan row's `(PaneSlot, TabId)` resolution).
fn find_tab_mut(
    model: &mut AppModel,
    id: TabId,
) -> Option<(zenman_core::store::config::PaneSlot, &mut crate::state::Tab)> {
    let slot = model.tab_index(id)?.0;
    Some((slot, model.tab_at_mut((slot, model.tab_index(id)?.1))?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Tab, TabId};
    use zenman_core::entry::DirPage;
    use zenman_core::events::JobPayload;
    use zenman_core::jobs::JobOutcome;
    use zenman_core::path::{AbsPath, FsPath};
    use zenman_core::store::config::PaneSlot;

    fn model_with_tab() -> (AppModel, TabId, Origin) {
        let mut model = AppModel::new(zenman_core::store::config::LayoutMode::Single);
        let id = model.next_tab_id();
        let origin = Origin(7);
        {
            let pane = model.pane_mut(PaneSlot::Left);
            let mut tab = Tab::new(id, FsPath::ROOT, "/");
            tab.pending.insert(origin);
            pane.tabs.push(tab);
        }
        (model, id, origin)
    }

    #[test]
    fn page_ready_lands_only_on_the_asking_tab() {
        let (mut model, id, origin) = model_with_tab();
        let mut jobs = JobsUi::default();
        jobs.by_origin.insert(
            origin,
            JobSlot {
                id: zenman_core::jobs::JobId(1),
                origin,
                kind: JobKind::List,
                label: "listing".into(),
                pane: Some(PaneSlot::Left),
                tab: Some(id),
                frac: 0.0,
                spinner: true,
                live: true,
                current: None,
                bytes_done: 0,
                bytes_total: None,
                files_done: 0,
                files_total: None,
                phase: JobPhase::default(),
            },
        );
        // A second tab on the same directory, not asking.
        let other = model.next_tab_id();
        model
            .pane_mut(PaneSlot::Left)
            .tabs
            .push(Tab::new(other, FsPath::ROOT, "/"));
        let page = std::sync::Arc::new(DirPage {
            path: FsPath::ROOT,
            entries: Vec::new(),
            cursor: zenman_core::cursor::Cursor(3),
            has_more: false,
            total_count: 3,
            loaded_so_far: 3,
        });
        let notices = route(
            &mut jobs,
            &mut model,
            EngineEvent::DirPageReady {
                origin,
                path: FsPath::ROOT,
                page: page.clone(),
            },
        );
        assert!(notices.is_empty());
        let tab = model.tab_at((PaneSlot::Left, 0)).expect("tab");
        assert_eq!(tab.total, 3);
        assert!(tab.entries.is_complete());
        assert!(tab.pending.is_empty(), "the spinner's owner is cleared");
        assert_eq!(model.tab_at((PaneSlot::Left, 1)).expect("other").total, 0);
    }

    /// [`model_with_tab`]'s tab, turned into a **Size Tree** with `beta` open and an order that has
    /// just been rebuilt — the stamp is **off**, so anything that reads `tree.is_dirty()` after a
    /// `route` was written by the event under test and by nothing else.
    #[must_use]
    fn size_tree_model_with_an_open_node() -> (AppModel, TabId, Origin) {
        let (mut model, id, origin) = model_with_tab();
        let tab = model.tab_at_mut((PaneSlot::Left, 0)).expect("tab");
        tab.flat = crate::state::FlatMode::SizeTree;
        tab.tree.note_kids(
            "beta".into(),
            crate::state::TreeKids::new(std::sync::Arc::new(Vec::new()), 0, None),
        );
        assert!(tab.tree.take_dirty(), "`note_kids` stamps, as it does");
        (model, id, origin)
    }

    /// A directory row of a page being handed to `route`.
    #[must_use]
    fn dir_entry(name: &str) -> zenman_core::entry::FileEntry {
        zenman_core::entry::FileEntry {
            name: name.into(),
            is_dir: true,
            is_symlink: false,
            size: 4096,
            mod_time: None,
            mode: String::new(),
            rel_path: String::new(),
            depth: 0,
            files_count: None,
        }
    }

    /// The job slot [`size_tree_model_with_an_open_node`]'s tab is waiting on.
    #[must_use]
    fn list_slot(id: TabId, origin: Origin, n: u64) -> JobSlot {
        JobSlot {
            id: zenman_core::jobs::JobId(n),
            origin,
            kind: JobKind::List,
            label: "listing".into(),
            pane: Some(PaneSlot::Left),
            tab: Some(id),
            frac: 0.0,
            spinner: true,
            live: true,
            current: None,
            bytes_done: 0,
            bytes_total: None,
            files_done: 0,
            files_total: None,
            phase: JobPhase::default(),
        }
    }

    #[test]
    fn a_page_swapped_by_route_stamps_the_tree_like_set_page_does() {
        // F1. The `DirPageReady` swap is the *other* door a root page comes through, and it used to
        // do five of `set_page`'s writes and skip the tree's two. This one is the stamp: the page
        // still names `beta`, so nothing is forgotten and the *only* thing that may stamp is the
        // swap itself — which `set_page` has always done and this site did not.
        let (mut model, id, origin) = size_tree_model_with_an_open_node();
        let mut jobs = JobsUi::default();
        jobs.by_origin.insert(origin, list_slot(id, origin, 9));
        let page = std::sync::Arc::new(DirPage {
            path: FsPath::ROOT,
            entries: vec![dir_entry("beta")],
            cursor: zenman_core::cursor::Cursor(1),
            has_more: false,
            total_count: 1,
            loaded_so_far: 1,
        });
        route(
            &mut jobs,
            &mut model,
            EngineEvent::DirPageReady {
                origin,
                path: FsPath::ROOT,
                page,
            },
        );
        let tab = model.tab_at((PaneSlot::Left, 0)).expect("tab");
        assert!(
            tab.tree.kids("beta").is_some(),
            "the page names `beta`, so nothing is forgotten here"
        );
        assert!(
            tab.tree.is_dirty(),
            "the swap replaced the root's children, so the cached order is wrong now: §7's \
             page-swap stamp, which `set_page` writes and this site did not"
        );
    }

    #[test]
    fn a_page_swapped_by_route_forgets_the_opened_folder_the_page_lost() {
        // B2's second door: the same site installs the page, so the same site owes §15 step 5's
        // root half — the opened nodes a complete fresh listing does not name.
        let (mut model, id, origin) = size_tree_model_with_an_open_node();
        let mut jobs = JobsUi::default();
        jobs.by_origin.insert(origin, list_slot(id, origin, 10));
        let page = std::sync::Arc::new(DirPage {
            path: FsPath::ROOT,
            entries: vec![dir_entry("gamma")],
            cursor: zenman_core::cursor::Cursor(1),
            has_more: false,
            total_count: 1,
            loaded_so_far: 1,
        });
        route(
            &mut jobs,
            &mut model,
            EngineEvent::DirPageReady {
                origin,
                path: FsPath::ROOT,
                page,
            },
        );
        let tab = model.tab_at((PaneSlot::Left, 0)).expect("tab");
        assert!(
            tab.tree.kids("beta").is_none(),
            "a complete page that does not name the opened folder is the evidence that it is gone"
        );
        assert!(tab.tree.is_dirty(), "and the order goes stale with it");
    }

    #[test]
    fn failure_reaches_the_asking_tab_and_a_notice() {
        let (mut model, id, origin) = model_with_tab();
        let mut jobs = JobsUi::default();
        jobs.by_origin.insert(
            origin,
            JobSlot {
                id: zenman_core::jobs::JobId(2),
                origin,
                kind: JobKind::DirSize,
                label: "size".into(),
                pane: Some(PaneSlot::Left),
                tab: Some(id),
                frac: 0.0,
                spinner: true,
                live: true,
                current: None,
                bytes_done: 0,
                bytes_total: None,
                files_done: 0,
                files_total: None,
                phase: JobPhase::default(),
            },
        );
        let notices = route(
            &mut jobs,
            &mut model,
            EngineEvent::JobFinished {
                id: zenman_core::jobs::JobId(2),
                kind: JobKind::DirSize,
                origin,
                outcome: JobOutcome {
                    status: JobStatus::Failed,
                    summary: String::new(),
                    moved: Vec::new(),
                    warnings: Vec::new(),
                    error: Some("boom".into()),
                    bytes_copied: 0,
                },
                payload: JobPayload::None,
                error: Some(std::sync::Arc::new(
                    zenman_core::error::CoreError::Cancelled,
                )),
            },
        );
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, toast::Level::Error);
        let tab = model.tab_at((PaneSlot::Left, 0)).expect("tab");
        assert!(tab.error.is_some(), "the asking tab carries the error");
        assert!(!jobs.by_origin[&origin].live);
    }

    #[test]
    fn a_dir_change_queues_one_reload_per_tab() {
        // The coalescing rule, at the routing seam: the event marks, it does not reload, and the mark
        // is a set — a watcher burst of three costs one re-list.
        let (mut model, id, _origin) = model_with_tab();
        let mut jobs = JobsUi::default();
        for _ in 0..3 {
            let notices = route(
                &mut jobs,
                &mut model,
                EngineEvent::DirChanged {
                    path: FsPath::ROOT,
                    cause: zenman_core::events::ChangeCause::Watcher,
                    origin: None,
                },
            );
            assert!(notices.is_empty(), "a reload is not a toast");
        }
        assert_eq!(model.stale.len(), 1, "three events, one queued reload");
        assert!(model.stale.contains(&id));
        // The same coalescing on the Size Tree's queue: one directory in, one re-fetch out. The
        // tab here is not in the mode, so the pass that drains it opens nothing — but the queue is
        // what the pass is promised, and §15 step 5's "three events name it" case lives here.
        assert_eq!(
            model.tree_stale.iter().collect::<Vec<_>>(),
            vec![&AbsPath::from_path("/").expect("abs")],
            "three events, one queued directory"
        );
        assert!(
            model.take_tree_stale().len() == 1,
            "and it drains in one pass"
        );
        assert_eq!(model.take_stale(), vec![id]);
        assert!(
            model.stale.is_empty(),
            "and the queue is drained in one pass"
        );
    }

    #[test]
    fn progress_fractions_are_last_value_wins() {
        let (mut model, _id, origin) = model_with_tab();
        let mut jobs = JobsUi::default();
        jobs.by_origin.insert(
            origin,
            JobSlot {
                id: zenman_core::jobs::JobId(3),
                origin,
                kind: JobKind::Paste,
                label: "paste".into(),
                pane: Some(PaneSlot::Left),
                tab: None,
                frac: 0.0,
                spinner: true,
                live: true,
                current: None,
                bytes_done: 0,
                bytes_total: None,
                files_done: 0,
                files_total: None,
                phase: JobPhase::default(),
            },
        );
        for done in [100u64, 400, 700] {
            route(
                &mut jobs,
                &mut model,
                EngineEvent::JobProgress {
                    id: zenman_core::jobs::JobId(3),
                    origin,
                    progress: zenman_core::jobs::JobProgress {
                        bytes_done: done,
                        files_done: 0,
                        total_bytes: Some(1000),
                        total_files: None,
                        current: None,
                        phase: JobPhase::default(),
                    },
                },
            );
        }
        assert!((jobs.by_origin[&origin].frac - 0.7).abs() < 1e-6);
        assert!(!jobs.by_origin[&origin].spinner);
    }
}

//! The three sidebars' place in the frame: which mode each one is in, where each one sits, and when
//! an auto-hidden one comes out.
//!
//! ```text
//! Off          nothing is drawn and nothing is reserved.
//! On           the sidebar is an `egui::Panel`: it holds its own width out of the frame and the dock
//!              gets what is left. Go's only behaviour, and the ribbon's blue lamp.
//! AutoHide     the sidebar holds *no* space. It floats over the frame at the rect it would have
//!              docked at and slides out of the edge it hides behind when the pointer finds the hot
//!              marker left there. The ribbon's amber lamp.
//! ```
//!
//! Two rules keep the floating case honest, and both are the reason this lives in one module instead
//! of in the panels themselves:
//!
//! 1. **A hidden bar never covers a docked one.** The docked bars take their edge first; the hidden
//!    ones are then stacked inward from where the *content* starts, each one hanging off the boundary
//!    the bar outside it leaves. The frame's own layout gives the same answer for the docked ones, so
//!    the geometry here needs nothing but [`egui::Context::viewport_rect`].
//! 2. **The hot marker is the outer edge of the bar's own rect** — by default 3 px of the pixels the
//!    bar will occupy, against the boundary it hides behind ([`AutoHideConfig::trigger_width`]). That
//!    is a browser's rule (the trigger *is* the frame edge when nothing is docked there) and it is what
//!    makes a second hidden bar on the same edge reachable: its marker is the seam between it and the
//!    bar outside it, so sliding the pointer along the edge peels them open one after another.
//!
//! Whether a bar is out is a pure function of the pointer, its rect, and last frame's answer: in, keep
//! it (plus [`AutoHideConfig::grace`] of slack, and the hold of a context menu raised from inside it);
//! out, only the marker can wake it. No timers: the slide *is* the grace period, so a pointer that
//! grazes the edge and comes back finds the bar coming back rather than stuttering.

use std::collections::BTreeMap;

use egui::{
    Align, Context, Id, LayerId, Layout, Order, Pos2, Rect, Sense, Shadow, Stroke, Ui, Vec2,
};
use zenman_core::store::config::AutoHideConfig;

use crate::app::ZenApp;
use crate::panels::{action_log, nav_bar, side_panel};
use crate::state::{AppModel, SidebarMode};
use crate::theme::Tokens;

/// Which of the frame's three sidebars: the ribbon's three cycle buttons, the frame's three panels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sidebar {
    /// The action-history log — the outermost panel of the right edge.
    History,
    /// The custom-actions drawer — the right edge's inner panel.
    Actions,
    /// The places drawer — the left edge's panel.
    Places,
}

impl Sidebar {
    /// The frame's own walk: outermost first on each edge, which is the order [`ZenApp::ui`] adds the
    /// docked panels in, and the order the hidden ones stack inward in.
    pub const WALK: [Self; 3] = [Self::History, Self::Actions, Self::Places];

    /// The sidebar's place in [`Sidebar::WALK`], and in [`Modes::of`].
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::History => 0,
            Self::Actions => 1,
            Self::Places => 2,
        }
    }

    /// The layer the edge markers are painted on.
    pub(crate) const MARKERS: &'static str = "zenman-sidebar-markers";

    /// `true` when the sidebar belongs to the frame's left edge.
    #[must_use]
    pub fn is_left(self) -> bool {
        matches!(self, Self::Places)
    }

    /// The name the docked `Panel` carries, and the salt every per-sidebar id derives from.
    #[must_use]
    pub fn panel_name(self) -> &'static str {
        match self {
            Self::History => "zenman-log",
            Self::Actions => "zenman-right-drawer",
            Self::Places => "zenman-left-drawer",
        }
    }

    /// The width the sidebar holds — docked, or floating at the rect it would have docked at.
    #[must_use]
    pub fn width(self, tokens: &Tokens) -> f32 {
        match self {
            Self::History => tokens.action_log_width,
            Self::Actions => tokens.right_drawer_width,
            Self::Places => tokens.left_drawer_width,
        }
    }

    /// The mode the frame holds for this sidebar.
    #[must_use]
    pub fn mode(self, model: &AppModel) -> SidebarMode {
        model.sidebar_mode(self)
    }

    /// The sidebar's own name, as the header and the tooltips spell it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::History => "Action history",
            Self::Actions => "Custom Actions",
            Self::Places => "Places",
        }
    }

    /// The glyph the sidebar wears, in the ribbon and in its own header: one icon, two places, so the
    /// amber square at the top of a drawer is unmistakably the same control as the one in the bar.
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Actions => "terminal",
            Self::Places => "folder-open",
        }
    }

    /// The lowercase word the ribbon's accessible name uses (`"places"`, `"custom actions"`), which
    /// the header's buttons extend rather than repeat — the two must not answer to the same name.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Actions => "custom actions",
            Self::Places => "places",
        }
    }

    /// The lamp's colour: blue says the bar holds its own space, amber says it is waiting in the edge;
    /// off draws no frame at all. One rule for the ribbon's button and the header's.
    #[must_use]
    pub fn lamp(mode: SidebarMode, tokens: &Tokens) -> Option<egui::Color32> {
        match mode {
            SidebarMode::On => Some(tokens.accent),
            SidebarMode::AutoHide => Some(tokens.warning),
            SidebarMode::Off => None,
        }
    }

    /// The id the slide animation and the floating area hang off.
    fn anim_id(self) -> Id {
        Id::unique("zenman-sidebar").with(self.panel_name())
    }
}

impl AppModel {
    /// The mode of one sidebar — the one place the three fields are read as a *mode*.
    #[must_use]
    pub fn sidebar_mode(&self, side: Sidebar) -> SidebarMode {
        match side {
            Sidebar::History => self.log_panel.mode,
            Sidebar::Actions => self.right_drawer.mode,
            Sidebar::Places => self.left_drawer.mode,
        }
    }

    /// The one place a mode is written.
    pub fn set_sidebar_mode(&mut self, side: Sidebar, mode: SidebarMode) {
        match side {
            Sidebar::History => self.log_panel.mode = mode,
            Sidebar::Actions => self.right_drawer.mode = mode,
            Sidebar::Places => self.left_drawer.mode = mode,
        }
    }

    /// The ribbon's cycle: off → docked → auto-hide → off.
    pub fn cycle_sidebar(&mut self, side: Sidebar) {
        let next = self.sidebar_mode(side).next();
        self.set_sidebar_mode(side, next);
    }

    /// The chord's and the header's close: what is on screen goes off, what is off comes on.
    pub fn toggle_sidebar(&mut self, side: Sidebar) {
        let next = self.sidebar_mode(side).toggled();
        self.set_sidebar_mode(side, next);
    }
}

/// One sidebar's place and pose for one frame.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
    /// The rect the sidebar occupies when it is fully out.
    pub rect: Rect,
    /// The hot edge that wakes it — `None` for a docked sidebar, which needs no waking.
    pub band: Option<Rect>,
    /// Whether the bar is out (docked bars always are).
    pub revealed: bool,
    /// Whether the pointer is in the hot edge right now — the marker's brightness.
    pub armed: bool,
    /// The slide's progress: 0.0 tucked away, 1.0 fully out.
    pub frac: f32,
}

impl Slot {
    fn docked(rect: Rect) -> Self {
        Self {
            rect,
            band: None,
            revealed: true,
            armed: false,
            frac: 1.0,
        }
    }

    fn hidden(rect: Rect, band: Rect) -> Self {
        Self {
            rect,
            band: Some(band),
            revealed: false,
            armed: false,
            frac: 0.0,
        }
    }

    /// `true` for the auto-hidden case, which is the only one that floats.
    #[must_use]
    pub fn is_floating(&self) -> bool {
        self.band.is_some()
    }

    /// How far the floating bar is still tucked into the edge it hides behind, in points.
    #[must_use]
    pub fn tuck(&self) -> f32 {
        (1.0 - self.frac.clamp(0.0, 1.0)) * self.rect.width()
    }
}

/// The three modes, lifted out of [`AppModel`] so that one frame's decision owns them: the plan is a
/// function of values this small, and the shell can hand it over without holding the app borrowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes([SidebarMode; 3]);

impl Modes {
    /// Read the three modes.
    #[must_use]
    pub fn of(model: &AppModel) -> Self {
        Self([
            model.log_panel.mode,
            model.right_drawer.mode,
            model.left_drawer.mode,
        ])
    }

    /// The mode of one sidebar.
    #[must_use]
    pub fn get(&self, side: Sidebar) -> SidebarMode {
        self.0[side.index()]
    }
}

/// Everything the reveal decision needs besides the pointer.
#[derive(Clone, Copy, Debug)]
pub struct Decision {
    /// The modes, lifted out of the model ([`Modes::of`]).
    pub modes: Modes,
    /// The hot edge, grace, and slide time (`config.json`'s `autoHide`).
    pub cfg: AutoHideConfig,
    /// The widths.
    pub tokens: Tokens,
    /// The anchor of the context menu that is open, if any: a menu raised from inside a revealed bar
    /// holds that bar open while the pointer is over the menu, which is outside the bar.
    pub menu: Option<Pos2>,
    /// A modal dialog owns the frame: nothing slides out from behind it.
    pub locked: bool,
}

/// The x boundary each edge's content starts at, as the walk takes the docked widths off.
#[derive(Clone, Copy, Debug)]
struct Edges {
    left: f32,
    right: f32,
}

impl Edges {
    /// Take `w` points off the sidebar's edge.
    fn take(&mut self, side: Sidebar, w: f32) {
        if side.is_left() {
            self.left += w;
        } else {
            self.right -= w;
        }
    }

    /// The rect a `w`-wide `side` occupies, hanging off its edge's current boundary and spanning the
    /// frame's height — which is what the docked `Panel`s do, having been added above the status bar.
    fn slot(self, side: Sidebar, screen: Rect, w: f32) -> Rect {
        let x = if side.is_left() {
            self.left
        } else {
            self.right - w
        };
        Rect::from_min_max(
            Pos2::new(x.round(), screen.min.y),
            Pos2::new((x + w).round(), screen.max.y),
        )
    }

    /// The hot edge: the [`AutoHideConfig::trigger_width`] points of the bar's own rect that lie
    /// against the boundary it hides behind.
    fn band(self, side: Sidebar, rect: Rect, trigger: f32) -> Rect {
        let trigger = trigger.max(0.0);
        if side.is_left() {
            Rect::from_min_max(rect.min, Pos2::new(rect.min.x + trigger, rect.max.y))
        } else {
            Rect::from_min_max(Pos2::new(rect.max.x - trigger, rect.min.y), rect.max)
        }
    }
}

/// The frame's auto-hidden sidebars: what is out, how far, and where the markers are.
#[derive(Clone, Debug, Default)]
pub struct Sidebars {
    /// Last frame's answer, which is the hysteresis's other half.
    revealed: BTreeMap<Sidebar, bool>,
    /// Last frame's modes, so the frame a bar *becomes* auto-hidden counts as one it was already out
    /// in: cycling a docked bar from its own header would otherwise tuck it away under the pointer that
    /// just clicked, and the lamp would vanish mid-click.
    last: Modes,
    /// This frame's plan, kept so the drawing pass and a test read the same geometry.
    slots: BTreeMap<Sidebar, Slot>,
}

impl Sidebars {
    /// One frame of the decision: plan the rects, ask the pointer, and drive the slides.
    ///
    /// Called from [`ZenApp::logic`], which runs before [`ZenApp::ui`]; the animation it starts asks
    /// for the repaints that finish it, so a slide never stalls between events.
    pub fn tick(&mut self, ctx: &Context, d: &Decision) {
        let screen = ctx.viewport_rect();
        let pointer = ctx.input(|i| {
            // A drag still has a position — dropping a file onto a hidden Places row is most of what
            // an auto-hidden drawer is *for*, so the pointer counts while a button is held down.
            i.pointer.hover_pos().or_else(|| i.pointer.interact_pos())
        });
        self.slots = plan(&d.modes, screen, &d.cfg, d.tokens);
        // A bar that is no longer auto-hidden has no answer to remember: coming back to the state
        // must start from tucked-away, not from wherever the last frame left it.
        self.revealed
            .retain(|side, _| d.modes.get(*side) == SidebarMode::AutoHide);
        for (side, slot) in &mut self.slots {
            let Some(band) = slot.band else {
                continue; // docked: nothing to decide, and nothing to animate.
            };
            let grace = slot.rect.expand(d.cfg.grace);
            let inside = pointer.is_some_and(|at| grace.contains(at))
                || d.menu.is_some_and(|at| grace.contains(at));
            let armed = pointer.is_some_and(|at| band.contains(at));
            let was = self
                .revealed
                .get(side)
                .copied()
                .unwrap_or(self.last.get(*side) == SidebarMode::On);
            let revealed = !d.locked && if was { inside } else { armed };
            self.revealed.insert(*side, revealed);
            slot.revealed = revealed;
            slot.armed = armed;
            slot.frac =
                ctx.animate_value_with_time(side.anim_id(), f32::from(revealed), d.cfg.slide_time);
        }
        self.last = d.modes;
    }

    /// The frame's plan, for the drawing pass and the tests.
    #[must_use]
    pub fn slot(&self, side: Sidebar) -> Option<Slot> {
        self.slots.get(&side).copied()
    }

    /// `true` when the sidebar is out — docked, or auto-hidden and revealed (or still sliding).
    #[must_use]
    pub fn is_out(&self, side: Sidebar) -> bool {
        self.slots.get(&side).is_some_and(|slot| slot.revealed)
    }

    /// Where to draw a floating bar: `Some((rect, tuck))` when it is auto-hidden with something on
    /// screen. `tuck` is how far it is still inside the edge it hides behind. A bar that is fully
    /// tucked away is *not* drawn: there is no pixel of it to paint, and a whole drawer's worth of
    /// layout per frame for nothing would show up in the frame budget.
    #[must_use]
    pub fn floating(&self, side: Sidebar) -> Option<(Rect, f32)> {
        let slot = self.slots.get(&side)?;
        (slot.is_floating() && 0.0 < slot.frac).then_some((slot.rect, slot.tuck()))
    }

    /// Paint the amber markers that say where a hiding bar's edge is. Nothing is drawn for a bar that
    /// is fully out — its own border is the marker then.
    pub fn paint_markers(&self, ctx: &Context, tokens: Tokens) {
        let painter = ctx.layer_painter(LayerId::new(Order::Middle, Id::unique(Sidebar::MARKERS)));
        for (side, slot) in &self.slots {
            if !slot.is_floating() || 0.99 < slot.frac {
                continue;
            }
            let x = if side.is_left() {
                slot.rect.min.x + 0.5
            } else {
                slot.rect.max.x - 0.5
            };
            let colour = if slot.armed || 0.01 < slot.frac {
                tokens.autohide_edge_hot
            } else {
                tokens.autohide_edge
            };
            painter.vline(x, slot.rect.y_range(), Stroke::new(1.0, colour));
        }
    }
}

/// Where every shown sidebar sits this frame: the docked ones take their edge first, then the hidden
/// ones stack inward from where the content starts, holding nothing.
fn plan(
    modes: &Modes,
    screen: Rect,
    cfg: &AutoHideConfig,
    tokens: Tokens,
) -> BTreeMap<Sidebar, Slot> {
    let mut docked = Edges {
        left: screen.min.x,
        right: screen.max.x,
    };
    let mut slots = BTreeMap::new();
    for side in Sidebar::WALK {
        if modes.get(side).is_docked() {
            let w = side.width(&tokens);
            let rect = docked.slot(side, screen, w);
            docked.take(side, w);
            slots.insert(side, Slot::docked(rect));
        }
    }
    let mut floating = docked;
    for side in Sidebar::WALK {
        if modes.get(side) != SidebarMode::AutoHide {
            continue;
        }
        let w = side.width(&tokens);
        let rect = floating.slot(side, screen, w);
        let band = floating.band(side, rect, cfg.trigger_width);
        floating.take(side, w);
        slots.insert(side, Slot::hidden(rect, band));
    }
    slots
}

/// The two utility buttons every sidebar header shares, laid out right-to-left — so call this from a
/// right-to-left row, the close button allocated first and taking the corner:
///
/// * **close** — the log panel's `×`, now on the two drawers too, so all three headers answer the same
///   question in the same place. It goes to `Off` from any state, docked or auto-hidden.
/// * the **state lamp** — the ribbon's cycle button a second time: the bar's own icon, the same colour
///   for the same state, the same click. It is the fastest way to say *keep this one docked* from the
///   one place a floating bar makes you look.
///
/// The accessible names extend the ribbon's (`"places"` → `"places state"`, `"close places"`) because
/// a test or a screen reader must be able to tell the two controls apart; kittest's label query is
/// exact, so an extension is enough to keep the ribbon's own name unique.
pub fn header_buttons(ui: &mut Ui, app: &mut ZenApp, side: Sidebar, tokens: &Tokens) {
    let mode = side.mode(&app.model);
    let close = nav_bar::icon_button_state(
        ui,
        tokens,
        "close",
        &format!("Close {}", side.label()),
        None,
        None,
        Some(&format!("close {}", side.key())),
    );
    let lamp = nav_bar::icon_button_state(
        ui,
        tokens,
        side.icon(),
        &format!("{}: {} — click to cycle", side.label(), mode.label()),
        Some(mode),
        Sidebar::lamp(mode, tokens),
        Some(&format!("{} state", side.key())),
    );
    if close.clicked() {
        app.close_sidebar(side);
    }
    if lamp.clicked() {
        app.cycle_sidebar(side);
    }
}

impl ZenApp {
    /// The ribbon's cycle button: off → docked → auto-hide → off. One verb for the three bars, so the
    /// bookkeeping a bar needs the frame it comes on screen is done once, not in three panels.
    pub fn cycle_sidebar(&mut self, side: Sidebar) {
        self.model.cycle_sidebar(side);
        self.sidebar_arrived(side);
    }

    /// The chord, and the header's close button: what is on screen goes off, what is off comes on.
    pub fn toggle_sidebar(&mut self, side: Sidebar) {
        self.model.toggle_sidebar(side);
        self.sidebar_arrived(side);
    }

    /// The header's `×`: the bar is gone, whichever state it was in.
    pub fn close_sidebar(&mut self, side: Sidebar) {
        self.model.set_sidebar_mode(side, SidebarMode::Off);
    }

    /// The one thing a bar that just came on screen needs: the undo log re-queries, because its rows
    /// were not being refreshed while it was hidden.
    fn sidebar_arrived(&mut self, side: Sidebar) {
        if side == Sidebar::History && side.mode(&self.model).is_shown() {
            self.log.mark_dirty();
        }
    }

    /// Draw the auto-hidden bars that have something on screen: a floating frame at the rect the
    /// sidebar would dock at, held back from it by whatever the slide has not covered yet, and clipped
    /// to it — so the bar comes out of the edge it hides behind instead of fading in over the listing.
    ///
    /// Called after the central panel and before the menus, which is what keeps a context menu, a
    /// tooltip and a toast above a bar that is floating under them.
    pub fn show_sidebar_floats(&mut self, ctx: &Context, tokens: Tokens) {
        let mut jobs = Vec::new();
        for side in Sidebar::WALK {
            if let Some((rect, tuck)) = self.sidebars.floating(side) {
                jobs.push((side, rect, tuck));
            }
        }
        for (side, rect, tuck) in jobs {
            // Tucked away means tucked *into the edge*: the content starts out beyond its own rect and
            // is pulled into it, which is the direction the marker says the bar lives.
            let at = if side.is_left() {
                rect.min - Vec2::new(tuck, 0.0)
            } else {
                rect.min + Vec2::new(tuck, 0.0)
            };
            let id = side.anim_id().with("float");
            let size = rect.size();
            let _ = egui::Area::new(id)
                .order(Order::Middle)
                .movable(false)
                .constrain(false)
                .fade_in(false)
                .default_size(size)
                .fixed_pos(at)
                .show(ctx, |ui| {
                    // Nothing paints outside the docked rect: the slide *is* the clip, which is how the
                    // fork's own collapsing panel does it (`containers/panel.rs`).
                    ui.shrink_clip_rect(rect);
                    // The bar's own space, claimed before its rows: a click that lands on the padding
                    // of a floating drawer belongs to the drawer, not to the listing underneath it.
                    let _ = ui.interact(
                        Rect::from_min_size(at, size),
                        id.with("surface"),
                        Sense::click(),
                    );
                    let _ = egui::Frame::new()
                        .fill(tokens.autohide_float_bg)
                        .stroke(Stroke::new(1.0, tokens.border))
                        .shadow(Shadow {
                            offset: [0, tokens.menu_shadow_offset_y],
                            blur: tokens.menu_shadow_blur,
                            spread: 0,
                            color: tokens.menu_shadow,
                        })
                        .inner_margin(0)
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
                                match side {
                                    Sidebar::History => action_log::show(self, ui),
                                    Sidebar::Actions => side_panel::show_right(self, ui),
                                    Sidebar::Places => side_panel::show_left(self, ui),
                                }
                            });
                        });
                });
        }
    }
}

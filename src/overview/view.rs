//! Native projection of the overview: one borderless, non-activating panel
//! per display above everything, holding a Core Animation layer tree.
//!
//! ```text
//! panel
//! └─ root
//!    ├─ backdrop                   the wallpaper, blurred (opaque throughout)
//!    ├─ tint                       opacity 0 → 1
//!    ├─ container                  vertical scroll
//!    │  ├─ row viewports           each row's "screen": wallpaper + fading bar
//!    │  ├─ row pans                horizontal pan of each row's tiled cards
//!    │  └─ row labels              workspace badges above every row
//!    └─ floating cards             pinned top-right shelf, above every row
//! ```
//!
//! Every animated layer keeps fixed bounds and moves by `position` plus
//! `transform.scale`, which the compositor applies without re-rasterising
//! (animating `bounds` on rounded, masked, image-backed layers forces a
//! redraw per frame and drops frames). Discrete transitions are
//! `CASpringAnimation`s on the render server; gesture scrubbing sets the
//! model values directly with implicit actions disabled.
//!
//! Window contents start as static snapshots from `CGWindowListCreateImage`
//! (instant, cached between opens); `ScreenCaptureKit` streams then replace
//! them with the live windows (see `live.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSEventModifierFlags, NSPanel, NSScreen,
    NSScreenSaverWindowLevel, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{CALayer, CATransaction, kCAGravityResize, kCAGravityResizeAspectFill};
use tracing::{debug, warn};

use super::capture::{
    BACKDROP_BLUR, Landed, SendImage, Shot, app_icon, desktop_picture, ns_screen, spawn_shots,
};
pub use super::capture::{WindowServerInfo, window_server_info};
use super::layers::{
    Animated, CARD_RADIUS, SearchBar, SearchLabel, add_tile, color, fade_key, fade_out_at_end,
    row_label, row_label_rect, safe_lerp, search_bar, set_contents,
};
use super::live::{Live, Wanted};
use super::{DisplayLayout, Rect, Spring};
use crate::events::{Event, EventSender, KeyModifiers};
use crate::platform::Pid;

/// Where a capture's image goes once it lands.
struct Target {
    layers: Vec<Retained<CALayer>>,
    /// Drop the placeholder colour (cards) once the image is in.
    clear_background: bool,
    /// Needed before the panels are shown (the active row's windows, the
    /// wallpaper, the menu bar): without them the overlay wouldn't match
    /// the real screen it covers.
    gate: bool,
    /// Key in [`OverviewManager::cache`], and the log name.
    key: String,
    /// The window a card shows; a late snapshot doesn't cover it once its
    /// live stream is running.
    window_id: Option<i32>,
}

/// How long the panels wait for gating captures before showing anyway.
const REVEAL_TIMEOUT: Duration = Duration::from_millis(250);

// ── Click / key / scroll forwarding view ────────────────────────────────

struct OverviewViewIvars {
    sender: EventSender,
    /// Display origin in absolute CG coordinates.
    origin: (f64, f64),
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewView"]
    #[ivars = OverviewViewIvars]
    struct OverviewView;

    impl OverviewView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.cg_point(event);
            _ = self.ivars().sender.send(Event::OverviewClick { point });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let sender = &self.ivars().sender;
            let code = event.keyCode();
            let flags = event.modifierFlags();
            let modifiers = KeyModifiers {
                shift: flags.contains(NSEventModifierFlags::Shift),
                command: flags.contains(NSEventModifierFlags::Command),
                control: flags.contains(NSEventModifierFlags::Control),
                option: flags.contains(NSEventModifierFlags::Option),
            };
            if !modifiers.any()
                && let Some(overview_event) = Event::from_overview_keycode(code)
            {
                _ = sender.send(overview_event);
            } else {
                let text = event
                    .characters()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                _ = sender.send(Event::OverviewKey {
                    code,
                    text,
                    modifiers,
                });
            }
        }
    }
);

impl OverviewView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        sender: EventSender,
        origin: (f64, f64),
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OverviewViewIvars { sender, origin });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn cg_point(&self, event: &NSEvent) -> CGPoint {
        let local = event.locationInWindow();
        let height = self.bounds().size.height;
        let (ox, oy) = self.ivars().origin;
        CGPoint::new(ox + local.x, oy + (height - local.y))
    }
}

define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewPanel"]
    struct OverviewPanel;

    impl OverviewPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }
    }
);

// ── Panels ──────────────────────────────────────────────────────────────

struct Card {
    animated: Animated,
    /// Carries the focus ring when no search selection does.
    focused: bool,
    /// App name and title with the search's matches, made on first use.
    search_label: Option<SearchLabel>,
    /// The window's snapshot.
    content: Retained<CALayer>,
    window_id: i32,
    /// The row whose `pan` layer holds the card; `None` on the floating shelf.
    row: Option<usize>,
    /// On the active row (or floating shelf): captured at full resolution, before showing.
    best: bool,
    /// Capture order (lower first), see [`Rank`].
    rank: Rank,
}

impl Card {
    fn update_ring(&self, selected: Option<i32>) {
        self.animated
            .show_ring(selected.map_or(self.focused, |id| id == self.window_id));
    }

    /// Moves the card to `row`'s `pan` layer when its window changed row,
    /// shifting `overview` by the difference between the old and new rows'
    /// settled pans so the subsequent `morph` starts from the same screen `x`.
    fn follow_row(&mut self, row: Option<usize>, rows: &[RowLayers], old_pans: &[f64]) {
        if self.row != row
            && let Some(new_row) = row
            && let Some(target) = rows.get(new_row)
        {
            if let Some(old_row) = self.row
                && let (Some(&old_pan), Some(&new_pan)) =
                    (old_pans.get(old_row), old_pans.get(new_row))
            {
                let pan_shift = old_pan - new_pan;
                if pan_shift.abs() > f64::EPSILON {
                    self.animated.overview = self.animated.overview.offset(pan_shift, 0.0);
                    self.animated.set(1.0);
                }
            }
            target.pan.layer.addSublayer(&self.animated.layer);
            self.row = row;
        }
    }

    fn shot(&self) -> Shot {
        Shot::Window {
            id: self.window_id,
            best: self.best,
        }
    }
}

/// Capture order, most important first. The focused window and the ones
/// next to it are what the eye is on as the overview opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Focused,
    Neighbour,
    /// A floating window on the active row: few, on top, and in view.
    Floating,
    Screen,
    Row,
    Backdrop,
    Hidden,
}

impl Rank {
    /// A card's rank from its row and its distance (in tiled columns) to
    /// the focused window; `None` when the row has no focused window.
    fn of_card(active: bool, focused: bool, floating: bool, distance: Option<usize>) -> Self {
        match (active, focused, distance) {
            (false, ..) => Self::Hidden,
            (true, true, _) | (true, _, Some(0)) => Self::Focused,
            (true, _, Some(1)) => Self::Neighbour,
            _ if floating => Self::Floating,
            _ => Self::Row,
        }
    }

    /// Captured fresh before showing even when a cached image exists.
    fn wants_fresh(self) -> bool {
        matches!(self, Self::Focused | Self::Neighbour)
    }
}

struct RowLayers {
    /// Virtual workspace index baked into `label` when this row was built.
    virtual_index: u32,
    viewport: Animated,
    /// The menu bar inside the row's screen: there at the start so the
    /// overlay matches the real screen, gone once open.
    bar: Option<Animated>,
    pan: Animated,
    /// The workspace's name above the row, shown once open.
    label: Animated,
}

/// Stacks row sublayers on `container` in three passes — viewports, then pans,
/// then labels — so a card sliding upward into an earlier row isn't clipped by
/// a lower row's wallpaper while in flight.
fn stack_row_layers(container: &CALayer, rows: &[RowLayers]) {
    for row in rows {
        container.addSublayer(&row.viewport.layer);
    }
    for row in rows {
        container.addSublayer(&row.pan.layer);
    }
    for row in rows {
        container.addSublayer(&row.label.layer);
    }
}

struct Panel {
    window: Retained<OverviewPanel>,
    window_number: i32,
    /// Parent of every layer below; faded out as a close lands.
    root: Retained<CALayer>,
    backdrop: Animated,
    tint: Animated,
    container: Animated,
    rows: Vec<RowLayers>,
    cards: Vec<Card>,
    /// The search field (`/`), hidden unless searching.
    search: SearchBar,
    /// The display's backing scale (pixels per point).
    scale: f64,
}

impl Panel {
    fn layers(&self) -> impl Iterator<Item = &Animated> {
        [&self.backdrop, &self.tint, &self.container]
            .into_iter()
            .chain(self.rows.iter().flat_map(|row| {
                [
                    Some(&row.viewport),
                    row.bar.as_ref(),
                    Some(&row.pan),
                    Some(&row.label),
                ]
                .into_iter()
                .flatten()
            }))
            .chain(self.cards.iter().map(|card| &card.animated))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnimationState {
    Cleared,
    Active,
}

pub struct OverviewManager {
    mtm: MainThreadMarker,
    sender: EventSender,
    panels: Vec<Panel>,
    generation: u64,
    /// Identifies the current build's captures; results of older builds
    /// are dropped.
    batch: u64,
    targets: Vec<Option<Target>>,
    /// Captures of this batch not landed yet, and how many of them gate.
    outstanding: usize,
    gates: usize,
    /// Set while the built panels wait (ordered out) for their gating
    /// captures; see [`REVEAL_TIMEOUT`].
    reveal_since: Option<Instant>,
    /// Panels of a previous build, kept on screen until the new ones show.
    retired: Vec<Panel>,
    /// Torn down and off the screen, waiting to be freed.
    discarded: Vec<Panel>,
    tx: Sender<Landed>,
    rx: Receiver<Landed>,
    /// `batch`, shared with the capture workers so stale ones stop.
    current_batch: Arc<AtomicU64>,
    /// When the current batch was started, for the capture timing log.
    batch_started: Instant,
    /// The last image of everything captured ("window 42", "wallpaper 7",
    /// "menu bar 0,0"). A build shows these straight away, so the overview
    /// appears at once and the fresh captures fade in over them.
    cache: HashMap<String, CFRetained<CGImage>>,
    live: Live,
    /// Per panel: the windows whose cards are (nearly) on screen.
    visible: Vec<HashSet<i32>>,
    /// Upper bound on live streams, most important first (see [`Rank`]);
    /// each costs GPU time and memory while the overview is up. Config
    /// `overview.live_previews`.
    max_live: usize,
    /// Cards stream while on screen in the overview, or within this
    /// fraction of a display height of it; streams start and stop as cards
    /// scroll in and out. Config `overview.live_margin`.
    live_margin: f64,
    /// The focus/selection ring: colour and width when fully open.
    ring_color: (f64, f64, f64),
    ring_width: f64,
    /// Space between a card and its ring, in points when fully open.
    ring_gap: f64,
    /// When to bring the live streams in line with what's visible, once a
    /// scroll has rested; see [`LIVE_SETTLE`].
    live_due: Option<Instant>,
    /// Whether `ScreenCaptureKit` streams have been started for the current
    /// build. Touch-down prebuilds stay at `progress == 0.0` so a cancelled
    /// touch or 4-finger Space swipe never flashes macOS's recording dot.
    live_synced: bool,
    /// Whether windows are captured at all (screen recording permission).
    /// Without it nothing is captured or streamed: cards are tiles with the
    /// app icon and title, the wallpaper comes from the desktop picture
    /// file, and the overview fades in instead of starting from the screen.
    previews: bool,
    /// App icons by process id, for the tiles.
    icons: HashMap<Pid, Option<CFRetained<CGImage>>>,
    /// The search being shown, re-applied to every build.
    search: Option<SearchView>,
    /// The window the keyboard selection rings, instead of the focused one.
    selected: Option<i32>,
    /// Whether the revealed overview panels should take `AppKit` key focus
    /// (false during touch-down prebuilds and closing animations).
    wants_key: bool,
    /// Whether any Core Animation transitions are currently attached to panels.
    animations: AnimationState,
}

/// What the window search shows: the query in the search field, and the
/// matching cards at full strength (the others dimmed).
pub struct SearchView {
    pub query: String,
    pub matched: HashSet<i32>,
    /// What each matching card spells out, by window id.
    pub labels: HashMap<i32, CardMatch>,
}

/// A matching window's app name and title, and the characters of each the
/// query matched (highlighted on its card).
pub struct CardMatch {
    pub app: Arc<str>,
    pub title: Arc<str>,
    pub app_hits: Vec<usize>,
    pub title_hits: Vec<usize>,
}

/// How long scrolling has to rest before the live streams follow it: while
/// it goes on, the running ones keep streaming instead of stopping and
/// starting as cards pass the edge.
const LIVE_SETTLE: Duration = Duration::from_millis(150);

/// Where the wallpaper and the menu bar go in one panel, filled in when
/// their captures land.
struct Screen {
    wallpaper: Vec<Retained<CALayer>>,
    /// Layers showing the wallpaper as heavily blurred as the backdrop.
    backdrop: Vec<Retained<CALayer>>,
    menubar: Vec<Retained<CALayer>>,
    /// Menu bar height, if the display has one.
    menubar_height: Option<f64>,
}

/// One display to show: its absolute CG bounds and the computed layout.
/// When rebuilding while settled in Fit-All, `layout` carries the Normal
/// layout (used as the sizing reference for corners, focus rings, tiles, and
/// labels) and `fit_layout` supplies the active Fit-All open frames.
pub struct DisplayScene<'a, K> {
    pub display_id: u32,
    pub cg_bounds: Rect,
    pub layout: &'a DisplayLayout<K>,
    pub fit_layout: Option<&'a DisplayLayout<K>>,
}

fn zoom_start(rest: &Rect, open: &Rect, open_from: f64) -> Rect {
    if open_from < 1.0 {
        safe_lerp(rest, open, open_from)
    } else {
        *open
    }
}

fn effective_open_progress(open_from: f64, zoom_t: f64) -> f64 {
    (open_from + (1.0 - open_from) * zoom_t).clamp(0.0, 1.0)
}

fn apply_fit_stage<K>(panel: &mut Panel, fit: &DisplayLayout<K>) {
    panel.container.overview = container_frames(fit).1;
    for (row, strip) in panel.rows.iter_mut().zip(&fit.strips) {
        row.viewport.overview = strip.viewport_overview;
        row.pan.overview = pan_frames(fit.size, strip.shown_pan()).1;
        let label = row_label_rect(&strip.label, row.label.base);
        row.label.rest = label;
        row.label.overview = label;
    }
    for (card, (w, _, best, rank)) in panel.cards.iter_mut().zip(cards_of(fit)) {
        card.best = best;
        card.rank = rank;
        card.animated.overview = w.overview;
    }
}

struct ZoomLayerFrames {
    /// Current interpolated frame at `(zoom_t, open_from)`.
    mid: Rect,
    /// Target open frame in the Normal stage (`zoom_t = 0.0`).
    normal: Rect,
    /// Target open frame in the Fit-All stage (`zoom_t = 1.0`).
    fit: Rect,
    /// Rest frame to close back to (`label` closes in place to `mid`).
    close_to: Rect,
    /// True for static full-screen chrome (`backdrop`, `tint`, `bar`) whose
    /// frame only depends on `open_from` and needs no zoom tween once open.
    open_only: bool,
    /// True for row labels whose `rest` tracks the settled target label rect.
    is_label: bool,
}

impl ZoomLayerFrames {
    fn open_only(layer: &Animated, eff_p: f64) -> Self {
        Self {
            mid: layer.frame(eff_p),
            normal: layer.overview,
            fit: layer.overview,
            close_to: layer.rest,
            open_only: true,
            is_label: false,
        }
    }

    fn zoomed(
        layer: &Animated,
        rest: &Rect,
        normal: Rect,
        fit: Rect,
        open_from: f64,
        zoom_t: f64,
    ) -> Self {
        Self {
            mid: safe_lerp(&zoom_start(rest, &normal, open_from), &fit, zoom_t),
            normal,
            fit,
            close_to: layer.rest,
            open_only: false,
            is_label: false,
        }
    }

    fn label(normal: Rect, fit: Rect, zoom_t: f64) -> Self {
        let mid = safe_lerp(&normal, &fit, zoom_t);
        Self {
            mid,
            normal,
            fit,
            close_to: mid,
            open_only: false,
            is_label: true,
        }
    }
}

fn for_each_zoom_layer_mut<K>(
    panel: &mut Panel,
    normal: &DisplayLayout<K>,
    fit: &DisplayLayout<K>,
    zoom_t: f64,
    open_from: f64,
    mut visit: impl FnMut(&mut Animated, ZoomLayerFrames),
) {
    let eff_p = effective_open_progress(open_from, zoom_t);
    for layer in [&mut panel.backdrop, &mut panel.tint] {
        let frames = ZoomLayerFrames::open_only(layer, eff_p);
        visit(layer, frames);
    }

    let (c_rest, c_a) = container_frames(normal);
    let c_b = container_frames(fit).1;
    let frames = ZoomLayerFrames::zoomed(&panel.container, &c_rest, c_a, c_b, open_from, zoom_t);
    visit(&mut panel.container, frames);

    for (row, (s_a, s_b)) in panel
        .rows
        .iter_mut()
        .zip(normal.strips.iter().zip(&fit.strips))
    {
        let frames = ZoomLayerFrames::zoomed(
            &row.viewport,
            &s_a.viewport_rest,
            s_a.viewport_overview,
            s_b.viewport_overview,
            open_from,
            zoom_t,
        );
        visit(&mut row.viewport, frames);
        if let Some(bar) = &mut row.bar {
            let frames = ZoomLayerFrames::open_only(bar, eff_p);
            visit(bar, frames);
        }
        let (p_rest, p_a) = pan_frames(normal.size, s_a.shown_pan());
        let p_b = pan_frames(fit.size, s_b.shown_pan()).1;
        let frames = ZoomLayerFrames::zoomed(&row.pan, &p_rest, p_a, p_b, open_from, zoom_t);
        visit(&mut row.pan, frames);
        let l_a = row_label_rect(&s_a.label, row.label.base);
        let l_b = row_label_rect(&s_b.label, row.label.base);
        visit(&mut row.label, ZoomLayerFrames::label(l_a, l_b, zoom_t));
    }

    for (card, ((w_a, ..), (w_b, ..))) in panel
        .cards
        .iter_mut()
        .zip(cards_of(normal).zip(cards_of(fit)))
    {
        let frames = ZoomLayerFrames::zoomed(
            &card.animated,
            &w_a.rest,
            w_a.overview,
            w_b.overview,
            open_from,
            zoom_t,
        );
        visit(&mut card.animated, frames);
    }
}

fn animate_panel_zoom<K>(
    panel: &mut Panel,
    normal: &DisplayLayout<K>,
    fit: &DisplayLayout<K>,
    spring: &Spring,
    open_from: f64,
    shown: f64,
) {
    let target_fit = spring.to >= 0.5;
    let from_t = spring.from;
    let from_p = effective_open_progress(open_from, from_t);
    for (card, ((_, _, best_a, rank_a), (_, _, best_b, rank_b))) in panel
        .cards
        .iter_mut()
        .zip(cards_of(normal).zip(cards_of(fit)))
    {
        (card.best, card.rank) = if target_fit {
            (best_b, rank_b)
        } else {
            (best_a, rank_a)
        };
    }
    for_each_zoom_layer_mut(panel, normal, fit, from_t, open_from, |layer, f| {
        if f.open_only && from_p >= 1.0 {
            return;
        }
        let target = if target_fit { f.fit } else { f.normal };
        if f.is_label {
            layer.rest = target;
        }
        layer.animate_between(&f.mid, &target, target, from_p, spring, shown);
    });
    panel.root.removeAnimationForKey(fade_key());
}

/// What a card shows when windows can't be captured (no screen recording
/// permission): the window's title and its app's icon.
pub struct CardLabel {
    pub title: String,
    pub pid: Option<Pid>,
}

fn container_frames<K>(layout: &DisplayLayout<K>) -> (Rect, Rect) {
    let full = Rect::new(0.0, 0.0, layout.size.0, layout.size.1);
    (full, full.offset(0.0, -layout.shown_scroll()))
}

fn pan_frames(size: (f64, f64), pan: f64) -> (Rect, Rect) {
    let full = Rect::new(0.0, 0.0, size.0, size.1);
    (full, full.offset(pan, 0.0))
}

/// Picks at most `max` items from per-display lists so every display gets
/// its share: each display's best item first (by rank), then each one's
/// second best, and so on.
fn share<T>(per_display: impl Iterator<Item = Vec<(Rank, T)>>, max: usize) -> Vec<T> {
    let mut picked: Vec<_> = per_display
        .enumerate()
        .flat_map(|(display, mut items)| {
            items.sort_by_key(|(rank, _)| *rank);
            items
                .into_iter()
                .enumerate()
                .map(move |(turn, (rank, item))| (turn, rank, display, item))
        })
        .collect();
    picked.sort_by_key(|(turn, rank, display, _)| (*turn, *rank, *display));
    picked
        .into_iter()
        .take(max)
        .map(|(.., item)| item)
        .collect()
}

fn visible_set<K>(layout: &DisplayLayout<K>, margin: f64) -> HashSet<i32> {
    super::visible_windows(layout, layout.size.1 * margin)
        .into_iter()
        .collect()
}

fn strip_cards<K>(
    row: usize,
    strip: &super::StripPlacement<K>,
) -> impl Iterator<Item = (&super::WindowPlacement<K>, Option<usize>, bool, Rank)> {
    let focus = strip.windows.iter().position(|w| w.focused);
    strip.windows.iter().enumerate().map(move |(col, window)| {
        let distance = focus.map(|f| f.abs_diff(col));
        let rank = Rank::of_card(strip.active, window.focused, false, distance);
        (window, Some(row), strip.active, rank)
    })
}

/// Cards in the order the panels hold them: every row's tiled windows,
/// then every floating shelf window (drawn pinned on top), paired with
/// `(row, best, rank)` where `row` is `None` on the floating shelf.
fn cards_of<K>(
    layout: &DisplayLayout<K>,
) -> impl Iterator<Item = (&super::WindowPlacement<K>, Option<usize>, bool, Rank)> {
    layout
        .strips
        .iter()
        .enumerate()
        .flat_map(|(row, strip)| strip_cards(row, strip))
        .chain(
            layout
                .floating
                .iter()
                .map(|w| (w, None, true, Rank::of_card(true, w.focused, true, None))),
        )
}

#[derive(Debug, PartialEq, Eq)]
enum CardOrder {
    /// `cards` already matches [`cards_of`] element-for-element.
    Unchanged,
    /// Destination index in [`cards_of`] for each current slot in `cards`.
    Reorder(Vec<usize>),
}

/// Whether `rows` have the same workspace count and labels as `layout`.
fn rows_match<K>(rows: &[RowLayers], layout: &DisplayLayout<K>) -> bool {
    rows.iter()
        .map(|row| row.virtual_index)
        .eq(layout.strips.iter().map(|strip| strip.virtual_index))
}

/// Plans how to reorder `cards` to match [`cards_of`] without mutating `cards`.
///
/// Takes a zero-allocation fast path when the order is unchanged, and returns
/// `None` if any window was added, removed, moved to another display, or
/// toggled between tiled and floating.
fn plan_card_order<K>(cards: &[Card], layout: &DisplayLayout<K>) -> Option<CardOrder> {
    if cards
        .iter()
        .map(|c| (c.window_id, c.row.is_none()))
        .eq(cards_of(layout).map(|(w, row, ..)| (w.window_id, row.is_none())))
    {
        return Some(CardOrder::Unchanged);
    }
    let mut places = HashMap::with_capacity(cards.len());
    let mut layout_count = 0usize;
    for (place, (window, row, ..)) in cards_of(layout).enumerate() {
        layout_count += 1;
        if places
            .insert((window.window_id, row.is_none()), place)
            .is_some()
        {
            return None;
        }
    }
    if cards.len() != layout_count {
        return None;
    }
    let mut targets = Vec::with_capacity(cards.len());
    let mut seen = vec![false; layout_count];
    for card in cards {
        let &place = places.get(&(card.window_id, card.row.is_none()))?;
        if std::mem::replace(&mut seen[place], true) {
            return None;
        }
        targets.push(place);
    }
    Some(CardOrder::Reorder(targets))
}

/// Applies a permutation returned by [`plan_card_order`] in place.
fn apply_card_order(cards: &mut [Card], order: CardOrder) {
    let CardOrder::Reorder(mut targets) = order else {
        return;
    };
    for i in 0..cards.len() {
        while targets[i] != i {
            let dest = targets[i];
            cards.swap(i, dest);
            targets.swap(i, dest);
        }
    }
}

impl OverviewManager {
    pub fn new(mtm: MainThreadMarker, sender: EventSender) -> Self {
        let (tx, rx) = channel();
        let live_sender = sender.clone();
        Self {
            mtm,
            sender,
            panels: Vec::new(),
            generation: 0,
            batch: 0,
            targets: Vec::new(),
            outstanding: 0,
            gates: 0,
            reveal_since: None,
            retired: Vec::new(),
            discarded: Vec::new(),
            tx,
            rx,
            current_batch: Arc::new(AtomicU64::new(0)),
            batch_started: Instant::now(),
            cache: HashMap::new(),
            live: Live::new(mtm, live_sender),
            visible: Vec::new(),
            max_live: 4,
            live_margin: 0.0,
            ring_color: (0.45, 0.65, 1.0),
            ring_width: 2.5,
            ring_gap: 2.0,
            live_due: None,
            live_synced: false,
            previews: true,
            icons: HashMap::new(),
            search: None,
            selected: None,
            wants_key: false,
            animations: AnimationState::Cleared,
        }
    }

    fn focus_panel_if_wanted(&self) {
        if self.wants_key
            && self.reveal_since.is_none()
            && let Some(panel) = self.panels.first()
        {
            panel.window.makeKeyWindow();
        }
    }

    /// Controls whether the revealed overview panel should take `AppKit` key
    /// focus.
    pub fn set_wants_key(&mut self, wants_key: bool) {
        if self.wants_key != wants_key {
            self.wants_key = wants_key;
            self.focus_panel_if_wanted();
        }
    }

    /// Rings `window_id`'s card (`None`: the focused window's again).
    pub fn set_selection(&mut self, window_id: Option<i32>) {
        if self.selected != window_id {
            self.selected = window_id;
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            for card in self.panels.iter().flat_map(|panel| &panel.cards) {
                card.update_ring(window_id);
            }
            CATransaction::commit();
            CATransaction::flush();
        }
    }

    /// Shows `view` (or ends the search with `None`).
    pub fn set_search(&mut self, view: Option<SearchView>) {
        self.search = view;
        self.apply_search();
    }

    fn apply_search(&mut self) {
        CATransaction::begin();
        CATransaction::setAnimationDuration(0.12);
        // Restore undimmed window images before the close spring starts.
        CATransaction::setDisableActions(self.search.is_none());
        for panel in &mut self.panels {
            match &self.search {
                Some(view) => panel.search.show(&view.query, view.matched.len()),
                None => panel.search.hide(),
            }
            for card in &mut panel.cards {
                let dim = self
                    .search
                    .as_ref()
                    .is_some_and(|view| !view.matched.contains(&card.window_id));
                let opacity = if dim { 0.25 } else { 1.0 };
                if (card.content.opacity() - opacity).abs() > f32::EPSILON {
                    card.content.setOpacity(opacity);
                }
                let label = self
                    .search
                    .as_ref()
                    .and_then(|view| view.labels.get(&card.window_id));
                match (label, &mut card.search_label) {
                    (Some(label), Some(layers)) => layers.show(label),
                    (Some(label), None) => {
                        let mut layers =
                            SearchLabel::new(&card.animated, &card.content, panel.scale);
                        layers.show(label);
                        card.search_label = Some(layers);
                    }
                    (None, Some(layers)) => layers.hide(),
                    (None, None) => {}
                }
            }
        }
        CATransaction::commit();
        CATransaction::flush();
    }

    /// Turns window capture on or off (see [`Self::previews`]); applies from
    /// the next build.
    pub fn set_previews(&mut self, on: bool) {
        if self.previews != on {
            debug!(
                "overview: window previews {}",
                if on { "on" } else { "off" }
            );
            // Nothing captured under the other setting shows (a revoked
            // permission); the desktop picture stays cached while off.
            self.cache.clear();
        }
        self.previews = on;
    }

    pub fn previews(&self) -> bool {
        self.previews
    }

    /// Builds the layer trees at `progress` without blocking: every capture
    /// (windows, wallpaper, menu bar) runs on background threads. The panels
    /// are shown once the captures that make them match the real screen
    /// have landed (or after [`REVEAL_TIMEOUT`]); until then the real screen
    /// stays visible. Panels of a previous build stay up until then too, so
    /// a rebuild while open never flashes.
    #[allow(clippy::too_many_lines)]
    pub fn build<K>(
        &mut self,
        scenes: &[DisplayScene<'_, K>],
        info: &WindowServerInfo,
        labels: &HashMap<i32, CardLabel>,
        progress: f64,
    ) {
        let started = Instant::now();
        let old = std::mem::take(&mut self.panels);
        // A build superseding one still waiting: its panels never showed.
        if self.reveal_since.is_none() {
            self.retired.extend(old);
        } else {
            for panel in old {
                panel.window.orderOut(None);
            }
        }
        self.batch += 1;
        self.targets.clear();
        self.outstanding = 0;
        self.gates = 0;
        let primary_h = primary_screen_height(self.mtm);
        let mut jobs: Vec<(Rank, usize, Shot)> = Vec::new();
        self.visible.clear();
        if !self.previews {
            let live_pids: HashSet<Pid> = labels.values().filter_map(|label| label.pid).collect();
            self.icons.retain(|pid, _| live_pids.contains(pid));
            for pid in live_pids {
                self.icons.entry(pid).or_insert_with(|| app_icon(pid));
            }
        }

        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for scene in scenes {
            let b = scene.cg_bounds;
            let at_corner = |f: &Rect| (f.x - b.x).abs() < 1.0 && (f.y - b.y).abs() < 1.0;
            let wallpaper = info.wallpapers.iter().find(|(_, f)| at_corner(f));
            let menubar = info.menubars.iter().find(|(_, f)| at_corner(f));
            if wallpaper.is_none() && self.previews {
                warn!(
                    "overview: no wallpaper found for display at ({}, {})",
                    b.x, b.y
                );
            }
            let mut screen = Screen {
                wallpaper: Vec::new(),
                backdrop: Vec::new(),
                menubar: Vec::new(),
                menubar_height: menubar.map(|(_, f)| f.h),
            };
            let Some(mut panel) = self.build_panel(scene, primary_h, &mut screen, labels) else {
                continue;
            };
            if let Some(fit) = scene.fit_layout {
                apply_fit_stage(&mut panel, fit);
            }
            // Region captures are taken from below everything of ours on
            // this display: the previous build's panel if one is still up,
            // else this (still transparent) panel.
            let below = Some(
                self.retired
                    .get(self.panels.len())
                    .map_or(panel.window_number, |old| old.window_number),
            );
            panel.window.setAlphaValue(0.0);
            panel.window.orderFrontRegardless();
            if let Some((id, _)) = wallpaper.filter(|_| self.previews) {
                let shot = Shot::Window {
                    id: *id,
                    best: true,
                };
                let key = format!("wallpaper {id}");
                let index = self.target(screen.wallpaper, false, true, false, None, &key);
                jobs.push((Rank::Screen, index, shot));
                let shot = Shot::Blurred {
                    id: *id,
                    width: b.w,
                    radius: BACKDROP_BLUR,
                };
                let key = format!("wallpaper {id} blurred");
                let index = self.target(screen.backdrop, false, true, false, None, &key);
                jobs.push((Rank::Backdrop, index, shot));
            } else if let Some(path) = desktop_picture(self.mtm, scene.display_id) {
                // Without the permission (or if no Wallpaper-* window was matched),
                // read the desktop picture file instead of leaving the backdrop blank.
                let shot = Shot::File {
                    path: path.clone(),
                    blur: None,
                };
                let key = format!("desktop picture {path}");
                let index = self.target(screen.wallpaper, false, false, false, None, &key);
                jobs.push((Rank::Screen, index, shot));
                let shot = Shot::File {
                    blur: Some((b.w, BACKDROP_BLUR)),
                    path,
                };
                let key = format!("{key} blurred");
                let index = self.target(screen.backdrop, false, false, false, None, &key);
                jobs.push((Rank::Backdrop, index, shot));
            }
            if let Some((_, rect)) = menubar.filter(|_| self.previews) {
                let shot = Shot::Region { rect: *rect, below };
                let key = format!("menu bar {},{}", rect.x, rect.y);
                let index = self.target(screen.menubar, false, true, false, None, &key);
                jobs.push((Rank::Row, index, shot));
            }
            let previews = self.previews;
            for card in panel.cards.iter().filter(|_| previews) {
                let shot = card.shot();
                let key = format!("window {}", card.window_id);
                let fresh = card.rank.wants_fresh();
                let index = self.target(
                    vec![card.content.clone()],
                    true,
                    card.best,
                    fresh,
                    Some(card.window_id),
                    &key,
                );
                jobs.push((card.rank, index, shot));
            }
            let active_layout = scene.fit_layout.unwrap_or(scene.layout);
            self.visible
                .push(visible_set(active_layout, self.live_margin));
            for layer in panel.layers() {
                layer.set(progress);
            }
            self.panels.push(panel);
        }
        self.animations = AnimationState::Cleared;
        CATransaction::commit();

        // Forget windows that are gone.
        let live: HashSet<&str> = self
            .targets
            .iter()
            .flatten()
            .map(|target| target.key.as_str())
            .collect();
        self.cache.retain(|key, _| live.contains(key.as_str()));

        // Most important first: the focused window and its neighbours, then
        // the screen, the rest of the row, and the hidden rows last.
        self.current_batch.store(self.batch, Ordering::Relaxed);
        self.batch_started = Instant::now();
        jobs.sort_by_key(|(rank, ..)| *rank);
        let queue: Vec<_> = jobs
            .into_iter()
            .map(|(_, index, shot)| (index, shot))
            .collect();
        spawn_shots(
            &self.tx,
            &self.sender,
            &self.current_batch,
            self.batch,
            queue,
        );
        self.reveal_since = Some(Instant::now());
        self.live_due = None;
        self.live_synced = false;
        self.live.invalidate_lookup();
        if self.search.is_some() {
            self.apply_search();
        }
        let built = started.elapsed();
        if progress > 0.0 {
            self.ensure_live_synced();
        }
        let synced = started.elapsed();
        self.poll_captures();
        debug!(
            "overview: build took {:?} (panels {built:?}, live {:?}, captures {:?})",
            started.elapsed(),
            synced.saturating_sub(built),
            started.elapsed().saturating_sub(synced),
        );
    }

    fn target(
        &mut self,
        layers: Vec<Retained<CALayer>>,
        clear: bool,
        gate: bool,
        fresh: bool,
        window_id: Option<i32>,
        key: &str,
    ) -> usize {
        // A cached image goes in now, and then the capture no longer holds
        // the panels back, unless `fresh` asks for the real thing first.
        let cached = self.cache.get(key);
        if let Some(image) = cached {
            apply_target_image(&layers, image, clear);
        }
        let gate = gate && (cached.is_none() || fresh);
        self.outstanding += 1;
        self.gates += usize::from(gate);
        self.targets.push(Some(Target {
            layers,
            clear_background: clear,
            gate,
            key: key.to_owned(),
            window_id,
        }));
        self.targets.len() - 1
    }

    /// Whether a sub-frame deadline (`REVEAL_TIMEOUT` or `LIVE_SETTLE`) needs
    /// `pump_events` to poll on a short timeout. Background captures, live
    /// content queries, and Core Animation springs all wake the event loop
    /// directly via `EventSender`, so they do not need 60 Hz polling.
    pub fn has_pending_deadline(&self) -> bool {
        self.reveal_since.is_some() || self.live_due.is_some()
    }

    /// Whether `overview_tick` still has periodic maintenance to run
    /// (deadlines, freeing torn-down panels, or dropping stopped `SCStream`s
    /// after [`STOP_GRACE`](super::live)).
    pub fn has_pending_tick(&self) -> bool {
        !self.discarded.is_empty() || self.has_pending_deadline() || self.live.has_stopping()
    }

    /// Applies the captures that landed, and shows the panels once they are
    /// ready. Never blocks.
    pub fn poll_captures(&mut self) {
        self.free_discarded();
        if let Some(due) = self.live_due
            && Instant::now() >= due
        {
            self.sync_live();
        }
        self.live.poll();
        let mut landed = false;
        let mut transaction_open = false;
        // Once visible, fresh images cross-fade over the cached ones.
        let visible = self.reveal_since.is_none();
        while let Ok((batch, index, image)) = self.rx.try_recv() {
            if batch != self.batch {
                continue;
            }
            let Some(target) = self.targets.get_mut(index).and_then(Option::take) else {
                continue;
            };
            if !transaction_open {
                CATransaction::begin();
                CATransaction::setDisableActions(!visible);
                CATransaction::setAnimationDuration(0.2);
                transaction_open = true;
            }
            landed = true;
            self.outstanding = self.outstanding.saturating_sub(1);
            if target.gate {
                self.gates = self.gates.saturating_sub(1);
            }
            debug!(
                "overview: {} landed after {:?}",
                target.key,
                self.batch_started.elapsed()
            );
            let Some(SendImage(image)) = image else {
                warn!("overview: no snapshot for {}", target.key);
                continue;
            };
            let live = target.window_id.is_some_and(|id| self.live.is_showing(id));
            if !live {
                apply_target_image(&target.layers, &image, target.clear_background);
            }
            self.cache.insert(target.key, image);
        }
        if transaction_open {
            CATransaction::commit();
        }
        if landed {
            CATransaction::flush();
        }
        if let Some(since) = self.reveal_since
            && (self.gates == 0 || since.elapsed() > REVEAL_TIMEOUT)
        {
            self.reveal_since = None;
            debug!(
                "overview: shown after {:?} ({} captures still pending)",
                since.elapsed(),
                self.gates
            );
            for panel in &self.panels {
                panel.window.setAlphaValue(1.0);
            }
            self.focus_panel_if_wanted();
            for panel in self.retired.drain(..) {
                panel.window.orderOut(None);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn build_panel<K>(
        &self,
        scene: &DisplayScene<'_, K>,
        primary_h: f64,
        screen: &mut Screen,
        labels: &HashMap<i32, CardLabel>,
    ) -> Option<Panel> {
        let mtm = self.mtm;
        let b = scene.cg_bounds;
        let size = (b.w, b.h);
        let layout = scene.layout;
        let cocoa = NSRect::new(
            NSPoint::new(b.x, primary_h - b.y - b.h),
            NSSize::new(b.w, b.h),
        );
        let window: Retained<OverviewPanel> = unsafe {
            msg_send![
                OverviewPanel::alloc(mtm),
                initWithContentRect: cocoa,
                styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setLevel(NSScreenSaverWindowLevel);
        window.setHidesOnDeactivate(false);
        unsafe { window.setReleasedWhenClosed(false) };
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let view = OverviewView::new(
            mtm,
            NSRect::new(NSPoint::new(0.0, 0.0), cocoa.size),
            self.sender.clone(),
            (b.x, b.y),
        );
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        let Some(root) = view.layer() else {
            warn!("overview: content view has no backing layer");
            return None;
        };
        let scale = window.backingScaleFactor();
        #[allow(clippy::cast_possible_truncation)]
        let window_number = window.windowNumber() as i32;

        // Y-down so every rect maps 1:1 onto CG display-local coordinates.
        let flipped = CALayer::new();
        flipped.setGeometryFlipped(true);
        flipped.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(b.w, b.h)));
        root.addSublayer(&flipped);

        let full = Rect::new(0.0, 0.0, b.w, b.h);
        // niri's backdrop: the wallpaper, heavily blurred (pre-rendered, see
        // `blurred`). Opaque from the start: at progress 0 the active row's screen covers
        // it exactly, and as that shrinks the blur is what's revealed — the
        // real windows behind the panel never show through.
        // Without previews nothing matches the real screen at progress 0,
        // so the backdrop and every row fade in (and out) instead.
        let shown_at_rest = if self.previews { 1.0 } else { 0.0 };
        let backdrop = Animated::new(CALayer::new(), full, full, (shown_at_rest, 1.0));
        backdrop
            .layer
            .setBackgroundColor(Some(&color(0.08, 0.09, 0.11, 1.0)));
        backdrop
            .layer
            .setContentsGravity(unsafe { kCAGravityResizeAspectFill });
        screen.backdrop.push(backdrop.layer.clone());
        flipped.addSublayer(&backdrop.layer);

        let tint = Animated::new(CALayer::new(), full, full, (0.0, 1.0));
        tint.layer
            .setBackgroundColor(Some(&color(0.0, 0.0, 0.0, 0.15)));
        flipped.addSublayer(&tint.layer);

        let (container_rest, container_open) = container_frames(layout);
        let container = Animated::new(
            CALayer::new(),
            container_rest,
            container_open,
            (shown_at_rest, 1.0),
        );
        flipped.addSublayer(&container.layer);

        let make_card = |window: &super::WindowPlacement<K>,
                         row: Option<usize>,
                         best: bool,
                         rank: Rank|
         -> Card {
            let mut card = Animated::new(CALayer::new(), window.rest, window.overview, (1.0, 1.0));
            card.corner = card.open_points(CARD_RADIUS);
            let content = CALayer::new();
            content.setFrame(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(card.base.0, card.base.1),
            ));
            content.setContentsGravity(unsafe { kCAGravityResize });
            content.setContentsScale(scale);
            // Tiled cards hold their slot with a placeholder until the image
            // lands. Floating cards start on top of the screen at rest, so one
            // whose capture never comes (or is blocked) would cover windows
            // under it: leave it clear instead.
            if !self.previews {
                let label = labels.get(&window.window_id);
                let icon = label
                    .and_then(|l| l.pid)
                    .and_then(|pid| self.icons.get(&pid))
                    .and_then(Option::as_deref);
                add_tile(
                    &content,
                    &card,
                    label.map(|l| l.title.as_str()),
                    icon,
                    scale,
                );
            } else if row.is_some() {
                content.setBackgroundColor(Some(&color(0.3, 0.32, 0.36, 1.0)));
            }
            card.layer.addSublayer(&content);
            let (r, g, b) = self.ring_color;
            card.ring_outside(
                content.clone(),
                &color(r, g, b, 1.0),
                self.ring_width,
                self.ring_gap,
            );
            let card = Card {
                animated: card,
                focused: window.focused,
                search_label: None,
                content,
                window_id: window.window_id,
                row,
                best,
                rank,
            };
            card.update_ring(self.selected);
            card
        };

        let mut rows = Vec::new();
        let mut cards = Vec::new();
        for (row, strip) in layout.strips.iter().enumerate() {
            let mut viewport = Animated::new(
                CALayer::new(),
                strip.viewport_rest,
                strip.viewport_overview,
                (1.0, 1.0),
            );
            viewport
                .layer
                .setContentsGravity(unsafe { kCAGravityResizeAspectFill });
            viewport
                .layer
                .setBackgroundColor(Some(&color(0.2, 0.22, 0.26, 1.0)));
            screen.wallpaper.push(viewport.layer.clone());
            viewport.layer.setMasksToBounds(true);
            // The menu bar shrinks with the row's screen, fading out as it
            // goes. The viewport's bounds are the display's, so it sits at
            // its real place.
            let bar = screen.menubar_height.map(|height| {
                let rect = Rect::new(0.0, 0.0, viewport.base.0, height);
                let bar = Animated::new(CALayer::new(), rect, rect, (1.0, 0.0));
                screen.menubar.push(bar.layer.clone());
                bar.layer.setContentsGravity(unsafe { kCAGravityResize });
                viewport.layer.addSublayer(&bar.layer);
                bar
            });
            viewport.corner = viewport.open_points(CARD_RADIUS);

            let (pan_rest, pan_open) = pan_frames(size, strip.shown_pan());
            let pan = Animated::new(CALayer::new(), pan_rest, pan_open, (1.0, 1.0));

            for (window, row, best, rank) in strip_cards(row, strip) {
                let entry = make_card(window, row, best, rank);
                pan.layer.addSublayer(&entry.animated.layer);
                cards.push(entry);
            }
            let label = row_label(strip.virtual_index, &strip.label, scale);
            rows.push(RowLayers {
                virtual_index: strip.virtual_index,
                viewport,
                bar,
                pan,
                label,
            });
        }
        stack_row_layers(&container.layer, &rows);
        // Pinned floating shelf sits on `flipped` above `container` so vertical
        // row scrolling and horizontal strip panning never move it.
        for window in &layout.floating {
            let rank = Rank::of_card(true, window.focused, true, None);
            let entry = make_card(window, None, true, rank);
            flipped.addSublayer(&entry.animated.layer);
            cards.push(entry);
        }

        // Below the camera housing on displays with a notch.
        let notch = ns_screen(mtm, scene.display_id).map_or(0.0, |s| s.safeAreaInsets().top);
        let search = search_bar(b.w, notch, scale);
        flipped.addSublayer(&search.bar);

        Some(Panel {
            window,
            window_number,
            search,
            root: flipped,
            backdrop,
            tint,
            container,
            rows,
            cards,
            scale,
        })
    }

    fn layers(&self) -> impl Iterator<Item = &Animated> {
        self.panels.iter().flat_map(Panel::layers)
    }

    fn run_transition(&mut self, spring: &Spring, body: impl FnOnce(&mut [Panel], f64)) -> u64 {
        self.animations = AnimationState::Active;
        self.generation += 1;
        let generation = self.generation;
        let sender = self.sender.clone();
        let done = RcBlock::new(move || {
            _ = sender.send(Event::OverviewTransitionDone { generation });
        });
        let shown = spring.visible_duration();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        unsafe { CATransaction::setCompletionBlock(Some(&done)) };
        body(&mut self.panels, shown);
        CATransaction::commit();
        CATransaction::flush();
        generation
    }

    fn sync_live_for_layouts<K>(&mut self, layouts: &[&DisplayLayout<K>]) {
        let next: Vec<_> = layouts
            .iter()
            .map(|layout| visible_set(layout, self.live_margin))
            .collect();
        if !self.live_synced || self.visible != next {
            self.visible = next;
            self.sync_live();
        }
    }

    /// Jumps every layer to progress `p` (gesture scrubbing).
    pub fn set_progress(&mut self, p: f64) {
        if p > 0.0 {
            self.ensure_live_synced();
        }
        let clear_animations = self.animations == AnimationState::Active;
        self.animations = AnimationState::Cleared;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for layer in self.layers() {
            if clear_animations {
                layer.stop_animations();
            }
            layer.set(p);
        }
        if clear_animations {
            for panel in &self.panels {
                panel.root.removeAnimationForKey(fade_key());
            }
        }
        CATransaction::commit();
        // Push the frame to the render server now rather than at the end of
        // the run-loop pass, so scrubbing doesn't trail the fingers.
        CATransaction::flush();
    }

    /// Springs every layer from `spring.from` to `spring.to` on the render
    /// server. When it settles, [`Event::OverviewTransitionDone`] arrives
    /// carrying the returned generation; an older generation means the
    /// transition was superseded and should be ignored.
    pub fn animate(&mut self, spring: &Spring) -> u64 {
        let closing = spring.to < 0.5;
        let generation = self.run_transition(spring, |panels, shown| {
            for panel in panels {
                for layer in panel.layers() {
                    layer.animate(spring, shown);
                }
                panel.root.removeAnimationForKey(fade_key());
                if closing {
                    fade_out_at_end(&panel.root, shown);
                }
            }
        });
        if !closing {
            self.ensure_live_synced();
        }
        generation
    }

    /// The ring around the focused or selected card, for the next build.
    pub fn set_ring_style(&mut self, color: (f64, f64, f64), width: f64, gap: f64) {
        self.ring_color = color;
        self.ring_width = width;
        self.ring_gap = gap;
    }

    /// Live preview limits, see the fields.
    pub fn set_live_limits(&mut self, max: usize, margin: f64) {
        self.max_live = max;
        self.live_margin = margin;
    }

    fn ensure_live_synced(&mut self) {
        if !self.live_synced {
            self.sync_live();
        }
    }

    /// Streams the windows whose cards are (nearly) on screen.
    fn sync_live(&mut self) {
        self.live_synced = true;
        self.live_due = None;
        if !self.previews || self.max_live == 0 {
            // Not even listing the windows: without permission that alone can
            // bring up the system prompt, and with `live_previews = 0` no
            // stream will be started anyway.
            self.live.set(Vec::new());
            return;
        }
        let per_display = self
            .panels
            .iter()
            .zip(&self.visible)
            .map(|(panel, visible)| {
                panel
                    .cards
                    .iter()
                    .filter(|card| visible.contains(&card.window_id))
                    .map(|card| {
                        // Sharp where the eye is, light elsewhere: cards away
                        // from the focus are small once open.
                        let scale = if card.rank.wants_fresh() {
                            panel.scale
                        } else {
                            1.0
                        };
                        let want = Wanted {
                            window_id: card.window_id,
                            layer: card.content.clone(),
                            scale,
                        };
                        (card.rank, want)
                    })
                    .collect()
            });
        self.live.set(share(per_display, self.max_live));
    }

    fn update_visible_for_offsets<K>(&mut self, index: usize, layout: &DisplayLayout<K>) {
        let visible = visible_set(layout, self.live_margin);
        if let Some(old) = self.visible.get_mut(index)
            && *old != visible
        {
            *old = visible;
            self.live_due = Some(Instant::now() + LIVE_SETTLE);
        }
    }

    pub fn apply_offsets<K>(&mut self, index: usize, layout: &DisplayLayout<K>) {
        self.update_visible_for_offsets(index, layout);
        let Some(panel) = self.panels.get_mut(index) else {
            return;
        };
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        panel.container.overview = container_frames(layout).1;
        panel.container.layer.removeAllAnimations();
        panel.container.set(1.0);
        for (row, strip) in panel.rows.iter_mut().zip(&layout.strips) {
            row.pan.overview = pan_frames(layout.size, strip.shown_pan()).1;
            row.pan.layer.removeAllAnimations();
            row.pan.set(1.0);
        }
        CATransaction::commit();
        CATransaction::flush();
    }

    /// Springs the container scroll and strip pans to `layout`'s displayed
    /// offsets using additive spring animations so keyboard navigation and
    /// search picks glide smoothly without snapping.
    pub fn animate_offsets<K>(&mut self, index: usize, layout: &DisplayLayout<K>) {
        self.update_visible_for_offsets(index, layout);
        let Some(panel) = self.panels.get_mut(index) else {
            return;
        };
        let spring = Spring::new(0.0, 1.0, 0.0, super::SPRING_RESPONSE);
        let duration = spring.visible_duration();
        self.animations = AnimationState::Active;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        let (rest, open) = container_frames(layout);
        panel.container.morph(rest, open, &spring, duration);
        for (row, strip) in panel.rows.iter_mut().zip(&layout.strips) {
            let (rest, open) = pan_frames(layout.size, strip.shown_pan());
            row.pan.morph(rest, open, &spring, duration);
        }
        CATransaction::commit();
        CATransaction::flush();
    }

    /// Springs an open overview to a new layout of the same windows (e.g.
    /// after a hotkey scrolled a strip or switched rows). Returns `false`
    /// when the set of rows or windows changed, so the caller rebuilds.
    pub fn relayout<K>(&mut self, layouts: &[&DisplayLayout<K>], spring: &Spring) -> bool {
        if self.panels.len() != layouts.len() {
            return false;
        }
        let mut orders = Vec::with_capacity(self.panels.len());
        for (panel, layout) in self.panels.iter().zip(layouts) {
            if !rows_match(&panel.rows, layout) {
                return false;
            }
            let Some(order) = plan_card_order(&panel.cards, layout) else {
                return false;
            };
            orders.push(order);
        }
        let duration = spring.visible_duration();
        self.animations = AnimationState::Active;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for ((panel, layout), order) in self.panels.iter_mut().zip(layouts).zip(orders) {
            apply_card_order(&mut panel.cards, order);
            let (rest, open) = container_frames(layout);
            panel.container.morph(rest, open, spring, duration);
            let old_pans: Vec<f64> = panel.rows.iter().map(|row| row.pan.overview.x).collect();
            for (row, strip) in panel.rows.iter_mut().zip(&layout.strips) {
                row.viewport.morph(
                    strip.viewport_rest,
                    strip.viewport_overview,
                    spring,
                    duration,
                );
                let (rest, open) = pan_frames(layout.size, strip.shown_pan());
                row.pan.morph(rest, open, spring, duration);
                let label_rect = row_label_rect(&strip.label, row.label.base);
                row.label.morph(label_rect, label_rect, spring, duration);
            }
            for (card, (window, row, best, rank)) in panel.cards.iter_mut().zip(cards_of(layout)) {
                card.follow_row(row, &panel.rows, &old_pans);
                card.best = best;
                card.rank = rank;
                card.focused = window.focused;
                card.update_ring(self.selected);
                card.animated
                    .morph(window.rest, window.overview, spring, duration);
            }
        }
        CATransaction::commit();
        // Hand the morph animations to the render server before `sync_live` or
        // the next focus keybind's synchronous AX calls run on the main thread.
        CATransaction::flush();
        self.visible = layouts
            .iter()
            .map(|layout| visible_set(layout, self.live_margin))
            .collect();
        self.sync_live();
        true
    }

    /// Scrubs every layer directly between `normal` (`t = 0.0`, anchored at
    /// `open_from` along `rest -> normal` when grabbed mid-opening) and `fit`
    /// (`t = 1.0`) without rebuilding panels or recapturing windows.
    pub fn set_zoom_progress<K>(
        &mut self,
        normal: &[&DisplayLayout<K>],
        fit: &[&DisplayLayout<K>],
        t: f64,
        open_from: f64,
    ) {
        let eff_p = effective_open_progress(open_from, t);
        let clear_animations = self.animations == AnimationState::Active;
        self.animations = AnimationState::Cleared;
        let update_decorations = open_from < 1.0 || clear_animations;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for (panel, (normal, fit)) in self.panels.iter_mut().zip(normal.iter().zip(fit.iter())) {
            for_each_zoom_layer_mut(panel, normal, fit, t, open_from, |layer, f| {
                if f.open_only && open_from >= 1.0 {
                    if clear_animations {
                        layer.stop_animations();
                    }
                    return;
                }
                layer.set_rect_at_progress(&f.mid, eff_p, clear_animations, update_decorations);
            });
            if clear_animations {
                panel.root.removeAnimationForKey(fade_key());
            }
        }
        CATransaction::commit();
        CATransaction::flush();
    }

    /// Springs every layer between `normal` (`0.0`) and `fit` (`1.0`) along
    /// `spring`, handling both settled zooms (`open_from == 1.0`) and mid-open
    /// retargets (`open_from < 1.0`) without snapping opacity or decorations.
    pub fn animate_zoom<K>(
        &mut self,
        normal: &[&DisplayLayout<K>],
        fit: &[&DisplayLayout<K>],
        spring: &Spring,
        open_from: f64,
    ) -> u64 {
        let target_fit = spring.to >= 0.5;
        let generation = self.run_transition(spring, |panels, shown| {
            for (panel, (normal, fit)) in panels.iter_mut().zip(normal.iter().zip(fit.iter())) {
                animate_panel_zoom(panel, normal, fit, spring, open_from, shown);
            }
        });
        let target_layouts = if target_fit { fit } else { normal };
        self.sync_live_for_layouts(target_layouts);
        generation
    }

    /// Springs every layer directly from its live mid-zoom frame at `(zoom_t,
    /// open_from)` back to `rest` (`0.0`) without overwriting `overview`, so
    /// reopening mid-close still springs cleanly to the true settled stage.
    pub fn animate_close_from_zoom<K>(
        &mut self,
        normal: &[&DisplayLayout<K>],
        fit: &[&DisplayLayout<K>],
        zoom_t: f64,
        open_from: f64,
        spring: &Spring,
    ) -> u64 {
        let eff_p = effective_open_progress(open_from, zoom_t);
        self.run_transition(spring, |panels, shown| {
            for (panel, (normal, fit)) in panels.iter_mut().zip(normal.iter().zip(fit.iter())) {
                for_each_zoom_layer_mut(panel, normal, fit, zoom_t, open_from, |layer, f| {
                    layer.animate_close_to(&f.mid, &f.close_to, eff_p, spring, shown);
                });
                panel.root.removeAnimationForKey(fade_key());
                fade_out_at_end(&panel.root, shown);
            }
        })
    }

    /// Re-targets the rest frames (e.g. after picking another row) without
    /// moving anything yet.
    pub fn retarget<K>(&mut self, layouts: &[&DisplayLayout<K>]) {
        for (panel, layout) in self.panels.iter_mut().zip(layouts) {
            for (row, strip) in panel.rows.iter_mut().zip(&layout.strips) {
                row.viewport.rest = strip.viewport_rest;
            }
            for (card, (window, ..)) in panel.cards.iter_mut().zip(cards_of(layout)) {
                card.animated.rest = window.rest;
            }
        }
    }

    pub fn teardown(&mut self) {
        let started = Instant::now();
        // Off the screen first; the layers and images they hold are freed on
        // the next pass (see `free_discarded`), not while the overlay is
        // still in front of the windows.
        for panel in self.panels.drain(..).chain(self.retired.drain(..)) {
            panel.window.orderOut(None);
            self.discarded.push(panel);
        }
        CATransaction::flush();
        let hidden = started.elapsed();
        self.live_due = None;
        self.live_synced = false;
        _ = self.sender.send(Event::OverviewCaptureLanded);
        self.live.stop_all();
        // Whatever is still in flight lands in an old batch and is dropped.
        self.batch += 1;
        self.current_batch.store(self.batch, Ordering::Relaxed);
        self.targets.clear();
        self.outstanding = 0;
        self.gates = 0;
        self.reveal_since = None;
        self.search = None;
        self.selected = None;
        self.wants_key = false;
        debug!(
            "overview: teardown took {:?} (hidden after {hidden:?})",
            started.elapsed()
        );
    }

    /// Frees the panels [`Self::teardown`] took off the screen.
    fn free_discarded(&mut self) {
        if self.discarded.is_empty() {
            return;
        }
        let started = Instant::now();
        self.discarded.clear();
        debug!("overview: freeing panels took {:?}", started.elapsed());
    }
}

fn apply_target_image(layers: &[Retained<CALayer>], image: &CGImage, clear_background: bool) {
    for layer in layers {
        set_contents(layer, image);
        if clear_background {
            layer.setBackgroundColor(None);
        }
    }
}

/// Height of the display whose Cocoa frame sits at the origin; anchors the
/// CG ↔ Cocoa Y flip.
fn primary_screen_height(mtm: MainThreadMarker) -> f64 {
    let screens = NSScreen::screens(mtm);
    screens
        .iter()
        .map(|screen| screen.frame())
        .find(|frame| frame.origin.x == 0.0 && frame.origin.y == 0.0)
        .or_else(|| screens.iter().next().map(|screen| screen.frame()))
        .map_or(0.0, |frame| frame.size.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_previews_are_shared_between_displays() {
        let laptop = vec![
            (Rank::Row, "laptop row"),
            (Rank::Focused, "laptop focused"),
            (Rank::Neighbour, "laptop neighbour"),
        ];
        let monitor = vec![(Rank::Hidden, "monitor hidden"), (Rank::Row, "monitor row")];
        let picked = share([laptop, monitor].into_iter(), 4);
        assert_eq!(
            picked,
            [
                "laptop focused",
                "monitor row",
                "laptop neighbour",
                "monitor hidden"
            ]
        );
        assert_eq!(
            share(std::iter::once(vec![(Rank::Row, 1)]), 0),
            Vec::<i32>::new()
        );
    }

    #[test]
    fn focused_window_and_neighbours_are_captured_first() {
        assert_eq!(Rank::of_card(true, true, false, Some(0)), Rank::Focused);
        assert_eq!(Rank::of_card(true, false, false, Some(1)), Rank::Neighbour);
        assert_eq!(Rank::of_card(true, false, false, Some(2)), Rank::Row);
        assert_eq!(Rank::of_card(true, false, false, None), Rank::Row);
        // A focused floating window has no column but still goes first.
        assert_eq!(Rank::of_card(true, true, true, None), Rank::Focused);
        // Other floating windows beat tiled cards further from the focus.
        assert_eq!(Rank::of_card(true, false, true, None), Rank::Floating);
        assert!(Rank::Floating < Rank::Row && Rank::Neighbour < Rank::Floating);
        assert!(!Rank::Floating.wants_fresh());
        assert_eq!(Rank::of_card(false, true, false, Some(0)), Rank::Hidden);
        assert_eq!(Rank::of_card(false, false, true, None), Rank::Hidden);
        let mut ranks = [
            Rank::Hidden,
            Rank::Row,
            Rank::Screen,
            Rank::Neighbour,
            Rank::Focused,
        ];
        ranks.sort();
        assert_eq!(ranks.first(), Some(&Rank::Focused));
        assert!(Rank::Focused.wants_fresh() && Rank::Neighbour.wants_fresh());
        assert!(!Rank::Row.wants_fresh());
    }

    #[test]
    fn active_row_cards_always_capture_their_own_window_not_a_screen_region() {
        use crate::overview::layers::with_headless_ca;
        use crate::overview::{Metrics, StripInput, WindowInput, layout_display};

        with_headless_ca(|| {
            // Reproduces the 3-window strip (`[Gmail, Meet, Ghostty]` on 3840x2160)
            // where `Meet` sits inside the display bounds while neighbours sit off
            // left/right or slide underneath: every card must capture its own
            // `window_id` (`Shot::Window`), never a screen region (`Shot::Region`),
            // and `cards_of` recomputes ranks when focus moves right.
            let make_layout = |focused_idx: usize| {
                let strips = vec![StripInput {
                    virtual_index: 0,
                    active: true,
                    windows: vec![
                        WindowInput {
                            key: 1,
                            window_id: 101,
                            layout_frame: Rect::new(-1572.0, 0.0, 2328.0, 2160.0),
                            real_frame: Some(Rect::new(-1572.0, 0.0, 2328.0, 2160.0)),
                            focused: focused_idx == 0,
                        },
                        WindowInput {
                            key: 2,
                            window_id: 102,
                            layout_frame: Rect::new(756.0, 0.0, 2328.0, 2160.0),
                            real_frame: Some(Rect::new(350.0, 0.0, 2328.0, 2160.0)),
                            focused: focused_idx == 1,
                        },
                        WindowInput {
                            key: 3,
                            window_id: 103,
                            layout_frame: Rect::new(3084.0, 0.0, 2328.0, 2160.0),
                            real_frame: Some(Rect::new(3835.0, 0.0, 2328.0, 2160.0)),
                            focused: focused_idx == 2,
                        },
                    ],
                }];
                layout_display((3840.0, 2160.0), &strips, &[], 1.0, &Metrics::default())
            };

            let layout = make_layout(0);
            let initial_ranks: Vec<_> = cards_of(&layout)
                .map(|(window, row, best, rank)| {
                    let card = Card {
                        animated: Animated::new(
                            CALayer::new(),
                            window.rest,
                            window.overview,
                            (1.0, 1.0),
                        ),
                        focused: window.focused,
                        search_label: None,
                        content: CALayer::new(),
                        window_id: window.window_id,
                        row,
                        best,
                        rank,
                    };
                    assert_eq!(
                        card.shot(),
                        Shot::Window {
                            id: window.window_id,
                            best: true,
                        },
                        "window {} must capture by window_id, not display region",
                        window.window_id,
                    );
                    (window.window_id, best, rank)
                })
                .collect();
            assert_eq!(
                initial_ranks,
                [
                    (101, true, Rank::Focused),
                    (102, true, Rank::Neighbour),
                    (103, true, Rank::Row),
                ]
            );

            // Moving focus all the way to the rightmost window updates `cards_of`
            // so `relayout` promotes the rightmost card to `Rank::Focused`.
            let moved = make_layout(2);
            let updated_ranks: Vec<_> = cards_of(&moved)
                .map(|(w, _, best, rank)| (w.window_id, best, rank))
                .collect();
            assert_eq!(
                updated_ranks,
                [
                    (101, true, Rank::Row),
                    (102, true, Rank::Neighbour),
                    (103, true, Rank::Focused),
                ]
            );
        });
    }

    #[test]
    fn a_card_follows_its_window_to_another_row_when_the_order_stays() {
        use crate::overview::layers::with_headless_ca;
        use crate::overview::{Metrics, StripInput, WindowInput, layout_display};

        with_headless_ca(|| {
            // One window on row 0, and a lone one on row 1 that moves to row 2.
            let make_layout = |lone_row: u32| {
                let window = |key: u32, window_id: i32| WindowInput {
                    key,
                    window_id,
                    layout_frame: Rect::new(0.0, 0.0, 1800.0, 1130.0),
                    real_frame: None,
                    focused: key == 2,
                };
                let strips: Vec<_> = (0..3)
                    .map(|row| StripInput {
                        virtual_index: row,
                        active: row == lone_row,
                        windows: match row {
                            0 => vec![window(1, 101)],
                            _ if row == lone_row => vec![window(2, 102)],
                            _ => vec![],
                        },
                    })
                    .collect();
                layout_display((1800.0, 1169.0), &strips, &[], 1.0, &Metrics::default())
            };
            let (before, after) = (make_layout(1), make_layout(2));
            let order = |layout: &DisplayLayout<u32>| -> Vec<_> {
                cards_of(layout).map(|(w, ..)| w.window_id).collect()
            };
            let rows_in = |layout: &DisplayLayout<u32>| -> Vec<_> {
                cards_of(layout).map(|(_, row, ..)| row).collect()
            };
            assert_eq!(order(&before), order(&after));
            assert_eq!(rows_in(&before), [Some(0), Some(1)]);
            assert_eq!(rows_in(&after), [Some(0), Some(2)]);

            let layer = |frame: Rect| Animated::new(CALayer::new(), frame, frame, (1.0, 1.0));
            let unit = Rect::new(0.0, 0.0, 10.0, 10.0);
            let rows: Vec<_> = (0..3)
                .map(|virtual_index| RowLayers {
                    virtual_index,
                    viewport: layer(unit),
                    bar: None,
                    pan: layer(unit),
                    label: layer(unit),
                })
                .collect();

            // Verify row stacking keeps every viewport behind every pan layer
            // (and labels on top) so upward card slides aren't clipped.
            let container = CALayer::new();
            stack_row_layers(&container, &rows);
            let stacked = unsafe { container.sublayers() }.expect("container sublayers");
            let index_of = |needle: &CALayer| {
                stacked
                    .iter()
                    .position(|layer| std::ptr::eq(&raw const *layer, needle))
                    .expect("layer present in container")
            };
            for r in &rows {
                for other in &rows {
                    assert!(
                        index_of(&r.viewport.layer) < index_of(&other.pan.layer),
                        "all viewports must sit beneath all card pan layers"
                    );
                    assert!(
                        index_of(&r.pan.layer) < index_of(&other.label.layer),
                        "all pan layers must sit beneath all row labels"
                    );
                }
            }

            // Moving from a panned row (-600) onto an unpanned row (0) must
            // shift the card's local overview rect by old_pan - new_pan (-600)
            // so `morph` starts from the same screen x without jumping.
            let initial_rect = Rect::new(1300.0, 300.0, 200.0, 100.0);
            let mut card = Card {
                animated: layer(initial_rect),
                focused: true,
                search_label: None,
                content: CALayer::new(),
                window_id: 102,
                row: Some(1),
                best: true,
                rank: Rank::Focused,
            };
            card.animated.set(1.0);
            rows[1].pan.layer.addSublayer(&card.animated.layer);

            let old_pans = [0.0, -600.0, 0.0];
            let target_row = rows_in(&after)[1];
            card.follow_row(target_row, &rows, &old_pans);

            assert_eq!(card.row, Some(2));
            let sublayers = |row: usize| {
                let layers = unsafe { rows[row].pan.layer.sublayers() };
                layers.map_or(0, |layers| layers.len())
            };
            assert_eq!((sublayers(1), sublayers(2)), (0, 1));
            assert!((card.animated.overview.x - 700.0).abs() < f64::EPSILON);
            assert!((card.animated.layer.position().x - 800.0).abs() < f64::EPSILON);
        });
    }

    #[test]
    fn cards_are_reordered_to_slide_when_a_move_changes_their_order() {
        use crate::overview::layers::with_headless_ca;
        use crate::overview::{FloatingInput, Metrics, StripInput, WindowInput, layout_display};

        with_headless_ca(|| {
            let make_window = |window_id: i32| WindowInput {
                key: window_id,
                window_id,
                layout_frame: Rect::new(0.0, 0.0, 1800.0, 1130.0),
                real_frame: None,
                focused: false,
            };
            let make_layout = |rows: [(u32, &[i32]); 2], floating: &[i32]| {
                let strips: Vec<_> = rows
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (virtual_index, windows))| StripInput {
                        virtual_index,
                        active: idx == 0,
                        windows: windows.iter().copied().map(make_window).collect(),
                    })
                    .collect();
                let floats: Vec<_> = floating
                    .iter()
                    .map(|&window_id| FloatingInput {
                        key: window_id,
                        window_id,
                        frame: Rect::new(100.0, 100.0, 400.0, 300.0),
                        focused: false,
                    })
                    .collect();
                layout_display((1800.0, 1169.0), &strips, &floats, 1.0, &Metrics::default())
            };
            let initial = make_layout([(0, &[1, 2]), (1, &[3])], &[]);
            let mut cards: Vec<_> = cards_of(&initial)
                .map(|(window, row, best, rank)| Card {
                    animated: Animated::new(
                        CALayer::new(),
                        window.rest,
                        window.overview,
                        (1.0, 1.0),
                    ),
                    focused: false,
                    search_label: None,
                    content: CALayer::new(),
                    window_id: window.window_id,
                    row,
                    best,
                    rank,
                })
                .collect();
            let ids = |cards: &[Card]| -> Vec<_> { cards.iter().map(|c| c.window_id).collect() };

            // Same order takes the zero-allocation unchanged fast path.
            assert_eq!(
                plan_card_order(&cards, &initial),
                Some(CardOrder::Unchanged)
            );

            // Same-row column swap reorders in place.
            let swapped = make_layout([(0, &[2, 1]), (1, &[3])], &[]);
            let order = plan_card_order(&cards, &swapped).expect("same-row swap reorders");
            assert!(matches!(order, CardOrder::Reorder(_)));
            apply_card_order(&mut cards, order);
            assert_eq!(ids(&cards), [2, 1, 3]);

            // Window 1 moves to the end of the second row, past 3.
            let moved = make_layout([(0, &[2]), (1, &[3, 1])], &[]);
            let order = plan_card_order(&cards, &moved).expect("cross-row move reorders");
            apply_card_order(&mut cards, order);
            assert_eq!(ids(&cards), [2, 3, 1]);

            // Tiled <-> floating flip forces a rebuild and leaves cards untouched.
            let floated = make_layout([(0, &[2]), (1, &[3])], &[1]);
            assert_eq!(plan_card_order(&cards, &floated), None);
            assert_eq!(ids(&cards), [2, 3, 1]);

            // Other windows need a rebuild: one more, one less, one replaced.
            for rows in [
                [(0, &[2, 4][..]), (1, &[3, 1])],
                [(0, &[2]), (1, &[3])],
                [(0, &[2]), (1, &[3, 4])],
            ] {
                assert_eq!(plan_card_order(&cards, &make_layout(rows, &[])), None);
                assert_eq!(ids(&cards), [2, 3, 1]);
            }

            // Renumbered / reaped row indices force a rebuild even when row count
            // and cards stay the same, so workspace labels cannot go stale.
            let unit = Rect::new(0.0, 0.0, 10.0, 10.0);
            let make_row = |virtual_index| RowLayers {
                virtual_index,
                viewport: Animated::new(CALayer::new(), unit, unit, (1.0, 1.0)),
                bar: None,
                pan: Animated::new(CALayer::new(), unit, unit, (1.0, 1.0)),
                label: Animated::new(CALayer::new(), unit, unit, (1.0, 1.0)),
            };
            let rows = [make_row(0), make_row(1)];
            assert!(rows_match(&rows, &moved));
            assert!(!rows_match(
                &rows,
                &make_layout([(0, &[2]), (2, &[3, 1])], &[])
            ));
        });
    }
}

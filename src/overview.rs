//! Niri-style overview: every virtual workspace row of a display shown as a
//! scaled-down horizontal strip, stacked vertically.
//!
//! This module is the pure half — geometry, the transition spring and hit
//! testing — so it stays unit-testable. The native half (`view`) projects the
//! result into Core Animation layers on a per-display overlay panel; the real
//! windows are never moved or scaled while the overview is open.
//!
//! Every rect here is display-local and Y-down (origin at the display's
//! top-left corner), matching CG screen coordinates minus the display origin.

mod capture;
mod layers;
mod live;
pub mod search;
pub mod view;

/// Display-local, Y-down rectangle in points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    /// Whether the two rectangles overlap (touching edges don't count).
    pub fn intersects(&self, other: &Self) -> bool {
        self.intersection_area(other) > 0.0
    }

    /// Area of overlap between `self` and `other` (`0.0` when disjoint).
    pub fn intersection_area(&self, other: &Self) -> f64 {
        let w = (self.x + self.w).min(other.x + other.w) - self.x.max(other.x);
        let h = (self.y + self.h).min(other.y + other.h) - self.y.max(other.y);
        if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub const fn centre(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn offset(&self, dx: f64, dy: f64) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    /// Shrinks about the centre so the width loses `gap`, keeping the aspect.
    pub fn shrink(&self, gap: f64) -> Self {
        if self.w <= gap * 2.0 {
            return *self;
        }
        let k = (self.w - gap) / self.w;
        let (w, h) = (self.w * k, self.h * k);
        Self::new(
            self.x + (self.w - w) / 2.0,
            self.y + (self.h - h) / 2.0,
            w,
            h,
        )
    }

    pub fn lerp(&self, other: &Self, t: f64) -> Self {
        let mix = |a: f64, b: f64| a + (b - a) * t;
        Self::new(
            mix(self.x, other.x),
            mix(self.y, other.y),
            mix(self.w, other.w),
            mix(self.h, other.h),
        )
    }
}

/// Whether an overview panel is up. Read by the event tap (off the ECS) so
/// scroll gestures go to the overview instead of paneru's strip scrolling,
/// its post-swipe suppression, or the window underneath.
pub static OVERVIEW_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the event tap should intercept bare `Escape` and `Return` for the
/// overview. `true` while opening, open, or actively scrubbed past zero — even
/// after a focus keybind hands `AppKit` key-window status to another app — and
/// `false` during touch-down prebuilds and the closing animation.
pub static OVERVIEW_ACCEPTS_KEYS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) static OVERVIEW_OPEN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ── Inputs ──────────────────────────────────────────────────────────────

/// One tiled window as the ECS sees it.
#[derive(Clone, Debug)]
pub struct WindowInput<K> {
    pub key: K,
    pub window_id: i32,
    /// Where the window would sit if its strip were the active one, in
    /// display-local coordinates. Columns scrolled off the viewport keep
    /// their unclamped positions so the strip reads as a ribbon.
    pub layout_frame: Rect,
    /// Where the window really is right now, for windows of the active strip
    /// (so the transition starts exactly on top of them). `None` for windows
    /// parked off-screen (hidden rows, inactive tabs).
    pub real_frame: Option<Rect>,
    pub focused: bool,
}

/// One floating (`Unmanaged::Floating`) window on this display.
#[derive(Clone, Debug)]
pub struct FloatingInput<K> {
    pub key: K,
    pub window_id: i32,
    /// Where the floating window sits on screen right now, in display-local
    /// coordinates.
    pub frame: Rect,
    pub focused: bool,
}

#[derive(Clone, Debug)]
pub struct StripInput<K> {
    pub virtual_index: u32,
    pub active: bool,
    pub windows: Vec<WindowInput<K>>,
}

// ── Layout ──────────────────────────────────────────────────────────────

/// Spacing constants, before `zoom` is applied.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub top_padding: f64,
    pub bottom_padding: f64,
    pub label_height: f64,
    pub section_gap: f64,
    pub ribbon_padding: f64,
    /// How many whole rows (label + strip) fit the display height at zoom 1.
    pub visible_rows: f64,
    /// Space between neighbouring windows while open, in overview points.
    /// Cards shrink about their centre (keeping their aspect) to make it.
    pub card_gap: f64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            top_padding: 48.0,
            bottom_padding: 40.0,
            label_height: 26.0,
            section_gap: 20.0,
            ribbon_padding: 24.0,
            visible_rows: 2.0,
            card_gap: 10.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WindowPlacement<K> {
    pub key: K,
    pub window_id: i32,
    /// Display-local frame the window has when its row is active.
    pub layout: Rect,
    /// Frame while closed (progress 0).
    pub rest: Rect,
    /// Frame while open (progress 1), before the strip's pan is applied.
    pub overview: Rect,
    pub focused: bool,
}

#[derive(Clone, Debug)]
pub struct StripPlacement<K> {
    pub virtual_index: u32,
    pub active: bool,
    /// Label above the strip (fades in, no motion).
    pub label: Rect,
    /// The scaled-down display viewport ("the screen" of this row).
    pub viewport_rest: Rect,
    pub viewport_overview: Rect,
    /// The strip's horizontal band: the full display width minus padding, so
    /// off-viewport columns stay visible on either side.
    pub ribbon: Rect,
    /// User pan of the tiled columns, in overview points (positive = right).
    /// Committed back to the ECS strip on close.
    pub pan: f64,
    /// Visual-only pan applied by keyboard selection centering, in overview
    /// points. `None` when not keyboard-centered; ignored when committing to
    /// the ECS unless superseded by a manual trackpad scroll.
    pub view_pan: Option<f64>,
    /// True in Fit-All when every card already sits inside `ribbon` at zero
    /// visual pan. Keeps the strip visually centred (`shown_pan() == 0.0`)
    /// while preserving any committed manual `pan` from Normal zoom.
    pub centered_in_ribbon: bool,
    pub windows: Vec<WindowPlacement<K>>,
}

#[derive(Clone, Debug)]
pub struct DisplayLayout<K> {
    pub size: (f64, f64),
    /// Display → strip scale factor.
    pub scale: f64,
    /// User scroll of the whole stack, in points (positive = content up).
    /// Committed back to the ECS on close without a pick.
    pub scroll: f64,
    /// Visual-only vertical scroll applied by keyboard selection centering.
    /// `None` when not keyboard-scrolled; ignored when closing without a pick.
    pub view_scroll: Option<f64>,
    /// Vertical margins the stack scrolls within.
    pub margins: (f64, f64),
    /// Horizontal span (display-local) paneru keeps a focused window inside;
    /// see `reanchor`. Defaults to the full display width.
    pub work_area: (f64, f64),
    /// Whether paneru's `auto_center` option is enabled (centres a picked
    /// window when the row wasn't manually panned).
    pub auto_center: bool,
    /// Whether this layout is the zoomed-out fit-all stage (`Stage 2`), where
    /// all rows and strips are scaled to fit on screen.
    pub fit_all: bool,
    pub strips: Vec<StripPlacement<K>>,
    /// Floating windows parked in a pinned top-right shelf above the strips.
    pub floating: Vec<WindowPlacement<K>>,
}

/// Minimum display-to-strip scale allowed in fit-all overview so even extreme
/// grids stay clickable and scrollable rather than collapsing to zero.
const MIN_FIT_SCALE: f64 = 0.08;

/// Height of the top-right floating shelf as a fraction of the display height.
const FLOATING_SHELF_HEIGHT_RATIO: f64 = 0.12;

/// Top inset of the floating shelf (clears the macOS menu bar / notch height).
const FLOATING_SHELF_TOP: f64 = 36.0;

/// Aspect ratio clamp `(min, max)` so extreme sliver/banner floating windows
/// stay clickable and legible in the shelf.
const FLOATING_ASPECT_RANGE: (f64, f64) = (0.4, 3.0);

/// Reserved top margin above the strips (clearing the menu bar / notch and,
/// when `has_floating`, the floating shelf) without allocating placements.
fn floating_shelf_top_margin(
    height: f64,
    has_floating: bool,
    zoom: f64,
    metrics: &Metrics,
) -> (f64, f64, f64) {
    let min_top = FLOATING_SHELF_TOP.min(metrics.top_padding);
    let default_top = (metrics.top_padding * zoom).max(min_top);
    let shelf_top = FLOATING_SHELF_TOP * zoom.max(1.0);
    let shelf_h = (height * FLOATING_SHELF_HEIGHT_RATIO * zoom).max(48.0 * zoom);
    let reserved_top = if has_floating {
        (shelf_top + shelf_h + metrics.section_gap * zoom).max(default_top)
    } else {
        default_top
    };
    (reserved_top, shelf_top, shelf_h)
}

/// Lays out floating windows into a right-aligned top-right shelf, returning
/// `(reserved_top_margin, placements)`. When `floating` is empty, `top` stays
/// at `metrics.top_padding * zoom` (clamped to clear the menu bar / notch).
#[allow(clippy::cast_precision_loss, reason = "window counts are small")]
fn layout_floating_shelf<K: Clone>(
    size: (f64, f64),
    floating: &[FloatingInput<K>],
    zoom: f64,
    metrics: &Metrics,
) -> (f64, Vec<WindowPlacement<K>>) {
    let (width, height) = size;
    let (reserved_top, shelf_top, shelf_h) =
        floating_shelf_top_margin(height, !floating.is_empty(), zoom, metrics);
    if floating.is_empty() {
        return (reserved_top, Vec::new());
    }
    let ribbon_pad = metrics.ribbon_padding * zoom;
    let gap = metrics.card_gap * zoom;

    let natural_widths: Vec<f64> = floating
        .iter()
        .map(|f| {
            let aspect = (f.frame.w / f.frame.h.max(1.0))
                .clamp(FLOATING_ASPECT_RANGE.0, FLOATING_ASPECT_RANGE.1);
            shelf_h * aspect
        })
        .collect();
    let natural_sum: f64 = natural_widths.iter().sum();
    let gap_total = gap * (floating.len().saturating_sub(1) as f64);
    let max_w = (width - 2.0 * ribbon_pad).max(1.0);
    let fit_k = (max_w / (natural_sum + gap_total).max(1.0)).min(1.0);

    let thumb_h = shelf_h * fit_k;
    let y = shelf_top + (shelf_h - thumb_h) / 2.0;
    let total_w = (natural_sum + gap_total) * fit_k;
    let start_x = width - ribbon_pad - total_w;
    let placements = floating
        .iter()
        .zip(natural_widths)
        .scan(start_x, |x, (f, natural_w)| {
            let w = natural_w * fit_k;
            let overview = Rect::new(*x, y, w, thumb_h);
            *x += w + gap * fit_k;
            Some(WindowPlacement {
                key: f.key.clone(),
                window_id: f.window_id,
                layout: f.frame,
                rest: f.frame,
                overview,
                focused: f.focused,
            })
        })
        .collect();
    (reserved_top, placements)
}

fn place_strip_windows<K: Clone>(
    strip: &StripInput<K>,
    viewport_overview: Rect,
    scale: f64,
    card_gap: f64,
    row_offset: f64,
) -> Vec<WindowPlacement<K>> {
    strip
        .windows
        .iter()
        .map(|window| {
            let local = window.layout_frame;
            let overview = Rect::new(
                viewport_overview.x + local.x * scale,
                viewport_overview.y + local.y * scale,
                local.w * scale,
                local.h * scale,
            )
            .shrink(card_gap);
            let rest = window
                .real_frame
                .filter(|_| strip.active)
                .unwrap_or_else(|| local.offset(0.0, row_offset));
            WindowPlacement {
                key: window.key.clone(),
                window_id: window.window_id,
                layout: local,
                rest,
                overview,
                focused: window.focused,
            }
        })
        .collect()
}

/// Lays out one display's rows as niri does: a vertical stack of strips,
/// each a scaled copy of the full display, with the active strip kept in
/// view. Rows other than the active one rest one display height above or
/// below it, so on open they slide in from off-screen while shrinking.
#[allow(clippy::cast_precision_loss, reason = "row counts are tiny")]
pub fn layout_display<K: Clone>(
    size: (f64, f64),
    strips: &[StripInput<K>],
    floating: &[FloatingInput<K>],
    zoom: f64,
    metrics: &Metrics,
) -> DisplayLayout<K> {
    let (width, height) = size;
    let zoom = zoom.clamp(0.5, 1.5);
    let (top, floating_placements) = layout_floating_shelf(size, floating, zoom, metrics);
    let bottom = metrics.bottom_padding * zoom;
    let label_h = metrics.label_height * zoom;
    let gap = metrics.section_gap * zoom;
    let ribbon_pad = metrics.ribbon_padding * zoom;
    let rows = metrics.visible_rows.max(1.0);
    let fit = (height - top - bottom - rows * label_h - (rows - 1.0) * gap) / rows;
    let scale = (fit * zoom).max(1.0) / height;
    let (strip_w, strip_h) = (width * scale, height * scale);
    let strip_x = (width - strip_w) / 2.0;

    // First pass: stack sections top-down from y = 0.
    let section_h = label_h + strip_h + gap;
    let active_row = strips.iter().position(|s| s.active).unwrap_or(0);

    // Every display opens with its active row in the middle, as niri does,
    // even when that row is the first or last one (`scroll_range` lets the
    // user scroll the rest into view).
    let usable = height - top - bottom;
    let centre = section_h * active_row as f64 + label_h + strip_h / 2.0;
    let scroll = centre - usable / 2.0;

    let placements = strips
        .iter()
        .enumerate()
        .map(|(row, strip)| {
            let section_y = top + section_h * row as f64 - scroll;
            let label = Rect::new(strip_x, section_y, strip_w, label_h);
            let viewport_overview = Rect::new(strip_x, section_y + label_h, strip_w, strip_h);
            let ribbon = Rect::new(
                ribbon_pad,
                viewport_overview.y,
                width - 2.0 * ribbon_pad,
                strip_h,
            );
            let row_offset = (row as f64 - active_row as f64) * height;
            let viewport_rest = Rect::new(0.0, row_offset, width, height);
            let windows = place_strip_windows(
                strip,
                viewport_overview,
                scale,
                metrics.card_gap * zoom,
                row_offset,
            );

            StripPlacement {
                virtual_index: strip.virtual_index,
                active: strip.active,
                label,
                viewport_rest,
                viewport_overview,
                ribbon,
                pan: 0.0,
                view_pan: None,
                centered_in_ribbon: false,
                windows,
            }
        })
        .collect();

    DisplayLayout {
        size,
        scale,
        scroll: 0.0,
        view_scroll: None,
        margins: (top, bottom),
        work_area: (0.0, width),
        auto_center: false,
        fit_all: false,
        strips: placements,
        floating: floating_placements,
    }
}

/// Whether every row and every window of `layout` already sits inside its
/// visible area (`[top, height - bottom]` vertically and `strip.ribbon`
/// horizontally), so a fit-all zoom stage would reveal nothing extra.
pub fn fits_in_view<K>(layout: &DisplayLayout<K>) -> bool {
    let (Some(first), Some(last)) = (layout.strips.first(), layout.strips.last()) else {
        return true;
    };
    let (top, bottom) = layout.margins;
    let vertical_ok = first.label.y >= top - 0.5
        && last.viewport_overview.y + last.viewport_overview.h <= layout.size.1 - bottom + 0.5;
    if !vertical_ok {
        return false;
    }
    layout.strips.iter().all(|strip| {
        let left = strip.ribbon.x - 0.5;
        let right = strip.ribbon.x + strip.ribbon.w + 0.5;
        let vp_ok = strip.viewport_overview.x >= left
            && strip.viewport_overview.x + strip.viewport_overview.w <= right;
        vp_ok
            && strip
                .windows
                .iter()
                .all(|w| w.overview.x >= left && w.overview.x + w.overview.w <= right)
    })
}

struct FitGeometry<K> {
    scale: f64,
    top: f64,
    bottom: f64,
    label_h: f64,
    gap: f64,
    ribbon_pad: f64,
    floating: Vec<WindowPlacement<K>>,
}

fn solve_fit_geometry<K: Clone>(
    size: (f64, f64),
    floating: &[FloatingInput<K>],
    row_count: f64,
    max_span_w: f64,
    normal_scale: f64,
    metrics: &Metrics,
) -> FitGeometry<K> {
    let (width, height) = size;
    let min_scale = MIN_FIT_SCALE.min(normal_scale);
    let compute_scale = |spacing_zoom: f64, top: f64| {
        let bottom = metrics.bottom_padding * spacing_zoom;
        let label_h = metrics.label_height * spacing_zoom;
        let gap = metrics.section_gap * spacing_zoom;
        let ribbon_pad = metrics.ribbon_padding * spacing_zoom;
        let avail_w = (width - 2.0 * ribbon_pad).max(1.0);
        let avail_h =
            (height - top - bottom - row_count * label_h - (row_count - 1.0) * gap).max(1.0);
        let horiz_scale = avail_w / max_span_w.max(1.0);
        let vert_scale = avail_h / (row_count * height).max(1.0);
        let scale = normal_scale.min(horiz_scale).min(vert_scale).max(min_scale);
        (scale, bottom, label_h, gap, ribbon_pad)
    };

    let init_zoom = (metrics.visible_rows / row_count).min(1.0).clamp(0.45, 1.0);
    let (est_top, ..) = floating_shelf_top_margin(height, !floating.is_empty(), init_zoom, metrics);
    let (est_scale, ..) = compute_scale(init_zoom, est_top);

    let final_zoom = (est_scale / normal_scale).clamp(0.45, 1.0);
    let (top, floating_placements) = layout_floating_shelf(size, floating, final_zoom, metrics);
    let (scale, bottom, label_h, gap, ribbon_pad) = compute_scale(final_zoom, top);
    FitGeometry {
        scale,
        top,
        bottom,
        label_h,
        gap,
        ribbon_pad,
        floating: floating_placements,
    }
}

/// Lays out one display's rows zoomed out enough to show every virtual
/// workspace row and every window in every strip on screen simultaneously,
/// while keeping windows arranged in their strips.
///
/// Returns `None` when `normal` already fits everything on screen, so swiping
/// up from normal overview doesn't pointlessly shrink already-visible windows.
#[allow(clippy::cast_precision_loss, reason = "row counts are tiny")]
pub fn layout_display_fit<K: Clone>(
    size: (f64, f64),
    strips: &[StripInput<K>],
    floating: &[FloatingInput<K>],
    normal: &DisplayLayout<K>,
    metrics: &Metrics,
) -> Option<DisplayLayout<K>> {
    if strips.is_empty() || fits_in_view(normal) {
        return None;
    }
    let (width, height) = size;
    let strip_spans: Vec<(f64, f64)> = strips
        .iter()
        .map(|strip| {
            strip.windows.iter().fold((0.0_f64, width), |(lo, hi), w| {
                (
                    lo.min(w.layout_frame.x),
                    hi.max(w.layout_frame.x + w.layout_frame.w),
                )
            })
        })
        .collect();
    let max_span_w = strip_spans
        .iter()
        .map(|&(lo, hi)| (hi - lo).max(width))
        .fold(width, f64::max);
    let row_count = strips.len() as f64;
    let normal_scale = normal.scale.max(f64::EPSILON);
    let FitGeometry {
        scale,
        top,
        bottom,
        label_h,
        gap,
        ribbon_pad,
        floating: floating_placements,
    } = solve_fit_geometry(size, floating, row_count, max_span_w, normal_scale, metrics);

    let card_gap = metrics.card_gap * (scale / normal_scale).clamp(0.25, 1.0);
    let (strip_w, strip_h) = (width * scale, height * scale);
    let section_h = label_h + strip_h + gap;
    let active_row = strips.iter().position(|s| s.active).unwrap_or(0);
    let usable = (height - top - bottom).max(1.0);
    let total_h = row_count * (label_h + strip_h) + (row_count - 1.0) * gap;
    let base_y = if total_h <= usable {
        top + (usable - total_h) / 2.0
    } else {
        let centre = section_h * active_row as f64 + label_h + strip_h / 2.0;
        top - (centre - usable / 2.0)
    };

    let ribbon_w = (width - 2.0 * ribbon_pad).max(1.0);
    let placements = strips
        .iter()
        .zip(strip_spans)
        .enumerate()
        .map(|(row, (strip, (span_min, span_max)))| {
            let section_y = base_y + section_h * row as f64;
            let scaled_span = (span_max - span_min) * scale;
            // Centre this strip's full content span inside the ribbon so
            // asymmetric strips use the full screen width without changing
            // committed pan offsets.
            let content_left = ribbon_pad + (ribbon_w - scaled_span) / 2.0;
            let viewport_x = content_left - span_min * scale;
            let label = Rect::new(
                content_left.max(ribbon_pad),
                section_y,
                scaled_span.min(ribbon_w).max(strip_w),
                label_h,
            );
            let viewport_overview = Rect::new(viewport_x, section_y + label_h, strip_w, strip_h);
            let ribbon = Rect::new(ribbon_pad, viewport_overview.y, ribbon_w, strip_h);
            let row_offset = (row as f64 - active_row as f64) * height;
            let viewport_rest = Rect::new(0.0, row_offset, width, height);
            let windows =
                place_strip_windows(strip, viewport_overview, scale, card_gap, row_offset);
            let left_edge = ribbon.x - 0.5;
            let right_edge = ribbon.x + ribbon.w + 0.5;
            let centered_in_ribbon = windows
                .iter()
                .all(|w| w.overview.x >= left_edge && w.overview.x + w.overview.w <= right_edge);

            StripPlacement {
                virtual_index: strip.virtual_index,
                active: strip.active,
                label,
                viewport_rest,
                viewport_overview,
                ribbon,
                pan: 0.0,
                view_pan: None,
                centered_in_ribbon,
                windows,
            }
        })
        .collect();

    Some(DisplayLayout {
        size,
        scale,
        scroll: 0.0,
        view_scroll: None,
        margins: (top, bottom),
        work_area: normal.work_area,
        auto_center: normal.auto_center,
        fit_all: true,
        strips: placements,
        floating: floating_placements,
    })
}

impl<K> StripPlacement<K> {
    /// Horizontal pan currently displayed in the overview, in overview points.
    /// Returns `0.0` for Fit-All rows whose cards already sit inside `ribbon`,
    /// so committed manual pans from Normal zoom never shift fitted strips
    /// off-screen.
    pub fn shown_pan(&self) -> f64 {
        if self.centered_in_ribbon {
            0.0
        } else {
            self.view_pan.unwrap_or(self.pan)
        }
    }

    /// Horizontal pan committed back to the ECS strip. When `picked` is `true`
    /// and keyboard centering is active on this row, any earlier trackpad pan
    /// is ignored so the picked window lands at paneru's normal strip position.
    fn committed_pan(&self, picked: bool) -> f64 {
        if picked && self.view_pan.is_some() {
            0.0
        } else {
            self.pan
        }
    }
}

impl<K: PartialEq> StripPlacement<K> {
    /// Shift, in display points, that brings tiled window `focus` to where
    /// paneru will place it on close from the committed pan:
    /// - When `center` is `true` and the row has no committed manual pan,
    ///   centres `focus` on the display, clamped to `work_area`.
    /// - Otherwise, shifts by the shortfall needed to bring `focus` inside
    ///   `work_area`.
    fn focus_shift_points(
        &self,
        focus: &K,
        scale: f64,
        work_area: (f64, f64),
        display_width: f64,
        picked: bool,
        center: bool,
    ) -> f64 {
        let pan = self.committed_pan(picked) / scale;
        self.windows
            .iter()
            .find(|w| &w.key == focus)
            .map_or(0.0, |w| {
                let panned = w.layout.offset(pan, 0.0);
                if center && pan.abs() < 0.5 {
                    centering_shift(&panned, display_width, work_area)
                } else {
                    exposing_shift(&panned, work_area)
                }
            })
    }
}

impl<K> DisplayLayout<K> {
    /// Vertical scroll currently displayed in the overview, in points.
    pub fn shown_scroll(&self) -> f64 {
        self.view_scroll.unwrap_or(self.scroll)
    }

    /// Row index whose band contains the display-local point.
    pub fn strip_at(&self, x: f64, y: f64) -> Option<usize> {
        let y = y + self.shown_scroll();
        self.strips.iter().position(|strip| {
            let band = &strip.ribbon;
            x >= 0.0 && x < self.size.0 && y >= strip.label.y && y < band.y + band.h
        })
    }

    /// Scrolls the stack. The range always lets the first and the last row
    /// be brought to the middle of the display, and extends to the margins
    /// when the stack overflows. Returns whether anything moved.
    pub fn scroll_by(&mut self, dy: f64) -> bool {
        let (min, max) = self.scroll_range();
        let current = self.shown_scroll();
        let next = (current + dy).clamp(min, max);
        let moved = (next - current).abs() > f64::EPSILON;
        if moved {
            self.scroll = next;
            self.view_scroll = None;
        }
        moved
    }

    /// The `(min, max)` scroll the stack can take.
    pub fn scroll_range(&self) -> (f64, f64) {
        let (Some(first), Some(last)) = (self.strips.first(), self.strips.last()) else {
            return (0.0, 0.0);
        };
        let (top, bottom) = self.margins;
        let content_top = first.label.y;
        let content_bottom = last.viewport_overview.y + last.viewport_overview.h;
        if self.fit_all && content_top >= top - 0.5 && content_bottom <= self.size.1 - bottom + 0.5
        {
            return (0.0, 0.0);
        }
        let middle = top + (self.size.1 - top - bottom) / 2.0;
        let centre = |s: &StripPlacement<K>| s.viewport_overview.centre().1;
        let min = (content_top - top).min(centre(first) - middle).min(0.0);
        let max = (content_bottom - (self.size.1 - bottom))
            .max(centre(last) - middle)
            .max(0.0);
        (min, max)
    }

    /// Pans one strip's tiled columns within the range paneru itself lets a
    /// strip scroll (its edge rule): a strip wider than the work area keeps
    /// its first column at or past the left edge and its last at or past the
    /// right edge; a narrower one stays pinned left. The current offset is
    /// always allowed, whatever placed it.
    pub fn pan_by(&mut self, row: usize, dx: f64) -> bool {
        let (lo, hi) = self.pan_range(row);
        let Some(strip) = self.strips.get_mut(row) else {
            return false;
        };
        let current = strip.shown_pan();
        // When keyboard centering parked a strip outside the manual pan range
        // (e.g. a narrow strip or the first/last column centered), ignore
        // scrolls that have nowhere valid to pan or push further off-edge.
        if (hi - lo).abs() <= f64::EPSILON
            || (current > hi && dx >= 0.0)
            || (current < lo && dx <= 0.0)
        {
            return false;
        }
        let next = (current + dx).clamp(lo, hi);
        let moved = (next - current).abs() > f64::EPSILON;
        if moved {
            strip.pan = next;
            strip.view_pan = None;
        }
        moved
    }

    /// Visually centres `target`'s row vertically and `target`'s card
    /// horizontally in the middle of the overview viewport without altering
    /// the committed manual `scroll` / `pan` offsets.
    ///
    /// Returns whether the displayed scroll or pan changed.
    pub fn center_window(&mut self, target: &K) -> bool
    where
        K: PartialEq,
    {
        let Some((row, card_centre_x, viewport_centre_x, viewport_centre_y)) =
            self.strips.iter().enumerate().find_map(|(row, strip)| {
                let window = strip.windows.iter().find(|w| &w.key == target)?;
                Some((
                    row,
                    window.overview.centre().0,
                    strip.viewport_overview.centre().0,
                    strip.viewport_overview.centre().1,
                ))
            })
        else {
            return false;
        };
        let (top, bottom) = self.margins;
        let middle_y = top + (self.size.1 - top - bottom) / 2.0;
        let (min_scroll, max_scroll) = self.scroll_range();
        let next_scroll = (viewport_centre_y - middle_y).clamp(min_scroll, max_scroll);
        let scrolled = (next_scroll - self.shown_scroll()).abs() > f64::EPSILON;
        if scrolled {
            self.view_scroll = Some(next_scroll);
        }

        // In fit-all mode, keep a strip stationary when every card in the row
        // already fits inside its ribbon so keyboard navigation moves the
        // selection ring across the grid without sliding the whole row off-centre.
        let strip = &mut self.strips[row];
        let panned = if self.fit_all && strip.centered_in_ribbon {
            false
        } else {
            let next_pan = viewport_centre_x - card_centre_x;
            let changed = (next_pan - strip.shown_pan()).abs() > f64::EPSILON;
            if changed {
                strip.view_pan = Some(next_pan);
            }
            changed
        };

        scrolled || panned
    }

    /// The `(min, max)` pan of one row, in overview points.
    pub fn pan_range(&self, row: usize) -> (f64, f64) {
        let Some(strip) = self.strips.get(row) else {
            return (0.0, 0.0);
        };
        if strip.centered_in_ribbon {
            return (0.0, 0.0);
        }
        let (left, right) = strip
            .windows
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, r), w| {
                (l.min(w.layout.x), r.max(w.layout.x + w.layout.w))
            });
        if left > right {
            return (0.0, 0.0);
        }
        // In display points, then scaled: pans are overview points.
        let (area_left, area_right) = self.work_area;
        let pinned_left = area_left - left;
        let lo = if right - left > area_right - area_left {
            area_right - right
        } else {
            pinned_left
        };
        (lo.min(0.0) * self.scale, pinned_left.max(0.0) * self.scale)
    }

    /// How far, in points, closing into `row` with picked window `focus`
    /// shifts it past its committed pan (centring when `auto_center` is
    /// enabled and the row has no committed manual pan, else exposing by the
    /// shortfall): see [`reanchor`].
    pub fn focus_shift_points(&self, row: usize, focus: &K) -> f64
    where
        K: PartialEq,
    {
        self.strips.get(row).map_or(0.0, |strip| {
            strip.focus_shift_points(
                focus,
                self.scale.max(f64::EPSILON),
                self.work_area,
                self.size.0,
                true,
                self.auto_center,
            )
        })
    }

    /// A row's committed manual pan in display points: how far committing it
    /// moves the strip.
    pub fn pan_points(&self, row: usize) -> f64 {
        self.committed_pan_points(row, false)
    }

    /// A row's committed pan in display points; when `picked` is `true` and
    /// the row was keyboard-centered, returns `0.0` so the picked window lands
    /// at paneru's normal strip position.
    pub fn committed_pan_points(&self, row: usize, picked: bool) -> f64 {
        self.strips.get(row).map_or(0.0, |strip| {
            strip.committed_pan(picked) / self.scale.max(f64::EPSILON)
        })
    }
}

/// An arrow key's direction, for moving the overview's selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// A keyboard navigation move inside the open overview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverviewMove {
    /// Step one card (or display) in a cardinal direction.
    Step(Direction),
    /// Jump to the first (leftmost) card in the current row.
    RowFirst,
    /// Jump to the last (rightmost) card in the current row.
    RowLast,
    /// Jump to the first (topmost) row on the current display.
    StripFirst,
    /// Jump to the last (bottommost) row on the current display.
    StripLast,
}

/// Destination for a cross-virtual-workspace move triggered while the overview is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualMoveTarget {
    Direction(crate::commands::Direction),
    Number(u32),
}

/// Window commands handled by the open overview instead of the normal handlers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverviewCommand {
    /// Moves the overview's selection highlight without altering layout.
    Move(OverviewMove),
    /// Moves the selected window to another virtual workspace on its display.
    VirtualMove {
        target: VirtualMoveTarget,
        follow: bool,
    },
    /// Swaps the selected window within its row (or within its vertical stack).
    Swap(crate::commands::Direction),
    /// Moves the selected window to the next display's active row.
    ToNextDisplay { follow: bool },
    /// Moves the selected window to a specific display's active row.
    ToDisplay { display_id: u32, follow: bool },
}

/// The overview command a window operation stands for while the overview is
/// open, if any:
/// - focus west/east go left/right, focus first/last jump to row ends, focus
///   north/south and directional virtual-workspace switches go up/down, and
///   virtual first/last jump to the first/last row;
/// - virtual moves, swaps, and display moves rearrange the selected card.
pub fn overview_command(op: &crate::commands::Operation) -> Option<OverviewCommand> {
    use crate::commands::{Direction as Towards, MoveFocus, Operation};
    match op {
        Operation::Focus(towards) => match towards {
            Towards::West => Some(OverviewCommand::Move(OverviewMove::Step(Direction::Left))),
            Towards::East => Some(OverviewCommand::Move(OverviewMove::Step(Direction::Right))),
            Towards::North => Some(OverviewCommand::Move(OverviewMove::Step(Direction::Up))),
            Towards::South => Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down))),
            Towards::First => Some(OverviewCommand::Move(OverviewMove::RowFirst)),
            Towards::Last => Some(OverviewCommand::Move(OverviewMove::RowLast)),
            Towards::Nth(_) => None,
        },
        Operation::Virtual(towards) => match towards {
            Towards::North | Towards::West => {
                Some(OverviewCommand::Move(OverviewMove::Step(Direction::Up)))
            }
            Towards::South | Towards::East => {
                Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down)))
            }
            Towards::First => Some(OverviewCommand::Move(OverviewMove::StripFirst)),
            Towards::Last => Some(OverviewCommand::Move(OverviewMove::StripLast)),
            Towards::Nth(_) => None,
        },
        Operation::FocusOrVirtual(Towards::North) => {
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Up)))
        }
        Operation::FocusOrVirtual(Towards::South) => {
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down)))
        }
        Operation::VirtualMove(direction, move_focus) if !matches!(direction, Towards::Nth(_)) => {
            Some(OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Direction(direction.clone()),
                follow: matches!(move_focus, MoveFocus::Follow),
            })
        }
        Operation::VirtualMoveNumber(index, move_focus) => Some(OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Number(*index),
            follow: matches!(move_focus, MoveFocus::Follow),
        }),
        Operation::Swap(direction) => Some(OverviewCommand::Swap(direction.clone())),
        Operation::ToNextDisplay(move_focus) => Some(OverviewCommand::ToNextDisplay {
            follow: matches!(move_focus, MoveFocus::Follow),
        }),
        Operation::ToDisplay(display_id, move_focus) => Some(OverviewCommand::ToDisplay {
            display_id: *display_id,
            follow: matches!(move_focus, MoveFocus::Follow),
        }),
        _ => None,
    }
}

/// Centre of a row's card where it shows while open: it moves with the
/// row's displayed pan.
fn shown_centre<K>(strip: &StripPlacement<K>, window: &WindowPlacement<K>) -> (f64, f64) {
    let f = &window.overview;
    (f.x + strip.shown_pan() + f.w / 2.0, f.y + f.h / 2.0)
}

/// The window next to `from` in `direction`, as the cards sit on screen,
/// among those `allowed` (the search's matches, or all). Only the rows'
/// windows: the floating shelf is not walked.
///
/// Left and right stay in `from`'s row and take the nearest card that way.
/// Up and down move within a stacked column first, then go to the nearest
/// row that way with an allowed card and take its card closest
/// horizontally. `None` at an edge.
pub fn neighbour<K: PartialEq + Clone>(
    layout: &DisplayLayout<K>,
    from: &K,
    direction: Direction,
    allowed: impl Fn(&K) -> bool,
) -> Option<(usize, K)> {
    let (row, here, half_width) = layout.strips.iter().enumerate().find_map(|(row, strip)| {
        let window = strip.windows.iter().find(|w| &w.key == from)?;
        Some((row, shown_centre(strip, window), window.overview.w / 2.0))
    })?;
    let candidates = |row: usize| {
        let strip = &layout.strips[row];
        strip
            .windows
            .iter()
            .filter(|w| &w.key != from && allowed(&w.key))
            .map(move |w| (shown_centre(strip, w), w.key.clone()))
    };
    let closest = |items: Vec<((f64, f64), K)>, distance: &dyn Fn((f64, f64)) -> (f64, f64)| {
        items
            .into_iter()
            .min_by(|(a, _), (b, _)| {
                distance(*a)
                    .partial_cmp(&distance(*b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(_, key)| key)
    };
    match direction {
        Direction::Left | Direction::Right => {
            let sign = if direction == Direction::Right {
                1.0
            } else {
                -1.0
            };
            let ahead: Vec<_> = candidates(row)
                .filter(|((x, _), _)| (x - here.0) * sign > 1.0)
                .collect();
            let key = closest(ahead, &|(x, y)| ((x - here.0).abs(), (y - here.1).abs()))?;
            Some((row, key))
        }
        Direction::Up | Direction::Down => {
            let sign = if direction == Direction::Down {
                1.0
            } else {
                -1.0
            };
            // A stacked window above or below, in the same column, first.
            let stacked: Vec<_> = candidates(row)
                .filter(|((x, y), _)| (y - here.1) * sign > 1.0 && (x - here.0).abs() < half_width)
                .collect();
            if let Some(key) = closest(stacked, &|(x, y)| ((y - here.1).abs(), (x - here.0).abs()))
            {
                return Some((row, key));
            }
            let rows: Box<dyn Iterator<Item = usize>> = if direction == Direction::Down {
                Box::new(row + 1..layout.strips.len())
            } else {
                Box::new((0..row).rev())
            };
            rows.into_iter().find_map(|row| {
                let items: Vec<_> = candidates(row).collect();
                let key = closest(items, &|(x, y)| ((x - here.0).abs(), (y - here.1).abs()))?;
                Some((row, key))
            })
        }
    }
}

/// Cross-display extension of [`neighbour`]: moves within `from_display`
/// first, and at its edge steps onto the nearest display in `direction` that
/// holds an `allowed` tiled window.
pub fn neighbour_across_displays<K: PartialEq + Clone>(
    displays: &[(Rect, &DisplayLayout<K>)],
    from_display: usize,
    from: &K,
    direction: Direction,
    allowed: impl Fn(&K) -> bool,
) -> Option<(usize, usize, K)> {
    let &(from_bounds, from_layout) = displays.get(from_display)?;
    if let Some((row, key)) = neighbour(from_layout, from, direction, &allowed) {
        return Some((from_display, row, key));
    }
    let (fx, fy) = from_bounds.centre();
    let (target_display, (_, target_layout)) = displays
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != from_display)
        .filter(|(_, (_, layout))| {
            layout
                .strips
                .iter()
                .any(|strip| strip.windows.iter().any(|w| allowed(&w.key)))
        })
        .filter(|(_, (bounds, _))| {
            let (cx, cy) = bounds.centre();
            match direction {
                Direction::Right => cx - fx > 1.0,
                Direction::Left => fx - cx > 1.0,
                Direction::Down => cy - fy > 1.0,
                Direction::Up => fy - cy > 1.0,
            }
        })
        .min_by(|(_, (a, _)), (_, (b, _))| {
            let ka = display_step_key(from_bounds, *a, direction);
            let kb = display_step_key(from_bounds, *b, direction);
            ka.0.cmp(&kb.0)
                .then_with(|| ka.1.total_cmp(&kb.1))
                .then_with(|| ka.2.total_cmp(&kb.2))
        })?;
    let (row, key) = entry_window(target_layout, direction, &allowed)?;
    Some((target_display, row, key))
}

/// Navigates the overview selection from `(from_display, from)` according to
/// `movement`, skipping cards rejected by `allowed` (e.g. non-matching cards
/// while a search is active).
///
/// - [`OverviewMove::Step`] moves to the neighbouring card, crossing onto an
///   adjacent display at the outer edge.
/// - [`OverviewMove::RowFirst`] / [`OverviewMove::RowLast`] jump to the
///   leftmost / rightmost allowed card in the current row (top window in a
///   stacked column, matching `LayoutStrip::first` / `last`).
/// - [`OverviewMove::StripFirst`] / [`OverviewMove::StripLast`] jump to the
///   first / last row on `from_display` holding an allowed card, picking the
///   card closest horizontally to `from` (or `None` when already on that row).
pub fn navigate_across_displays<K: PartialEq + Clone>(
    displays: &[(Rect, &DisplayLayout<K>)],
    from_display: usize,
    from: &K,
    movement: OverviewMove,
    allowed: impl Fn(&K) -> bool,
) -> Option<(usize, usize, K)> {
    match movement {
        OverviewMove::Step(direction) => {
            neighbour_across_displays(displays, from_display, from, direction, allowed)
        }
        OverviewMove::RowFirst | OverviewMove::RowLast => {
            let &(_, layout) = displays.get(from_display)?;
            let row = layout
                .strips
                .iter()
                .position(|strip| strip.windows.iter().any(|w| &w.key == from))?;
            let strip = &layout.strips[row];
            let first = movement == OverviewMove::RowFirst;
            let key = strip
                .windows
                .iter()
                .filter(|w| allowed(&w.key))
                .min_by(|a, b| {
                    let (ax, ay) = shown_centre(strip, a);
                    let (bx, by) = shown_centre(strip, b);
                    let x_cmp = if first {
                        ax.total_cmp(&bx)
                    } else {
                        bx.total_cmp(&ax)
                    };
                    x_cmp.then_with(|| ay.total_cmp(&by))
                })?
                .key
                .clone();
            Some((from_display, row, key))
        }
        OverviewMove::StripFirst | OverviewMove::StripLast => {
            let &(_, layout) = displays.get(from_display)?;
            let (from_row, here) = layout.strips.iter().enumerate().find_map(|(row, strip)| {
                let window = strip.windows.iter().find(|w| &w.key == from)?;
                Some((row, shown_centre(strip, window)))
            })?;
            let row_has_allowed =
                |row: usize| layout.strips[row].windows.iter().any(|w| allowed(&w.key));
            let target_row = if movement == OverviewMove::StripFirst {
                (0..layout.strips.len()).find(|&row| row_has_allowed(row))?
            } else {
                (0..layout.strips.len())
                    .rev()
                    .find(|&row| row_has_allowed(row))?
            };
            if target_row == from_row {
                return None;
            }
            let strip = &layout.strips[target_row];
            let key = strip
                .windows
                .iter()
                .filter(|w| allowed(&w.key))
                .min_by(|a, b| {
                    let (ax, ay) = shown_centre(strip, a);
                    let (bx, by) = shown_centre(strip, b);
                    (ax - here.0)
                        .abs()
                        .total_cmp(&(bx - here.0).abs())
                        .then_with(|| (ay - here.1).abs().total_cmp(&(by - here.1).abs()))
                })?
                .key
                .clone();
            Some((from_display, target_row, key))
        }
    }
}

fn display_step_key(from: Rect, candidate: Rect, direction: Direction) -> (bool, f64, f64) {
    let (fx, fy) = from.centre();
    let (cx, cy) = candidate.centre();
    match direction {
        Direction::Left | Direction::Right => {
            let y_overlap =
                (from.y + from.h).min(candidate.y + candidate.h) - from.y.max(candidate.y) > 0.0;
            (!y_overlap, (cx - fx).abs(), (cy - fy).abs())
        }
        Direction::Up | Direction::Down => {
            let x_overlap =
                (from.x + from.w).min(candidate.x + candidate.w) - from.x.max(candidate.x) > 0.0;
            (!x_overlap, (cy - fy).abs(), (cx - fx).abs())
        }
    }
}

/// First card landed on when crossing into `layout` from `direction`.
fn entry_window<K: Clone>(
    layout: &DisplayLayout<K>,
    direction: Direction,
    allowed: &impl Fn(&K) -> bool,
) -> Option<(usize, K)> {
    let row_has_allowed = |row: usize| layout.strips[row].windows.iter().any(|w| allowed(&w.key));
    let row = match direction {
        Direction::Left | Direction::Right => {
            let anchor = shown_middle_row(layout)
                .or_else(|| layout.strips.iter().position(|s| s.active))
                .unwrap_or(0);
            (0..layout.strips.len())
                .filter(|&row| row_has_allowed(row))
                .min_by_key(|&row| row.abs_diff(anchor))?
        }
        Direction::Down => (0..layout.strips.len()).find(|&row| row_has_allowed(row))?,
        Direction::Up => (0..layout.strips.len())
            .rev()
            .find(|&row| row_has_allowed(row))?,
    };
    let strip = &layout.strips[row];
    let middle_x = layout.size.0 / 2.0;
    let key = strip
        .windows
        .iter()
        .filter(|w| allowed(&w.key))
        .min_by(|a, b| {
            let (ax, ay) = shown_centre(strip, a);
            let (bx, by) = shown_centre(strip, b);
            match direction {
                Direction::Right => ax.total_cmp(&bx).then_with(|| ay.total_cmp(&by)),
                Direction::Left => bx.total_cmp(&ax).then_with(|| ay.total_cmp(&by)),
                Direction::Up | Direction::Down => (ax - middle_x)
                    .abs()
                    .total_cmp(&(bx - middle_x).abs())
                    .then_with(|| ay.total_cmp(&by)),
            }
        })?
        .key
        .clone();
    Some((row, key))
}

fn middle_row_at<K>(layout: &DisplayLayout<K>, scroll: f64) -> Option<usize> {
    if layout.fit_all && scroll.abs() < 0.5 {
        return layout.strips.iter().position(|s| s.active);
    }
    let (top, bottom) = layout.margins;
    let middle = top + (layout.size.1 - top - bottom) / 2.0 + scroll;
    let distance = |s: &StripPlacement<K>| (s.viewport_overview.centre().1 - middle).abs();
    layout
        .strips
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)))
        .map(|(row, _)| row)
}

/// The row whose strip sits nearest the middle of the screen at the
/// committed manual scroll: the one the overview closes into without a pick.
pub fn middle_row<K>(layout: &DisplayLayout<K>) -> Option<usize> {
    middle_row_at(layout, layout.scroll)
}

/// The row whose strip currently sits nearest the middle of the screen,
/// accounting for keyboard-driven preview scroll (`view_scroll`).
pub fn shown_middle_row<K>(layout: &DisplayLayout<K>) -> Option<usize> {
    middle_row_at(layout, layout.shown_scroll())
}

/// Whether two layouts put everything in the same place (within half a
/// point), so a relayout can be skipped.
pub fn same_geometry<K: PartialEq>(a: &DisplayLayout<K>, b: &DisplayLayout<K>) -> bool {
    let close = |x: &Rect, y: &Rect| {
        (x.x - y.x).abs() < 0.5
            && (x.y - y.y).abs() < 0.5
            && (x.w - y.w).abs() < 0.5
            && (x.h - y.h).abs() < 0.5
    };
    let same_window = |w: &WindowPlacement<K>, v: &WindowPlacement<K>| {
        w.key == v.key && w.focused == v.focused && close(&w.overview, &v.overview)
    };
    a.strips.len() == b.strips.len()
        && a.floating.len() == b.floating.len()
        && a.floating
            .iter()
            .zip(&b.floating)
            .all(|(w, v)| same_window(w, v))
        && a.strips.iter().zip(&b.strips).all(|(s, t)| {
            s.virtual_index == t.virtual_index
                && s.active == t.active
                && close(&s.viewport_overview, &t.viewport_overview)
                && s.windows.len() == t.windows.len()
                && s.windows
                    .iter()
                    .zip(&t.windows)
                    .all(|(w, v)| same_window(w, v))
        })
}

/// What a click in the open overview landed on.
#[derive(Clone, Debug, PartialEq)]
pub enum Hit<K> {
    Window { key: K, virtual_index: u32 },
    Floating { key: K },
    Strip { virtual_index: u32 },
    Background,
}

/// Hit-tests a display-local point against the fully open layout. Pinned
/// floating shelf cards win first; tiled windows win over their strip and are
/// clipped to the strip's ribbon.
pub fn hit_test<K: Clone>(layout: &DisplayLayout<K>, x: f64, y: f64) -> Hit<K> {
    if let Some(window) = layout
        .floating
        .iter()
        .rev()
        .find(|w| w.overview.contains(x, y))
    {
        return Hit::Floating {
            key: window.key.clone(),
        };
    }
    let y = y + layout.shown_scroll();
    layout
        .strips
        .iter()
        .find(|strip| strip.ribbon.contains(x, y))
        .map_or(Hit::Background, |strip| {
            strip
                .windows
                .iter()
                .rev()
                .find(|w| w.overview.contains(x - strip.shown_pan(), y))
                .map_or(
                    Hit::Strip {
                        virtual_index: strip.virtual_index,
                    },
                    |window| Hit::Window {
                        key: window.key.clone(),
                        virtual_index: strip.virtual_index,
                    },
                )
        })
}

/// Windows whose card is on screen (or within `margin` of it, so cards just
/// scrolled away don't stop and restart) once the overview is fully open,
/// given the current displayed scroll and pans.
pub fn visible_windows<K>(layout: &DisplayLayout<K>, margin: f64) -> Vec<i32> {
    let screen = Rect::new(
        -margin,
        layout.shown_scroll() - margin,
        layout.size.0 + 2.0 * margin,
        layout.size.1 + 2.0 * margin,
    );
    layout
        .strips
        .iter()
        .flat_map(|strip| {
            let pan = strip.shown_pan();
            strip
                .windows
                .iter()
                .filter(move |w| w.overview.offset(pan, 0.0).intersects(&screen))
        })
        .chain(&layout.floating)
        .map(|w| w.window_id)
        .collect()
}

/// Re-anchors a layout on another row so closing into it lands its windows
/// where paneru will really put them while the other rows slide off.
///
/// Tiled windows rest at their layout frames. When `focus` names a window
/// of that row, the row is first shifted the way paneru scrolls a strip to
/// expose a newly focused window (by the shortfall only, see
/// `layout::origin_exposing`), so picking a card that was scrolled out of
/// view doesn't land on the old scroll and then jump. Floating windows live
/// outside the strips (`layout.floating`) and keep their real rest frames.
#[allow(clippy::cast_precision_loss, reason = "row counts are tiny")]
pub fn reanchor<K: Clone + PartialEq>(
    layout: &mut DisplayLayout<K>,
    virtual_index: u32,
    focus: Option<&K>,
    picked: bool,
) {
    let Some(anchor) = layout
        .strips
        .iter()
        .position(|s| s.virtual_index == virtual_index)
    else {
        return;
    };
    let (width, height) = layout.size;
    let work_area = layout.work_area;
    let scale = layout.scale.max(f64::EPSILON);
    let center = picked && layout.auto_center;
    for (row, strip) in layout.strips.iter_mut().enumerate() {
        let row_offset = (row as f64 - anchor as f64) * height;
        let was_active = strip.active;
        strip.active = row == anchor;
        strip.viewport_rest = Rect::new(0.0, row_offset, width, height);
        // What the user manually panned to is where the strip is left;
        // keyboard-only centering is visual preview and is not committed.
        let picked_row = picked && strip.active;
        let pan = strip.committed_pan(picked_row) / scale;
        let shift = if strip.active {
            focus.map_or(0.0, |key| {
                strip.focus_shift_points(key, scale, work_area, width, picked_row, center)
            })
        } else {
            0.0
        };
        // Staying on the row that was open with nothing to scroll: the
        // windows go back exactly where they were taken from.
        if !(was_active && strip.active && (shift + pan).abs() < 0.5) {
            let dx = pan + shift;
            for window in &mut strip.windows {
                window.rest = window.layout.offset(dx, row_offset);
            }
        }
    }
}

/// Horizontal shift that centres `frame` on a display of width
/// `display_width`, clamped to `area` (mirroring `reshuffle_layout_strip`).
pub fn centering_shift(frame: &Rect, display_width: f64, area: (f64, f64)) -> f64 {
    let (left, right) = area;
    let desired = display_width / 2.0 - frame.w / 2.0;
    let far = right - frame.w;
    let (min, max) = (left.min(far), left.max(far));
    desired.clamp(min, max) - frame.x
}

/// Horizontal shift that brings `frame` inside `area`, moving only by what
/// hangs over an edge — the same clamp as `layout::clamp_origin_to_viewport`
/// (a window wider than the area may sit anywhere that keeps it covering).
pub fn exposing_shift(frame: &Rect, area: (f64, f64)) -> f64 {
    let (left, right) = area;
    let far = right - frame.w;
    let (min, max) = (left.min(far), left.max(far));
    frame.x.clamp(min, max) - frame.x
}

// ── Transition spring ───────────────────────────────────────────────────

/// Critically damped spring on the overview progress (0 = closed, 1 = open).
///
/// The same parameters are handed to `CASpringAnimation` (mass 1, stiffness
/// ω², damping 2ω) so Core Animation animates on the render server, while
/// this closed form tells the ECS where the animation is at any instant —
/// needed to retarget mid-flight and to resume a gesture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub from: f64,
    pub to: f64,
    /// Initial velocity in progress units per second.
    pub velocity: f64,
    pub omega: f64,
}

/// Seconds for the spring to get to within ~0.1% of its target.
pub const SPRING_RESPONSE: f64 = 0.3;

/// Share of a transition's travel left when it ends; see
/// [`Spring::visible_duration`].
pub const VISIBLE_REMAINDER: f64 = 0.005;

impl Spring {
    pub fn new(from: f64, to: f64, velocity: f64, response: f64) -> Self {
        Self {
            from,
            to,
            velocity,
            omega: std::f64::consts::TAU / response.max(0.01),
        }
    }

    pub fn value(&self, t: f64) -> f64 {
        let d = self.from - self.to;
        let w = self.omega;
        self.to + (-w * t).exp() * (d + (w * d + self.velocity) * t)
    }

    pub fn velocity_at(&self, t: f64) -> f64 {
        let d = self.from - self.to;
        let w = self.omega;
        (-w * t).exp() * (self.velocity - w * (w * d + self.velocity) * t)
    }

    pub fn stiffness(&self) -> f64 {
        self.omega * self.omega
    }

    pub fn damping(&self) -> f64 {
        2.0 * self.omega
    }

    /// `CASpringAnimation.initialVelocity` is in units of the total
    /// distance travelled per second.
    pub fn normalized_velocity(&self) -> f64 {
        let span = self.to - self.from;
        if span.abs() < 1e-6 {
            0.0
        } else {
            self.velocity / span
        }
    }

    /// How long the transition is shown for: until what's left of the travel
    /// stays too small to see ([`VISIBLE_REMAINDER`]), well before the spring
    /// settles in full. Scanning from the end avoids truncating a high-velocity
    /// transition at an early overshoot crossing of `to`.
    pub fn visible_duration(&self) -> f64 {
        const STEP: f64 = 1.0 / 240.0;
        const MAX_STEPS: u32 = 720;
        let left = VISIBLE_REMAINDER * (self.to - self.from).abs().max(f64::EPSILON);
        let settled_step = (0..MAX_STEPS)
            .rev()
            .find(|&step| (self.value(f64::from(step) * STEP) - self.to).abs() >= left)
            .map_or(0, |step| step + 1);
        // A zero duration means Core Animation's default (0.25 s).
        (f64::from(settled_step) * STEP).max(1.0 / 120.0)
    }

    /// Time until both displacement and velocity are negligible.
    #[cfg(test)]
    pub fn settling_duration(&self) -> f64 {
        let mut t = 0.0;
        while t < 3.0 {
            if (self.value(t) - self.to).abs() < 1e-3 && self.velocity_at(t).abs() < 1e-2 {
                return t;
            }
            t += 1.0 / 240.0;
        }
        t
    }
}

// ── Gesture scrubbing ───────────────────────────────────────────────────

fn rubber_band_with_limit(progress: f64, limit: f64) -> f64 {
    let band = |excess: f64| limit * excess / (limit + excess);
    if progress > 1.0 {
        1.0 + band(progress - 1.0)
    } else if progress < 0.0 {
        -band(-progress)
    } else {
        progress
    }
}

/// Soft limit past either end while scrubbing, so dragging beyond fully
/// open/closed resists instead of stopping dead.
pub fn rubber_band(progress: f64) -> f64 {
    rubber_band_with_limit(progress, 0.15)
}

/// Soft resistance past either end of the Normal (`0.0`) ↔ Fit-All (`1.0`)
/// zoom scrub. Uses a tighter limit than [`rubber_band`] so small fit-all
/// cards never over-shrink or invert.
pub fn zoom_rubber_band(progress: f64) -> f64 {
    rubber_band_with_limit(progress, 0.06)
}

/// Whether a released gesture should settle open (`true`) or closed.
/// A decisive flick wins over position; otherwise project a short way
/// along the current velocity and round.
pub fn release_opens(progress: f64, velocity: f64) -> bool {
    const FLICK: f64 = 0.5;
    if velocity >= FLICK {
        true
    } else if velocity <= -FLICK {
        false
    } else {
        progress + 0.15 * velocity >= 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (f64, f64) = (1600.0, 1000.0);

    fn window(key: u32, x: f64, real: Option<Rect>) -> WindowInput<u32> {
        WindowInput {
            key,
            window_id: key.cast_signed(),
            layout_frame: Rect::new(x, 30.0, 800.0, 970.0),
            real_frame: real,
            focused: false,
        }
    }

    fn layout_strips(rows: &[StripInput<u32>]) -> DisplayLayout<u32> {
        layout_display(SIZE, rows, &[], 1.0, &Metrics::default())
    }

    fn strips() -> Vec<StripInput<u32>> {
        vec![
            StripInput {
                virtual_index: 0,
                active: false,
                windows: vec![window(1, 0.0, None)],
            },
            StripInput {
                virtual_index: 1,
                active: true,
                windows: vec![
                    window(2, 0.0, Some(Rect::new(0.0, 30.0, 800.0, 970.0))),
                    // Scrolled off to the right: real frame is a sliver.
                    window(3, 1700.0, Some(Rect::new(1590.0, 30.0, 800.0, 970.0))),
                ],
            },
        ]
    }

    /// Three rows: one window, three side by side, two side by side.
    fn grid() -> DisplayLayout<u32> {
        let row = |index: u32, active: bool, keys: &[u32]| StripInput {
            virtual_index: index,
            active,
            windows: keys
                .iter()
                .zip(0..)
                .map(|(&key, i)| window(key, f64::from(i) * 800.0, None))
                .collect(),
        };
        let strips = [
            row(0, false, &[1]),
            row(1, true, &[2, 3, 4]),
            row(2, false, &[5, 6]),
        ];
        layout_display(SIZE, &strips, &[], 1.0, &Metrics::default())
    }

    #[test]
    fn arrows_follow_the_cards_on_screen() {
        let layout = grid();
        let all = |_: &u32| true;
        let go = |from, direction| neighbour(&layout, &from, direction, all).map(|(_, k)| k);
        assert_eq!(go(3, Direction::Right), Some(4));
        assert_eq!(go(3, Direction::Left), Some(2));
        assert_eq!(go(4, Direction::Right), None, "stops at the row's end");
        assert_eq!(go(3, Direction::Up), Some(1));
        assert_eq!(go(1, Direction::Down), Some(2), "the closest card below");
        assert_eq!(go(4, Direction::Down), Some(6));
        assert_eq!(go(5, Direction::Down), None);
    }

    #[test]
    fn arrows_skip_windows_that_are_not_allowed() {
        let layout = grid();
        let matches = |k: &u32| [2, 4, 6].contains(k);
        let go = |from, direction| neighbour(&layout, &from, direction, matches).map(|(_, k)| k);
        assert_eq!(go(2, Direction::Right), Some(4), "jumps over 3");
        // Row 0 has no match: up from row 1 finds nothing.
        assert_eq!(go(2, Direction::Up), None);
        // Down skips to the nearest match in the next row.
        assert_eq!(go(2, Direction::Down), Some(6));
    }

    #[test]
    fn up_and_down_walk_a_stacked_column_first() {
        let stacked = |key, y| WindowInput {
            layout_frame: Rect::new(0.0, y, 800.0, 480.0),
            ..window(key, 0.0, None)
        };
        let strips = [
            StripInput {
                virtual_index: 0,
                active: false,
                windows: vec![window(1, 0.0, None)],
            },
            StripInput {
                virtual_index: 1,
                active: true,
                windows: vec![stacked(2, 30.0), stacked(3, 520.0), window(4, 800.0, None)],
            },
        ];
        let layout = layout_display(SIZE, &strips, &[], 1.0, &Metrics::default());
        let all = |_: &u32| true;
        let go = |from, direction| neighbour(&layout, &from, direction, all).map(|(_, k)| k);
        assert_eq!(go(2, Direction::Down), Some(3));
        assert_eq!(go(3, Direction::Up), Some(2));
        assert_eq!(
            go(2, Direction::Up),
            Some(1),
            "top of the stack: the row above"
        );
        assert_eq!(
            go(4, Direction::Up),
            Some(1),
            "not into the stack beside it"
        );
    }

    #[test]
    fn window_commands_map_to_overview_commands() {
        use crate::commands::{Direction as Towards, MoveFocus, Operation};
        let cmd = |op| overview_command(&op);
        assert_eq!(
            cmd(Operation::Focus(Towards::West)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Left)))
        );
        assert_eq!(
            cmd(Operation::Focus(Towards::South)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down)))
        );
        assert_eq!(
            cmd(Operation::Focus(Towards::First)),
            Some(OverviewCommand::Move(OverviewMove::RowFirst))
        );
        assert_eq!(
            cmd(Operation::Focus(Towards::Last)),
            Some(OverviewCommand::Move(OverviewMove::RowLast))
        );
        assert_eq!(cmd(Operation::Focus(Towards::Nth(0))), None);
        assert_eq!(
            cmd(Operation::Virtual(Towards::North)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Up)))
        );
        assert_eq!(
            cmd(Operation::Virtual(Towards::West)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Up)))
        );
        assert_eq!(
            cmd(Operation::Virtual(Towards::East)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down)))
        );
        assert_eq!(
            cmd(Operation::Virtual(Towards::First)),
            Some(OverviewCommand::Move(OverviewMove::StripFirst))
        );
        assert_eq!(
            cmd(Operation::Virtual(Towards::Last)),
            Some(OverviewCommand::Move(OverviewMove::StripLast))
        );
        assert_eq!(cmd(Operation::Virtual(Towards::Nth(0))), None);
        assert_eq!(cmd(Operation::VirtualNumber(0)), None);
        assert_eq!(
            cmd(Operation::FocusOrVirtual(Towards::South)),
            Some(OverviewCommand::Move(OverviewMove::Step(Direction::Down)))
        );
        assert_eq!(
            cmd(Operation::VirtualMove(Towards::South, MoveFocus::Follow)),
            Some(OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Direction(Towards::South),
                follow: true,
            })
        );
        assert_eq!(
            cmd(Operation::VirtualMove(Towards::North, MoveFocus::Stay)),
            Some(OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Direction(Towards::North),
                follow: false,
            })
        );
        assert_eq!(
            cmd(Operation::VirtualMove(Towards::Nth(0), MoveFocus::Follow)),
            None
        );
        assert_eq!(
            cmd(Operation::VirtualMoveNumber(2, MoveFocus::Stay)),
            Some(OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Number(2),
                follow: false,
            })
        );
        assert_eq!(
            cmd(Operation::Swap(Towards::West)),
            Some(OverviewCommand::Swap(Towards::West))
        );
        assert_eq!(
            cmd(Operation::ToNextDisplay(MoveFocus::Follow)),
            Some(OverviewCommand::ToNextDisplay { follow: true })
        );
        assert_eq!(
            cmd(Operation::ToDisplay(42, MoveFocus::Stay)),
            Some(OverviewCommand::ToDisplay {
                display_id: 42,
                follow: false,
            })
        );
        assert_eq!(cmd(Operation::Center), None);
    }

    #[test]
    fn first_and_last_jumps_cover_rows_strips_stacks_and_search_filters() {
        let stacked = |key, x, y| WindowInput {
            layout_frame: Rect::new(x, y, 600.0, 480.0),
            ..window(key, x, None)
        };
        let strips = [
            StripInput {
                virtual_index: 0,
                active: false,
                windows: vec![window(1, 0.0, None), window(2, 800.0, None)],
            },
            StripInput {
                virtual_index: 1,
                active: true,
                windows: vec![
                    stacked(3, 0.0, 30.0),
                    stacked(4, 0.0, 520.0),
                    window(5, 600.0, None),
                    stacked(6, 1400.0, 30.0),
                    stacked(7, 1400.0, 520.0),
                ],
            },
            StripInput {
                virtual_index: 2,
                active: false,
                windows: vec![window(8, 0.0, None), window(9, 1400.0, None)],
            },
        ];
        let layout = layout_display(SIZE, &strips, &[], 1.0, &Metrics::default());
        let displays = [(Rect::new(0.0, 0.0, SIZE.0, SIZE.1), &layout)];
        let all = |_: &u32| true;

        // Focus First / Last land on the top window of the leftmost / rightmost column.
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::RowFirst, all),
            Some((0, 1, 3))
        );
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::RowLast, all),
            Some((0, 1, 6))
        );
        // Under a search filter, jumps land on the first / last matching card in the row.
        let matching = |k: &u32| [4, 5, 7, 8].contains(k);
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::RowFirst, matching),
            Some((0, 1, 4))
        );
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::RowLast, matching),
            Some((0, 1, 7))
        );

        // Virtual First / Last jump to the first / last row and pick the horizontally closest card.
        assert_eq!(
            navigate_across_displays(&displays, 0, &6, OverviewMove::StripFirst, all),
            Some((0, 0, 2))
        );
        assert_eq!(
            navigate_across_displays(&displays, 0, &6, OverviewMove::StripLast, all),
            Some((0, 2, 9))
        );
        // Already on the first / last allowed row returns None.
        assert_eq!(
            navigate_across_displays(&displays, 0, &2, OverviewMove::StripFirst, all),
            None
        );
        assert_eq!(
            navigate_across_displays(&displays, 0, &9, OverviewMove::StripLast, all),
            None
        );
        // With a search filter excluding row 0, StripFirst stays on row 1 -> None.
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::StripFirst, matching),
            None
        );
        assert_eq!(
            navigate_across_displays(&displays, 0, &5, OverviewMove::StripLast, matching),
            Some((0, 2, 8))
        );
    }

    #[test]
    fn center_window_centres_narrow_and_edge_cards_without_mutating_committed_offsets() {
        let strips = [
            StripInput {
                virtual_index: 0,
                active: true,
                // Narrow strip (800pt total on a 1600pt display): pan_range is (0, 0).
                windows: vec![window(1, 0.0, None)],
            },
            StripInput {
                virtual_index: 1,
                active: false,
                // Wide strip: 3 windows of 800pt = 2400pt.
                windows: vec![
                    window(2, 0.0, None),
                    window(3, 800.0, None),
                    window(4, 1600.0, None),
                ],
            },
        ];
        let mut layout = layout_display(SIZE, &strips, &[], 1.0, &Metrics::default());

        // Narrow strip: pan_by cannot move it, yet center_window centres card 1 visually.
        assert!(!layout.pan_by(0, 100.0));
        assert!(layout.center_window(&1));
        let narrow = &layout.strips[0];
        let card1_centre = narrow.windows[0].overview.centre().0 + narrow.shown_pan();
        assert!((card1_centre - narrow.viewport_overview.centre().0).abs() < 1e-6);
        assert_eq!(narrow.pan, 0.0, "manual pan stays untouched");
        assert_eq!(layout.pan_points(0), 0.0);

        // Hit-testing follows the centred visual position.
        let card1_x = narrow.windows[0].overview.x + narrow.shown_pan() + 5.0;
        let card1_y = narrow.windows[0].overview.y - layout.shown_scroll() + 5.0;
        assert_eq!(
            hit_test(&layout, card1_x, card1_y),
            Hit::Window {
                key: 1,
                virtual_index: 0,
            }
        );

        // Centering a card on row 1 scrolls visually to row 1 and centres card 4 horizontally,
        // without changing committed `scroll` (`middle_row` still reports row 0).
        assert!(layout.center_window(&4));
        assert_eq!(middle_row(&layout), Some(0));
        assert_eq!(shown_middle_row(&layout), Some(1));
        let wide = &layout.strips[1];
        let card4_centre = wide.windows[2].overview.centre().0 + wide.shown_pan();
        assert!((card4_centre - wide.viewport_overview.centre().0).abs() < 1e-6);
        assert_eq!(wide.pan, 0.0);

        // Re-centering an already centred card is a no-op.
        assert!(!layout.center_window(&4));

        // Reanchoring a picked card on row 1 lands at normal edge-clamped rest frame,
        // not the off-edge visual preview pan.
        let mut picked_layout = layout.clone();
        reanchor(&mut picked_layout, 1, Some(&4), true);
        assert!((picked_layout.strips[1].windows[2].rest.x - 800.0).abs() < 1e-6);

        // Reanchoring with auto_center = true centres the picked card on close even
        // when the user had previously trackpad-panned before keyboard centering.
        let mut auto_layout = layout.clone();
        auto_layout.auto_center = true;
        auto_layout.strips[1].pan = -100.0;
        reanchor(&mut auto_layout, 1, Some(&4), true);
        assert!((auto_layout.strips[1].windows[2].rest.x - 400.0).abs() < 1e-6);

        // Manual trackpad pan after keyboard centering adopts valid pan bounds and clears view_pan.
        assert!(!layout.pan_by(0, -10.0), "narrow strip stays put on scroll");
        assert!(layout.strips[0].view_pan.is_some());
        assert!(layout.pan_by(1, 20.0));
        assert!(layout.strips[1].view_pan.is_none());
    }

    #[test]
    fn arrows_follow_a_panned_row() {
        let mut layout = grid();
        // Pan row 1 so its first card sits right of where row 2's second is.
        let row = 1;
        let shift =
            layout.strips[2].windows[1].overview.x - layout.strips[row].windows[0].overview.x;
        layout.strips[row].pan = shift + 10.0;
        let all = |_: &u32| true;
        assert_eq!(
            neighbour(&layout, &2, Direction::Down, all).map(|(_, k)| k),
            Some(6)
        );
    }

    #[test]
    fn rect_overlap() {
        let a = Rect::new(0.0, 0.0, 50.0, 50.0);
        assert!(a.intersects(&Rect::new(40.0, 40.0, 20.0, 20.0)));
        // Side by side columns only touch.
        assert!(!a.intersects(&Rect::new(50.0, 0.0, 50.0, 50.0)));
    }

    #[test]
    fn strips_stack_vertically_at_the_same_scale() {
        let layout = layout_strips(&strips());
        let [a, b] = &layout.strips[..] else { panic!() };
        assert!(layout.scale > 0.3 && layout.scale < 0.5, "{}", layout.scale);
        assert!(a.viewport_overview.y < b.viewport_overview.y);
        assert_eq!(a.viewport_overview.w, b.viewport_overview.w);
        assert!((a.viewport_overview.w - SIZE.0 * layout.scale).abs() < 1e-9);
        // The active row (the second) opens fully on screen.
        assert!(b.label.y >= 0.0);
        assert!(b.viewport_overview.y + b.viewport_overview.h <= SIZE.1);
    }

    #[test]
    fn active_strip_rests_on_real_frames_others_slide_from_offscreen() {
        let layout = layout_strips(&strips());
        let active = &layout.strips[1];
        assert_eq!(
            active.windows[1].rest,
            Rect::new(1590.0, 30.0, 800.0, 970.0)
        );
        assert_eq!(active.viewport_rest, Rect::new(0.0, 0.0, SIZE.0, SIZE.1));
        // The row above rests one display height up.
        let above = &layout.strips[0];
        assert_eq!(
            above.windows[0].rest,
            Rect::new(0.0, 30.0 - SIZE.1, 800.0, 970.0)
        );
    }

    #[test]
    fn overview_frames_keep_off_viewport_columns_on_the_ribbon() {
        let layout = layout_strips(&strips());
        let strip = &layout.strips[1];
        let off = &strip.windows[1].overview;
        // Starts right of the scaled viewport, i.e. the ribbon shows it.
        assert!(off.x > strip.viewport_overview.x + strip.viewport_overview.w);
        assert!(off.x < strip.ribbon.x + strip.ribbon.w);
    }

    #[test]
    fn active_row_is_centred_when_rows_overflow() {
        let many: Vec<_> = (0..6)
            .map(|i| StripInput::<u32> {
                virtual_index: i,
                active: i == 5,
                windows: vec![],
            })
            .collect();
        let layout = layout_strips(&many);
        let (top, bottom) = layout.margins;
        let middle = top + (SIZE.1 - top - bottom) / 2.0;
        assert!((centre_y(&layout, 5) - middle).abs() < 1e-6);
        assert!(layout.strips[0].viewport_overview.y < 0.0);
    }

    #[test]
    fn the_row_in_the_middle_is_the_one_closed_into() {
        let rows: Vec<_> = (0..3)
            .map(|i| StripInput::<u32> {
                virtual_index: i,
                active: i == 1,
                windows: vec![],
            })
            .collect();
        let mut layout = layout_strips(&rows);
        assert_eq!(middle_row(&layout), Some(1));
        let step = layout.strips[2].viewport_overview.y - layout.strips[1].viewport_overview.y;
        layout.scroll_by(step);
        assert_eq!(middle_row(&layout), Some(2));
        layout.scroll_by(-2.0 * step);
        assert_eq!(middle_row(&layout), Some(0));
        // Short of half a row, it stays.
        layout.scroll_by(0.4 * step);
        assert_eq!(middle_row(&layout), Some(0));
    }

    #[test]
    fn active_row_opens_in_the_middle_even_first_or_last() {
        let metrics = Metrics::default();
        for count in [1, 2, 6] {
            for active in [0, count - 1] {
                let rows: Vec<_> = (0..count)
                    .map(|i| StripInput::<u32> {
                        virtual_index: i,
                        active: i == active,
                        windows: vec![],
                    })
                    .collect();
                let layout = layout_display(SIZE, &rows, &[], 1.0, &metrics);
                let (top, bottom) = layout.margins;
                let middle = top + (SIZE.1 - top - bottom) / 2.0;
                assert!(
                    (centre_y(&layout, active as usize) - middle).abs() < 1e-6,
                    "{count} rows, active {active}"
                );
            }
        }
    }

    #[test]
    fn hit_test_prefers_windows_and_respects_ribbon() {
        let layout = layout_strips(&strips());
        let w = &layout.strips[1].windows[0].overview;
        assert_eq!(
            hit_test(&layout, w.x + 5.0, w.y + 5.0),
            Hit::Window {
                key: 2,
                virtual_index: 1
            }
        );
        let v = &layout.strips[0].viewport_overview;
        assert_eq!(
            hit_test(&layout, v.x + v.w - 2.0, v.y + v.h - 2.0),
            Hit::Strip { virtual_index: 0 }
        );
        assert_eq!(hit_test(&layout, 2.0, 2.0), Hit::Background);
    }

    #[test]
    fn reanchor_moves_target_row_to_full_screen() {
        let mut layout = layout_strips(&strips());
        reanchor(&mut layout, 0, None, false);
        let target = &layout.strips[0];
        assert!(target.active);
        assert_eq!(target.viewport_rest, Rect::new(0.0, 0.0, SIZE.0, SIZE.1));
        let r = target.windows[0].rest;
        assert!((r.x - 0.0).abs() < 1e-6 && (r.y - 30.0).abs() < 1e-6);
        // The previously active row now rests below.
        assert!((layout.strips[1].windows[0].rest.y - (30.0 + SIZE.1)).abs() < 1e-6);
    }

    #[test]
    fn cards_get_gaps_without_changing_aspect() {
        let layout = layout_strips(&strips());
        let strip = &layout.strips[1];
        let (a, b) = (&strip.windows[0], &strip.windows[1]);
        // Columns were edge to edge (0..800, 800..) in layout space.
        let gap_a_end = a.overview.x + a.overview.w;
        let neighbour = layout_display(
            SIZE,
            &[StripInput {
                virtual_index: 0,
                active: true,
                windows: vec![window(9, 800.0, None)],
            }],
            &[],
            1.0,
            &Metrics::default(),
        );
        let b_start = neighbour.strips[0].windows[0].overview.x;
        assert!(b_start - gap_a_end > 9.0, "{}", b_start - gap_a_end);
        let unshrunk = 800.0 / 970.0;
        assert!((a.overview.w / a.overview.h - unshrunk).abs() < 1e-9);
        assert!(b.overview.w > 0.0);
    }

    #[test]
    fn pan_and_scroll_clamp_and_shift_hit_testing() {
        let mut rows = strips();
        rows[1].windows[1].layout_frame.x = 3000.0;
        let mut layout = layout_strips(&rows);
        // Row 1 has a column far off to the right: panning left is allowed
        // until that column's right edge meets the screen's (paneru's edge
        // rule), panning right isn't (nothing beyond the left edge).
        assert!(layout.pan_by(1, -10_000.0));
        let strip = &layout.strips[1];
        let off = strip.windows[1].overview;
        let pan = strip.pan;
        let far = strip.windows[1].layout;
        assert!((pan - (SIZE.0 - (far.x + far.w)) * layout.scale).abs() < 1e-6);
        assert!((layout.pan_points(1) - (SIZE.0 - (far.x + far.w))).abs() < 1e-6);
        assert!(!layout.pan_by(1, -1.0));
        assert!(!layout.pan_by(1, 0.0));
        let (x, y) = (off.x + pan + 5.0, off.y + 5.0);
        assert_eq!(
            hit_test(&layout, x, y),
            Hit::Window {
                key: 3,
                virtual_index: 1
            }
        );
        // The last row opens in the middle, which is as far down as the
        // stack scrolls; it still scrolls up to the first row.
        assert!(!layout.scroll_by(500.0));
        assert!(layout.scroll_by(-500.0));
    }

    fn centre_y(layout: &DisplayLayout<u32>, row: usize) -> f64 {
        let v = &layout.strips[row].viewport_overview;
        v.y + v.h / 2.0 - layout.scroll
    }

    #[test]
    fn scroll_reaches_the_middle_for_every_row_when_rows_fit() {
        let mut layout = layout_strips(&strips());
        let (top, bottom) = layout.margins;
        let middle = top + (SIZE.1 - top - bottom) / 2.0;
        layout.scroll_by(-10_000.0);
        assert!((centre_y(&layout, 0) - middle).abs() < 1e-6);
        layout.scroll_by(10_000.0);
        assert!((centre_y(&layout, 1) - middle).abs() < 1e-6);
        // Scrolled to the last row, hit testing follows the content.
        let w = layout.strips[1].windows[0].overview;
        assert_eq!(
            hit_test(&layout, w.x + 5.0, w.y - layout.scroll + 5.0),
            Hit::Window {
                key: 2,
                virtual_index: 1
            }
        );
    }

    #[test]
    fn visible_windows_follow_scroll_and_pan() {
        let many: Vec<_> = (0..8)
            .map(|i| StripInput::<u32> {
                virtual_index: i,
                active: i == 0,
                windows: vec![window(i, 0.0, None), window(100 + i, 6000.0, None)],
            })
            .collect();
        let mut layout = layout_strips(&many);
        layout.scroll_by(-10_000.0);
        let top = visible_windows(&layout, 0.0);
        assert!(top.contains(&0));
        assert!(!top.contains(&7), "the last row is off screen: {top:?}");
        // Far-right columns only show once their row is panned to them.
        assert!(!top.contains(&100));
        assert!(layout.pan_by(0, -10_000.0));
        assert!(visible_windows(&layout, 0.0).contains(&100));
        layout.scroll_by(10_000.0);
        let bottom = visible_windows(&layout, 0.0);
        assert!(bottom.contains(&7));
        assert!(
            !bottom.contains(&0),
            "the first row is off screen: {bottom:?}"
        );
        // A margin keeps cards just past the edge.
        assert!(visible_windows(&layout, 10_000.0).contains(&0));
    }

    #[test]
    fn scroll_range_covers_overflowing_stacks_to_the_margins() {
        let many: Vec<_> = (0..6)
            .map(|i| StripInput::<u32> {
                virtual_index: i,
                active: i == 0,
                windows: vec![],
            })
            .collect();
        let mut layout = layout_strips(&many);
        layout.scroll_by(10_000.0);
        let last = &layout.strips[5].viewport_overview;
        let (_, bottom) = layout.margins;
        // The last row can at least reach the bottom margin.
        assert!(last.y + last.h - layout.scroll <= SIZE.1 - bottom + 1e-6);
    }

    #[test]
    fn exposing_shift_matches_paneru_clamp() {
        let area = (0.0, 1000.0);
        let frame = |x, w| Rect::new(x, 0.0, w, 700.0);
        // Fully off to the left comes back to the edge.
        assert_eq!(exposing_shift(&frame(-600.0, 400.0), area), 600.0);
        // Past the right edge moves only by the overhang.
        assert_eq!(exposing_shift(&frame(800.0, 400.0), area), -200.0);
        // Already visible: no move.
        assert_eq!(exposing_shift(&frame(100.0, 400.0), area), 0.0);
        // Oversized windows only move until they cover the area.
        assert_eq!(exposing_shift(&frame(300.0, 2048.0), (0.0, 1024.0)), -300.0);
        assert_eq!(
            exposing_shift(&frame(-1600.0, 2048.0), (0.0, 1024.0)),
            576.0
        );
        assert_eq!(exposing_shift(&frame(-600.0, 2048.0), (0.0, 1024.0)), 0.0);
    }

    #[test]
    fn picking_an_offscreen_card_in_the_open_row_lands_on_the_scrolled_strip() {
        let mut layout = layout_strips(&strips());
        // Window 3 sits at 1700..2500, past the right edge of a 1600 display.
        reanchor(&mut layout, 1, Some(&3), true);
        let row = &layout.strips[1];
        assert!(row.active);
        // Paneru scrolls the strip left by the overhang (900).
        assert!((row.windows[1].rest.x - 800.0).abs() < 1e-6);
        assert!((row.windows[0].rest.x - -900.0).abs() < 1e-6);
        assert!((row.windows[0].rest.y - 30.0).abs() < 1e-6);
    }

    #[test]
    fn picking_a_card_with_auto_center_centres_unless_manually_panned() {
        let mut layout = layout_strips(&strips());
        layout.auto_center = true;
        // Window 3 is 800pt wide on a 1600pt display: centred at x = 400.
        reanchor(&mut layout, 1, Some(&3), true);
        assert!((layout.strips[1].windows[1].rest.x - 400.0).abs() < 1e-6);

        // Once the user manually panned the row, preserve edge-snap from pan.
        let mut panned = layout_strips(&strips());
        panned.auto_center = true;
        assert!(panned.pan_by(1, -200.0));
        reanchor(&mut panned, 1, Some(&3), true);
        assert!((panned.strips[1].windows[1].rest.x - 800.0).abs() < 1e-6);
    }

    #[test]
    fn picking_a_visible_card_in_the_open_row_keeps_the_real_frames() {
        let mut layout = layout_strips(&strips());
        reanchor(&mut layout, 1, Some(&2), true);
        let row = &layout.strips[1];
        assert_eq!(row.windows[0].rest, Rect::new(0.0, 30.0, 800.0, 970.0));
        // The parked sliver stays parked.
        assert_eq!(row.windows[1].rest, Rect::new(1590.0, 30.0, 800.0, 970.0));
    }

    #[test]
    fn picking_an_offscreen_card_in_a_hidden_row_activates_and_scrolls_it() {
        let mut rows = strips();
        rows[0].windows = vec![window(1, 0.0, None), window(4, -1200.0, None)];
        let mut layout = layout_strips(&rows);
        reanchor(&mut layout, 0, Some(&4), true);
        let (target, other) = (&layout.strips[0], &layout.strips[1]);
        assert!(target.active && !other.active);
        assert!((target.windows[1].rest.x - 0.0).abs() < 1e-6);
        assert!((target.windows[0].rest.x - 1200.0).abs() < 1e-6);
        // The row that was open slides off below at its layout frames.
        assert!((other.windows[1].rest.x - 1700.0).abs() < 1e-6);
        assert!((other.windows[1].rest.y - (30.0 + SIZE.1)).abs() < 1e-6);
    }

    #[test]
    fn exposing_respects_the_work_area() {
        let mut layout = layout_strips(&strips());
        layout.work_area = (8.0, 1592.0);
        reanchor(&mut layout, 1, Some(&3), true);
        assert!((layout.strips[1].windows[1].rest.x - 792.0).abs() < 1e-6);
    }

    #[test]
    fn floating_windows_park_in_top_right_shelf_without_overlapping_strips() {
        let float_a = Rect::new(400.0, 200.0, 500.0, 400.0);
        let float_b = Rect::new(900.0, 300.0, 300.0, 300.0);
        let floating = vec![
            FloatingInput {
                key: 7,
                window_id: 7,
                frame: float_a,
                focused: false,
            },
            FloatingInput {
                key: 8,
                window_id: 8,
                frame: float_b,
                focused: true,
            },
        ];
        let metrics = Metrics::default();
        let without = layout_display(SIZE, &strips(), &[], 1.0, &metrics);
        assert_eq!(without.margins.0, metrics.top_padding);
        assert!(without.floating.is_empty());

        let mut layout = layout_display(SIZE, &strips(), &floating, 1.0, &metrics);
        assert_eq!(layout.floating.len(), 2);

        // Rest frames stay on the real screen windows; overview frames park in
        // a top-right shelf (~12% display height) preserving aspect ratio.
        let (a, b) = (&layout.floating[0], &layout.floating[1]);
        assert_eq!(a.rest, float_a);
        assert_eq!(b.rest, float_b);
        assert!(!a.focused && b.focused);
        assert!((a.overview.h - SIZE.1 * 0.12).abs() < 1e-6);
        assert!((b.overview.h - SIZE.1 * 0.12).abs() < 1e-6);
        assert!((a.overview.w / a.overview.h - 1.25).abs() < 1e-6);
        assert!((b.overview.w / b.overview.h - 1.0).abs() < 1e-6);
        assert!(a.overview.x + a.overview.w < b.overview.x);
        assert!((b.overview.x + b.overview.w - (SIZE.0 - metrics.ribbon_padding)).abs() < 1e-6);

        // Reserved top band keeps the active row's label and strip strictly
        // below the floating shelf.
        let (a_ov, b_ov) = (a.overview, b.overview);
        let shelf_bottom = a_ov.y + a_ov.h;
        assert!(layout.margins.0 > shelf_bottom);
        assert!(layout.strips[1].label.y >= layout.margins.0);

        // Hit-testing hits the pinned shelf regardless of scroll or pan.
        layout.pan_by(1, -500.0);
        layout.scroll_by(-200.0);
        assert_eq!(
            hit_test(&layout, a_ov.x + 5.0, a_ov.y + 5.0),
            Hit::Floating { key: 7 }
        );
        assert_eq!(
            hit_test(&layout, b_ov.x + 5.0, b_ov.y + 5.0),
            Hit::Floating { key: 8 }
        );

        // Switching virtual rows leaves floating rest frames untouched on screen.
        reanchor(&mut layout, 0, None, false);
        assert_eq!(layout.floating[0].rest, float_a);
        assert_eq!(layout.floating[1].rest, float_b);
    }

    #[test]
    fn arrows_cross_between_adjacent_displays_horizontally_and_vertically() {
        let left_layout = layout_strips(&[StripInput {
            virtual_index: 0,
            active: true,
            windows: vec![window(1, 0.0, None), window(2, 800.0, None)],
        }]);
        let right_layout = layout_strips(&[
            StripInput {
                virtual_index: 0,
                active: false,
                windows: vec![window(10, 0.0, None)],
            },
            StripInput {
                virtual_index: 1,
                active: true,
                windows: vec![window(3, 0.0, None), window(4, 800.0, None)],
            },
        ]);
        let displays = [
            (Rect::new(0.0, 0.0, SIZE.0, SIZE.1), &left_layout),
            (Rect::new(SIZE.0, 0.0, SIZE.0, SIZE.1), &right_layout),
        ];
        let all = |_: &u32| true;
        // Right from rightmost card on left display crosses to leftmost card of right display's active/middle row.
        assert_eq!(
            neighbour_across_displays(&displays, 0, &2, Direction::Right, all),
            Some((1, 1, 3))
        );
        // Symmetric step back left lands on rightmost card of left display.
        assert_eq!(
            neighbour_across_displays(&displays, 1, &3, Direction::Left, all),
            Some((0, 0, 2))
        );
        // Respects search filter across displays.
        assert_eq!(
            neighbour_across_displays(&displays, 0, &2, Direction::Right, |k| *k == 10),
            Some((1, 0, 10))
        );
        // No display past the outer edge.
        assert_eq!(
            neighbour_across_displays(&displays, 0, &1, Direction::Left, all),
            None
        );

        // Vertically stacked displays: Down crosses into topmost row, Up crosses into bottommost row.
        let stacked_displays = [
            (Rect::new(0.0, 0.0, SIZE.0, SIZE.1), &left_layout),
            (Rect::new(0.0, SIZE.1, SIZE.0, SIZE.1), &right_layout),
        ];
        assert_eq!(
            neighbour_across_displays(&stacked_displays, 0, &1, Direction::Down, all),
            Some((1, 0, 10))
        );
        assert_eq!(
            neighbour_across_displays(&stacked_displays, 1, &10, Direction::Up, all),
            Some((0, 0, 1))
        );
    }

    #[test]
    fn many_floating_windows_shrink_proportionally_to_fit_shelf_width() {
        let floating: Vec<_> = (0..16_u32)
            .map(|i| FloatingInput {
                key: 100 + i,
                window_id: (100 + i).cast_signed(),
                frame: Rect::new(100.0, 100.0, 600.0, 300.0),
                focused: i == 0,
            })
            .collect();
        let metrics = Metrics::default();
        let layout = layout_display(SIZE, &strips(), &floating, 1.0, &metrics);
        assert_eq!(layout.floating.len(), 16);
        let first = &layout.floating[0].overview;
        let last = &layout.floating[15].overview;
        assert!(
            first.x >= metrics.ribbon_padding - 1e-6,
            "shelf overflowed left edge: {first:?}"
        );
        assert!(
            (last.x + last.w - (SIZE.0 - metrics.ribbon_padding)).abs() < 1e-6,
            "shelf right edge misaligned: {last:?}"
        );
        for pair in layout.floating.windows(2) {
            assert!(pair[0].overview.x + pair[0].overview.w < pair[1].overview.x);
            assert!((pair[0].overview.w / pair[0].overview.h - 2.0).abs() < 1e-6);
        }
    }

    #[test]
    fn spring_starts_at_from_and_settles_at_to() {
        let spring = Spring::new(0.0, 1.0, 0.0, SPRING_RESPONSE);
        assert!((spring.value(0.0) - 0.0).abs() < 1e-12);
        assert!(spring.velocity_at(0.0).abs() < 1e-12);
        let settle = spring.settling_duration();
        assert!(settle > 0.1 && settle < 1.0, "{settle}");
        assert!((spring.value(settle) - 1.0).abs() < 1e-3);
        // Critically damped: never overshoots from rest.
        assert!((0..200).all(|i| spring.value(f64::from(i) / 200.0) <= 1.0 + 1e-9));
    }

    #[test]
    fn transitions_end_once_the_rest_is_too_small_to_see() {
        let spring = Spring::new(1.0, 0.0, 0.0, SPRING_RESPONSE);
        let shown = spring.visible_duration();
        assert!(shown < spring.settling_duration() - 0.05, "{shown}");
        assert!(spring.value(shown).abs() < VISIBLE_REMAINDER);
        assert!(spring.value(shown - 0.02).abs() >= VISIBLE_REMAINDER);
        // A transition going nowhere still gets a real duration.
        assert!(Spring::new(0.0, 0.0, 0.0, SPRING_RESPONSE).visible_duration() > 0.0);

        // High-velocity flicks cross `to` early and overshoot; `visible_duration`
        // must wait until the overshoot settles back within `VISIBLE_REMAINDER`.
        let flick = Spring::new(0.5, 1.0, 8.0, SPRING_RESPONSE);
        let shown = flick.visible_duration();
        let left = VISIBLE_REMAINDER * 0.5;
        assert!(
            shown > 0.2,
            "overshooting spring must not truncate at first crossing: {shown}"
        );
        for step in 0..120 {
            let t = shown + f64::from(step) / 240.0;
            assert!(
                (flick.value(t) - 1.0).abs() < left,
                "t={t}: {}",
                flick.value(t)
            );
        }
    }

    #[test]
    fn spring_carries_initial_velocity() {
        let spring = Spring::new(0.4, 1.0, 3.0, SPRING_RESPONSE);
        assert!((spring.velocity_at(0.0) - 3.0).abs() < 1e-9);
        assert!((spring.normalized_velocity() - 5.0).abs() < 1e-9);
    }

    #[test]
    fn rubber_band_is_identity_inside_and_bounded_outside() {
        assert_eq!(rubber_band(0.3), 0.3);
        assert!(rubber_band(5.0) < 1.15);
        assert!(rubber_band(-5.0) > -0.15);
        assert!(rubber_band(1.1) > 1.0);
    }

    #[test]
    fn release_rule() {
        assert!(release_opens(0.2, 1.0));
        assert!(!release_opens(0.9, -1.0));
        assert!(release_opens(0.6, 0.0));
        assert!(!release_opens(0.4, 0.0));
    }

    #[test]
    fn zoom_rubber_band_stays_bounded_and_identity_inside() {
        assert_eq!(zoom_rubber_band(0.0), 0.0);
        assert_eq!(zoom_rubber_band(0.5), 0.5);
        assert_eq!(zoom_rubber_band(1.0), 1.0);
        assert!(zoom_rubber_band(5.0) > 1.0 && zoom_rubber_band(5.0) < 1.06);
        assert!(zoom_rubber_band(-5.0) < 0.0 && zoom_rubber_band(-5.0) > -0.06);
    }

    #[test]
    fn layout_display_fit_returns_none_when_normal_already_fits_everything() {
        let strips = vec![StripInput {
            virtual_index: 0,
            active: true,
            windows: vec![window(1, 0.0, None), window(2, 800.0, None)],
        }];
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &strips, &[], 1.0, &metrics);
        assert!(fits_in_view(&normal));
        assert!(layout_display_fit(SIZE, &strips, &[], &normal, &metrics).is_none());
    }

    #[test]
    fn layout_display_fit_fits_many_rows_vertically_on_screen() {
        let strips: Vec<_> = (0..6)
            .map(|row| StripInput {
                virtual_index: row,
                active: row == 2,
                windows: vec![
                    window(row * 10 + 1, 0.0, None),
                    window(row * 10 + 2, 800.0, None),
                ],
            })
            .collect();
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &strips, &[], 1.0, &metrics);
        assert!(!fits_in_view(&normal));

        let fit = layout_display_fit(SIZE, &strips, &[], &normal, &metrics)
            .expect("six rows overflow normal overview");
        assert!(fit.fit_all);
        assert!(fit.scale < normal.scale);
        assert!(fits_in_view(&fit));
        assert_eq!(fit.scroll_range(), (0.0, 0.0));
    }

    #[test]
    fn layout_display_fit_fits_wide_asymmetric_strip_horizontally() {
        let strips = vec![StripInput {
            virtual_index: 0,
            active: true,
            windows: (0..6)
                .map(|col| window(col + 1, f64::from(col) * 800.0, None))
                .collect(),
        }];
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &strips, &[], 1.0, &metrics);
        assert!(!fits_in_view(&normal));

        let fit = layout_display_fit(SIZE, &strips, &[], &normal, &metrics)
            .expect("six-window strip overflows normal ribbon");
        assert!(fit.fit_all);
        assert!(fit.scale < normal.scale);
        assert!(fits_in_view(&fit));
        // Hit-testing the rightmost window succeeds and reanchoring lands it in view.
        let last = fit.strips[0].windows.last().expect("last window").clone();
        let (cx, cy) = last.overview.centre();
        assert_eq!(
            hit_test(&fit, cx, cy),
            Hit::Window {
                key: last.key,
                virtual_index: 0,
            }
        );
    }

    #[test]
    fn layout_display_fit_keeps_min_scale_floor_and_steady_keyboard_nav() {
        let many_rows: Vec<_> = (0..25)
            .map(|row| StripInput {
                virtual_index: row,
                active: row == 0,
                windows: vec![window(row + 1, 0.0, None)],
            })
            .collect();
        let metrics = Metrics::default();
        let normal_many = layout_display(SIZE, &many_rows, &[], 1.0, &metrics);
        let fit_many = layout_display_fit(SIZE, &many_rows, &[], &normal_many, &metrics)
            .expect("25 rows need fit-all");
        assert!(fit_many.scale >= MIN_FIT_SCALE);
        assert!(fit_many.strips.iter().all(|s| s.viewport_overview.h > 0.0));

        // On a fitted 4-row grid, keyboard centering keeps the fitted strips steady.
        let four_rows: Vec<_> = (0..4)
            .map(|row| StripInput {
                virtual_index: row,
                active: row == 0,
                windows: vec![
                    window(row * 10 + 1, 0.0, None),
                    window(row * 10 + 2, 800.0, None),
                    window(row * 10 + 3, 1600.0, None),
                ],
            })
            .collect();
        let normal_four = layout_display(SIZE, &four_rows, &[], 1.0, &metrics);
        let mut fit_four = layout_display_fit(SIZE, &four_rows, &[], &normal_four, &metrics)
            .expect("4 rows need fit-all");
        assert!(!fit_four.center_window(&33));
        assert_eq!(fit_four.shown_scroll(), 0.0);
        assert_eq!(fit_four.strips[3].shown_pan(), 0.0);
    }

    #[test]
    fn middle_row_in_fit_all_keeps_active_row_instead_of_geometric_middle() {
        let five_rows: Vec<_> = (0..5)
            .map(|row| StripInput {
                virtual_index: row,
                active: row == 0,
                windows: vec![window(row + 1, 0.0, None)],
            })
            .collect();
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &five_rows, &[], 1.0, &metrics);
        let fit = layout_display_fit(SIZE, &five_rows, &[], &normal, &metrics)
            .expect("5 rows need fit-all");
        assert!(fit.fit_all);
        assert_eq!(fit.scroll_range(), (0.0, 0.0));
        assert_eq!(middle_row(&fit), Some(0));
        assert_eq!(shown_middle_row(&fit), Some(0));
    }

    #[test]
    fn fit_all_centered_strip_keeps_shown_pan_zero_while_preserving_committed_pan() {
        let strips = vec![StripInput {
            virtual_index: 0,
            active: true,
            windows: (0..6)
                .map(|col| window(col + 1, f64::from(col) * 800.0, None))
                .collect(),
        }];
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &strips, &[], 1.0, &metrics);
        let mut fit = layout_display_fit(SIZE, &strips, &[], &normal, &metrics)
            .expect("6-window strip needs fit-all");
        assert!(fit.strips[0].centered_in_ribbon);
        // Simulate syncing a large manual pan from Normal zoom onto Fit-All.
        fit.strips[0].pan = -200.0;
        assert_eq!(fit.strips[0].shown_pan(), 0.0);
        assert_eq!(fit.pan_range(0), (0.0, 0.0));
        assert!(!fit.pan_by(0, 50.0));
        assert!(
            (fit.pan_points(0) - (-200.0 / fit.scale)).abs() < 1e-6,
            "committed manual pan must stay intact for close or return to Normal"
        );
        // Every window remains visible and hit-testable inside the ribbon.
        assert_eq!(visible_windows(&fit, 0.0).len(), 6);
    }

    #[test]
    fn fit_all_top_margin_clears_menubar_notch_at_low_zoom() {
        let many_rows: Vec<_> = (0..12)
            .map(|row| StripInput {
                virtual_index: row,
                active: row == 0,
                windows: vec![window(row + 1, 0.0, None)],
            })
            .collect();
        let metrics = Metrics::default();
        let normal = layout_display(SIZE, &many_rows, &[], 1.0, &metrics);
        let fit = layout_display_fit(SIZE, &many_rows, &[], &normal, &metrics)
            .expect("12 rows need fit-all");
        assert!(
            fit.margins.0 >= FLOATING_SHELF_TOP,
            "fit-all top margin {} must clear menu bar / notch ({FLOATING_SHELF_TOP})",
            fit.margins.0
        );
    }
}

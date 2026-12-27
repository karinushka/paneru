use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use bevy::math::IRect;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSCompositingOperation, NSEvent,
    NSFloatingWindowLevel, NSFont, NSGraphicsContext, NSParagraphStyle, NSScreen, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::CGFloat;
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSMutableCopying, NSPoint, NSRect, NSSize, NSString,
};
use tracing::warn;

use crate::events::{Event, EventSender};
use crate::manager::Origin;
use crate::platform::WinID;
use crate::tab_indicator::{self, TabIndicatorLayout};

#[derive(Clone, PartialEq)]
pub struct BorderParams {
    pub color: (f64, f64, f64),
    pub opacity: f64,
    pub width: f64,
    pub radius: f64,
}

/// Parameters for the fullscreen dim + cutout overlay.
#[derive(Clone, PartialEq)]
pub struct DimParams {
    pub opacity: f32,
    pub color: (f64, f64, f64),
    /// The focused window rect to cut out (in Cocoa screen coordinates).
    /// `None` means dim everything (no focused window).
    pub cutout: Option<NSRect>,
    pub border: Option<BorderParams>,
}

// ── DimView: fullscreen dark overlay with a transparent cutout + border ──

#[derive(Debug, Clone, Copy)]
struct DimViewIvars {
    opacity: f32,
    dim_r: f64,
    dim_g: f64,
    dim_b: f64,
    // Cutout rect in the view's local coordinates.
    cutout_x: f64,
    cutout_y: f64,
    cutout_w: f64,
    cutout_h: f64,
    has_cutout: bool,
    // Border params (only drawn if has_border is true).
    has_border: bool,
    border_r: f64,
    border_g: f64,
    border_b: f64,
    border_opacity: f64,
    border_width: f64,
    border_radius: f64,
}

impl DimViewIvars {
    fn from_params(params: &DimParams) -> Self {
        let (has_cutout, cx, cy, cw, ch) = params.cutout.map_or((false, 0.0, 0.0, 0.0, 0.0), |r| {
            (true, r.origin.x, r.origin.y, r.size.width, r.size.height)
        });
        let (has_border, br, bg, bb, bo, bw, brad) =
            params
                .border
                .as_ref()
                .map_or((false, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0), |b| {
                    (
                        true, b.color.0, b.color.1, b.color.2, b.opacity, b.width, b.radius,
                    )
                });
        Self {
            opacity: params.opacity,
            dim_r: params.color.0,
            dim_g: params.color.1,
            dim_b: params.color.2,
            cutout_x: cx,
            cutout_y: cy,
            cutout_w: cw,
            cutout_h: ch,
            has_cutout,
            has_border,
            border_r: br,
            border_g: bg,
            border_b: bb,
            border_opacity: bo,
            border_width: bw,
            border_radius: brad,
        }
    }
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruDimView"]
    #[ivars = Cell<DimViewIvars>]
    #[derive(Debug)]
    struct DimView;

    impl DimView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let ivars = self.ivars().get();
            let bounds = self.bounds();

            // Fill the entire view with the dim color.
            let dim_color = NSColor::colorWithSRGBRed_green_blue_alpha(
                ivars.dim_r as CGFloat,
                ivars.dim_g as CGFloat,
                ivars.dim_b as CGFloat,
                CGFloat::from(ivars.opacity),
            );
            dim_color.setFill();
            NSBezierPath::fillRect(bounds);

            if ivars.has_cutout {
                let half = if ivars.has_border { ivars.border_width / 2.0 } else { 0.0 };
                let radius = ivars.border_radius as CGFloat;

                // Expand the cutout by half the border width so the clear hole
                // extends just past the window edge. The border straddles the
                // window edge: outer half visible in the cutout, inner half
                // hidden behind the window.
                let cutout = NSRect::new(
                    NSPoint::new(ivars.cutout_x - half, ivars.cutout_y - half),
                    NSSize::new(ivars.cutout_w + ivars.border_width, ivars.cutout_h + ivars.border_width),
                );

                // Punch a rounded transparent hole using Clear compositing.
                if let Some(ctx) = NSGraphicsContext::currentContext() {
                    ctx.setCompositingOperation(NSCompositingOperation::Clear);
                    let hole = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        cutout, radius, radius,
                    );
                    hole.fill();
                    ctx.setCompositingOperation(NSCompositingOperation::SourceOver);
                }

                // Draw border centered on the window edge — half grows
                // outward (visible in the cutout), half grows inward (behind
                // the window).
                if ivars.has_border {
                    let border_rect = NSRect::new(
                        NSPoint::new(ivars.cutout_x, ivars.cutout_y),
                        NSSize::new(ivars.cutout_w, ivars.cutout_h),
                    );
                    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        border_rect, radius, radius,
                    );
                    path.setLineWidth(ivars.border_width as CGFloat);
                    let border_color = NSColor::colorWithSRGBRed_green_blue_alpha(
                        ivars.border_r as CGFloat,
                        ivars.border_g as CGFloat,
                        ivars.border_b as CGFloat,
                        ivars.border_opacity as CGFloat,
                    );
                    border_color.setStroke();
                    path.stroke();
                }
            }
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl DimView {
    fn new(mtm: MainThreadMarker, frame: NSRect, params: &DimParams) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::new(DimViewIvars::from_params(params)));
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_params(&self, params: &DimParams) {
        self.ivars().set(DimViewIvars::from_params(params));
        self.setNeedsDisplay(true);
    }
}

// ── Coordinate helpers ──────────────────────────────────────────────────

/// Convert an absolute CG screen frame (origin top-left, y-down) to Cocoa
/// screen coordinates (origin bottom-left of primary screen, y-up).
fn cg_abs_to_cocoa(frame: NSRect, primary_screen_height: f64) -> NSRect {
    let cocoa_y = primary_screen_height - frame.origin.y - frame.size.height;
    NSRect::new(NSPoint::new(frame.origin.x, cocoa_y), frame.size)
}

/// Height of the display at the global origin (the main display, whose Cocoa
/// frame origin is `(0, 0)`). The CG↔Cocoa Y-flip is anchored to this display,
/// so it must be *that* screen — `NSScreen::screens()[0]` is NOT reliably the
/// main display, and using the wrong one offsets the overlay (and, when
/// displays are stacked, lands it on the wrong monitor).
fn primary_screen_height(mtm: MainThreadMarker) -> f64 {
    let screens = NSScreen::screens(mtm);
    primary_screen_height_from(&screens)
}

fn primary_screen_height_from(screens: &objc2_foundation::NSArray<NSScreen>) -> f64 {
    let mut fallback = 0.0;
    let mut first = true;
    for screen in screens {
        let frame = screen.frame();
        if first {
            fallback = frame.size.height;
            first = false;
        }
        if frame.origin.x == 0.0 && frame.origin.y == 0.0 {
            return frame.size.height;
        }
    }
    fallback
}

/// Do two Cocoa rects overlap? Used to decide which displays a focused window
/// touches (a window straddling a seam touches both).
fn rects_intersect(a: NSRect, b: NSRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

// ── Overlay window factory ──────────────────────────────────────────────

fn make_overlay_window(mtm: MainThreadMarker, cocoa_frame: NSRect) -> Retained<NSWindow> {
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            cocoa_frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setIgnoresMouseEvents(true);
    window.setHasShadow(false);
    window.setLevel(NSFloatingWindowLevel);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenNone,
    );

    window
}
// ── OverlayManager ──────────────────────────────────────────────────────

struct ScreenOverlay {
    window: Retained<NSWindow>,
    view: Retained<DimView>,
    frame: NSRect,
    params: DimParams,
}

pub struct OverlayManager {
    mtm: Option<MainThreadMarker>,
    /// One overlay window per display. macOS will not reliably let a single
    /// window span multiple displays (with "Displays have separate Spaces" it
    /// renders on only one), so each screen gets its own overlay drawn in that
    /// screen's local coordinates. Indexed in lockstep with `NSScreen::screens`.
    overlays: Vec<ScreenOverlay>,
    hidden: bool,
}

impl OverlayManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm: Some(mtm),
            overlays: Vec::new(),
            hidden: false,
        }
    }

    /// Creates a headless overlay manager for unit tests running off the main
    /// thread: tracks `hidden` transitions without invoking `AppKit`.
    #[cfg(test)]
    pub fn new_headless() -> Self {
        Self {
            mtm: None,
            overlays: Vec::new(),
            hidden: false,
        }
    }

    /// Update the per-display overlays.
    /// `focused_abs_cg` is the focused window rect in absolute CG coords,
    /// or `None` if no window is focused.
    pub fn update(
        &mut self,
        dim_opacity: f32,
        dim_color: (f64, f64, f64),
        focused_abs_cg: Option<NSRect>,
        border: Option<&BorderParams>,
    ) {
        let Some(mtm) = self.mtm else {
            self.hidden = false;
            return;
        };
        let screens = NSScreen::screens(mtm);
        let screen_h = primary_screen_height_from(&screens);

        // The focused window in Cocoa global coords (shared across all screens).
        let focused_cocoa = focused_abs_cg.map(|cg| cg_abs_to_cocoa(cg, screen_h));

        // A display was added/removed — tear down and rebuild from scratch.
        if self.overlays.len() != screens.len() {
            for overlay in self.overlays.drain(..) {
                overlay.window.orderOut(None::<&AnyObject>);
            }
        }

        for (i, screen) in (&screens).into_iter().enumerate() {
            let frame = screen.frame();

            // Cut out the focused window on every display it touches, each in
            // that display's local (flipped, top-left origin) coordinates. A
            // window straddling a seam draws on both, clipped to each.
            let cutout_local = focused_cocoa
                .filter(|wc| rects_intersect(*wc, frame))
                .map(|wc| {
                    NSRect::new(
                        NSPoint::new(
                            wc.origin.x - frame.origin.x,
                            (frame.origin.y + frame.size.height) - (wc.origin.y + wc.size.height),
                        ),
                        wc.size,
                    )
                });

            let params = DimParams {
                opacity: dim_opacity,
                color: dim_color,
                cutout: cutout_local,
                border: border.cloned(),
            };

            if let Some(overlay) = self.overlays.get_mut(i) {
                if overlay.frame != frame {
                    overlay.window.setFrame_display(frame, false);
                    overlay.frame = frame;
                }
                if overlay.params != params {
                    // Mutate the existing view in-place so AppKit reuses its
                    // backing store and coalesces redraws into the vsync commit
                    // instead of tearing down `contentView` and synchronously
                    // rasterizing a full-screen Retina bitmap every tick.
                    overlay.view.set_params(&params);
                    overlay.params = params;
                }
                if self.hidden {
                    overlay.window.orderFront(None::<&AnyObject>);
                }
            } else {
                let window = make_overlay_window(mtm, frame);
                let view = DimView::new(mtm, frame, &params);
                window.setContentView(Some(&view));
                window.orderFront(None::<&AnyObject>);
                self.overlays.push(ScreenOverlay {
                    window,
                    view,
                    frame,
                    params,
                });
            }
        }
        self.hidden = false;
    }

    pub fn remove_all(&mut self) {
        for overlay in self.overlays.drain(..) {
            overlay.window.orderOut(None::<&AnyObject>);
        }
        self.hidden = false;
    }

    #[cfg(test)]
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn hide_all(&mut self) {
        if self.hidden {
            return;
        }
        for overlay in &self.overlays {
            overlay.window.orderOut(None::<&AnyObject>);
        }
        self.hidden = true;
    }
}

// ── FlashMessage ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct FlashMessageViewIvars {
    message: Retained<NSString>,
    is_badge: bool,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruFlashMessageView"]
    #[ivars = FlashMessageViewIvars]
    #[derive(Debug)]
    struct FlashMessageView;

    impl FlashMessageView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let ivars = self.ivars();
            let bounds = self.bounds();
            let is_badge = ivars.is_badge;

            // Drawn at full opacity; fade-out is driven on the GPU via
            // `NSWindow::setAlphaValue` so each fade frame avoids re-rasterizing text.
            // 1. Draw semi-transparent bezel
            let bezel_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.12, 0.12, 0.88);
            bezel_color.setFill();
            let radius = if is_badge {
                24.0
            } else {
                bounds.size.height / 2.0
            };
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                bounds, radius, radius,
            );
            path.fill();

            // Draw subtle border for contrast
            let border_color = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.15);
            border_color.setStroke();
            path.setLineWidth(1.0);
            path.stroke();

            // 2. Draw text
            let font = if is_badge {
                NSFont::boldSystemFontOfSize(bounds.size.height * 0.62)
            } else {
                NSFont::systemFontOfSize(30.0)
            };
            let color = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.95);

            let paragraph_style = unsafe {
                let style = NSParagraphStyle::defaultParagraphStyle().mutableCopy();
                let _: () = msg_send![&style, setAlignment: 1isize]; // Center (NSTextAlignmentCenter = 1)
                let _: () = msg_send![&style, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail = 4
                style
            };

            let attr_str: Retained<NSAttributedString> = unsafe {
                let font_key = NSString::from_str("NSFont");
                let color_key = NSString::from_str("NSColor");
                let para_key = NSString::from_str("NSParagraphStyle");

                let keys = [&*font_key, &*color_key, &*para_key];
                let objects = [
                    &*font as &AnyObject,
                    &*color as &AnyObject,
                    &*paragraph_style as &AnyObject,
                ];

                let attributes = NSDictionary::from_slices(&keys, &objects);
                let alloc = NSAttributedString::alloc();
                msg_send![alloc, initWithString: &*ivars.message, attributes: &*attributes]
            };

            let text_size: NSSize = unsafe { msg_send![&attr_str, size] };

            let text_rect = if is_badge {
                NSRect::new(
                    NSPoint::new(
                        bounds.origin.x + (bounds.size.width - text_size.width) / 2.0,
                        bounds.origin.y + (bounds.size.height - text_size.height) / 2.0,
                    ),
                    text_size,
                )
            } else {
                let h_pad = 24.0;
                let available_width = (bounds.size.width - (2.0 * h_pad)).max(1.0);
                NSRect::new(
                    NSPoint::new(
                        bounds.origin.x + h_pad,
                        bounds.origin.y + (bounds.size.height - text_size.height) / 2.0,
                    ),
                    NSSize::new(available_width, text_size.height),
                )
            };

            unsafe {
                let _: () = msg_send![&attr_str, drawInRect: text_rect];
            };
        }
    }
);

impl FlashMessageView {
    fn new(mtm: MainThreadMarker, frame: NSRect, message: &str, is_badge: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FlashMessageViewIvars {
            message: NSString::from_str(message),
            is_badge,
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

struct FlashWindowState {
    window: Retained<NSWindow>,
    message: String,
    top_right: NSPoint,
    size: NSSize,
}

pub struct FlashMessageManager {
    mtm: MainThreadMarker,
    active: Option<FlashWindowState>,
}

impl FlashMessageManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self { mtm, active: None }
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn show(&mut self, message: &str, opacity: f32, top_right_abs_cg: NSPoint) {
        const PADDING: f64 = 20.0;

        let alpha = CGFloat::from(opacity);
        if let Some(state) = &mut self.active
            && state.message == message
        {
            if state.top_right != top_right_abs_cg {
                let screen_h = primary_screen_height(self.mtm);
                let frame = NSRect::new(
                    NSPoint::new(
                        top_right_abs_cg.x - state.size.width - PADDING,
                        screen_h - (top_right_abs_cg.y + state.size.height + PADDING),
                    ),
                    state.size,
                );
                state.window.setFrame_display(frame, false);
                state.top_right = top_right_abs_cg;
            }
            state.window.setAlphaValue(alpha);
            return;
        }

        let is_badge = message.chars().count() <= 2;
        let screen_h = primary_screen_height(self.mtm);

        let size = if is_badge {
            NSSize::new(150.0, 150.0)
        } else {
            let font = NSFont::systemFontOfSize(30.0);
            let font_key = NSString::from_str("NSFont");
            let keys = [&*font_key];
            let objects = [&*font as &AnyObject];
            let attributes = NSDictionary::from_slices(&keys, &objects);
            let msg_ns = NSString::from_str(message);
            let attr_str: Retained<NSAttributedString> = unsafe {
                let alloc = NSAttributedString::alloc();
                msg_send![alloc, initWithString: &*msg_ns, attributes: &*attributes]
            };
            let text_size: NSSize = unsafe { msg_send![&attr_str, size] };
            let horizontal_padding = 48.0;
            let max_width = 780.0;
            let min_width = 140.0;
            let width = (text_size.width + horizontal_padding).clamp(min_width, max_width);
            NSSize::new(width, 64.0)
        };

        let cocoa_origin_x = top_right_abs_cg.x - size.width - PADDING;
        let cocoa_origin_y = screen_h - (top_right_abs_cg.y + size.height + PADDING);

        let frame = NSRect::new(NSPoint::new(cocoa_origin_x, cocoa_origin_y), size);
        let view = FlashMessageView::new(
            self.mtm,
            NSRect::new(NSPoint::new(0.0, 0.0), size),
            message,
            is_badge,
        );

        if let Some(state) = &mut self.active {
            state.window.setContentView(Some(&view));
            state.window.setFrame_display(frame, true);
            state.window.setAlphaValue(alpha);
            state.window.orderFront(None::<&AnyObject>);
            state.message.clear();
            state.message.push_str(message);
            state.top_right = top_right_abs_cg;
            state.size = size;
        } else {
            let window = make_overlay_window(self.mtm, frame);
            window.setLevel(NSFloatingWindowLevel + 1);
            window.setContentView(Some(&view));
            window.setAlphaValue(alpha);
            window.orderFront(None::<&AnyObject>);
            self.active = Some(FlashWindowState {
                window,
                message: message.to_string(),
                top_right: top_right_abs_cg,
                size,
            });
        }
    }

    pub fn remove(&mut self) {
        if let Some(state) = self.active.take() {
            state.window.orderOut(None::<&AnyObject>);
        }
    }
}

// ── Tab indicator ───────────────────────────────────────────────────────

/// A tabbed-display column on screen: its rect (CG absolute, like
/// `Window::frame()`) and its tabs in stack order.
#[derive(Clone, Debug, PartialEq)]
pub struct TabIndicatorGroup {
    pub column_rect: IRect,
    pub window_ids: Vec<WinID>,
    pub active_index: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct TabIndicatorState {
    /// Segment rects in the view's own local (flipped) coordinates.
    segments: Vec<IRect>,
    window_ids: Vec<WinID>,
    active_index: usize,
    active_color: (f64, f64, f64),
    inactive_color: (f64, f64, f64),
}

#[derive(Debug)]
struct TabIndicatorViewIvars {
    state: RefCell<TabIndicatorState>,
    events: EventSender,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruTabIndicatorView"]
    #[ivars = TabIndicatorViewIvars]
    #[derive(Debug)]
    struct TabIndicatorView;

    impl TabIndicatorView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let state = self.ivars().state.borrow();
            for (index, segment) in state.segments.iter().enumerate() {
                let (r, g, b) = if index == state.active_index {
                    state.active_color
                } else {
                    state.inactive_color
                };
                let color = NSColor::colorWithSRGBRed_green_blue_alpha(
                    r as CGFloat,
                    g as CGFloat,
                    b as CGFloat,
                    1.0,
                );
                color.setFill();
                NSBezierPath::fillRect(irect_to_nsrect(*segment));
            }
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: &NSEvent) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point_in_window: NSPoint = unsafe { msg_send![event, locationInWindow] };
            let local: NSPoint = unsafe {
                msg_send![self, convertPoint: point_in_window, fromView: Option::<&NSView>::None]
            };
            let ivars = self.ivars();
            let state = ivars.state.borrow();
            #[allow(clippy::cast_possible_truncation)]
            let point = Origin::new(local.x as i32, local.y as i32);
            let Some(index) = tab_indicator::hit_test(point, &state.segments) else {
                return;
            };
            let Some(&window_id) = state.window_ids.get(index) else {
                return;
            };
            if let Err(error) = ivars.events.send(Event::TabIndicatorClicked { window_id }) {
                warn!(%error, "unable to send tab indicator click");
            }
        }
    }
);

impl TabIndicatorView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        state: TabIndicatorState,
        events: EventSender,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TabIndicatorViewIvars {
            state: RefCell::new(state),
            events,
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

struct TabIndicatorEntry {
    window: Retained<NSWindow>,
    view: Retained<TabIndicatorView>,
    frame: NSRect,
}

fn irect_to_nsrect(rect: IRect) -> NSRect {
    NSRect::new(
        NSPoint::new(f64::from(rect.min.x), f64::from(rect.min.y)),
        NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
    )
}

/// Unlike `make_overlay_window`'s dim/flash windows, this one must actually
/// receive the click that switches tabs.
fn make_tab_indicator_window(mtm: MainThreadMarker, cocoa_frame: NSRect) -> Retained<NSWindow> {
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            cocoa_frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setIgnoresMouseEvents(false);
    window.setHasShadow(false);
    window.setLevel(NSFloatingWindowLevel);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenNone,
    );
    window
}

/// One indicator window per on-screen tabbed column, keyed by the group's
/// leader so it survives active-tab switches.
pub struct TabIndicatorManager {
    mtm: MainThreadMarker,
    events: EventSender,
    windows: HashMap<WinID, TabIndicatorEntry>,
}

impl TabIndicatorManager {
    pub fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            events,
            windows: HashMap::new(),
        }
    }

    /// Syncs the indicator windows to `groups`: stale ones are hidden and
    /// dropped, unchanged ones skip `WindowServer` IPC.
    pub fn update(
        &mut self,
        groups: &[TabIndicatorGroup],
        layout: &TabIndicatorLayout,
        active_color: (f64, f64, f64),
        inactive_color: (f64, f64, f64),
    ) {
        if groups.is_empty() {
            self.remove_all();
            return;
        }
        let screen_h = primary_screen_height(self.mtm);
        let mut seen = HashSet::new();

        for group in groups {
            let Some(&leader) = group.window_ids.first() else {
                continue;
            };
            seen.insert(leader);

            let indicator_rect = tab_indicator::indicator_rect(group.column_rect, layout);
            let local_rect = IRect::from_corners(Origin::ZERO, indicator_rect.size());
            let segments = tab_indicator::tab_segments(local_rect, group.window_ids.len(), layout);
            let frame = cg_abs_to_cocoa(irect_to_nsrect(indicator_rect), screen_h);

            if let Some(entry) = self.windows.get_mut(&leader) {
                let frame_changed = entry.frame != frame;
                let size_changed = entry.frame.size != frame.size;
                let content_changed = {
                    let mut state = entry.view.ivars().state.borrow_mut();
                    let changed = state.active_index != group.active_index
                        || state.active_color != active_color
                        || state.inactive_color != inactive_color
                        || state.window_ids != group.window_ids
                        || state.segments != segments;
                    if changed {
                        state.segments = segments;
                        state.window_ids.clone_from(&group.window_ids);
                        state.active_index = group.active_index;
                        state.active_color = active_color;
                        state.inactive_color = inactive_color;
                    }
                    changed
                };
                if size_changed {
                    entry
                        .view
                        .setFrame(NSRect::new(NSPoint::new(0.0, 0.0), frame.size));
                }
                if content_changed || size_changed {
                    entry.view.setNeedsDisplay(true);
                }
                if frame_changed {
                    entry
                        .window
                        .setFrame_display(frame, content_changed || size_changed);
                    entry.frame = frame;
                }
                if frame_changed || content_changed {
                    entry.window.orderFront(None::<&AnyObject>);
                }
            } else {
                let state = TabIndicatorState {
                    segments,
                    window_ids: group.window_ids.clone(),
                    active_index: group.active_index,
                    active_color,
                    inactive_color,
                };
                let window = make_tab_indicator_window(self.mtm, frame);
                let view = TabIndicatorView::new(
                    self.mtm,
                    NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                    state,
                    self.events.clone(),
                );
                window.setContentView(Some(&view));
                window.orderFront(None::<&AnyObject>);
                self.windows.insert(
                    leader,
                    TabIndicatorEntry {
                        window,
                        view,
                        frame,
                    },
                );
            }
        }

        self.windows.retain(|key, entry| {
            let keep = seen.contains(key);
            if !keep {
                entry.window.orderOut(None::<&AnyObject>);
            }
            keep
        });
    }

    pub fn remove_all(&mut self) {
        for (_, entry) in self.windows.drain() {
            entry.window.orderOut(None::<&AnyObject>);
        }
    }
}

//! Core Animation layer primitives and card/row label builders for the
//! overview overlay panels.

use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_app_kit::NSFont;
use objc2_core_foundation::{CFRetained, CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGImage};
use objc2_foundation::{NSArray, NSRange, NSSize, NSString, ns_string};
use objc2_quartz_core::{
    CABasicAnimation, CACurrentMediaTime, CALayer, CAMediaTiming as _, CASpringAnimation,
    CATextLayer, kCAAlignmentCenter, kCAAlignmentLeft, kCAAlignmentRight, kCAFillModeForwards,
    kCAGravityResizeAspect, kCATruncationEnd,
};

use super::view::CardMatch;
use super::{Rect, Spring};

/// Corner radius of a card when fully open, in points.
pub(super) const CARD_RADIUS: f64 = 10.0;

/// Without previews: a card's app icon size and title font size when fully
/// open, in points.
pub(super) const ICON_SIZE: f64 = 56.0;
const TITLE_FONT_SIZE: f64 = 12.0;

/// Size of a row's label text, in points.
const LABEL_FONT_SIZE: f64 = 15.0;

pub(super) fn fade_key() -> &'static NSString {
    ns_string!("paneru.fade")
}

/// How long the overlay takes to fade as a close lands.
const FADE_SECS: f64 = 0.04;

fn text_layer(
    string: &str,
    font: &NSFont,
    size: f64,
    alignment: &NSString,
    scale: f64,
) -> Retained<CATextLayer> {
    let text = CATextLayer::new();
    unsafe { text.setString(Some(&NSString::from_str(string))) };
    // SAFETY: `NSFont` is toll-free bridged to `CTFont`, a CF object.
    let ct_font = unsafe { &*(&raw const *font).cast::<objc2_core_foundation::CFType>() };
    unsafe { text.setFont(Some(ct_font)) };
    text.setFontSize(size);
    text.setForegroundColor(Some(&color(1.0, 1.0, 1.0, 0.85)));
    text.setAlignmentMode(alignment);
    text.setTruncationMode(unsafe { kCATruncationEnd });
    text.setContentsScale(scale);
    text
}

/// Computes an aspect-preserving frame for a row's workspace label inside its
/// `band` rect, scaling uniformly against `base` (the label's built bounds)
/// so zoom transitions never stretch or squash the text horizontally.
pub(super) fn row_label_rect(band: &Rect, base: (f64, f64)) -> Rect {
    let target_h = (LABEL_FONT_SIZE * 1.3).min(band.h).max(1.0);
    let scale = target_h / base.1.max(1.0);
    let h = (base.1 * scale).max(1.0);
    let w = (base.0 * scale).max(1.0);
    Rect::new(band.x + 4.0, band.y + band.h - h - 2.0, w, h)
}

/// Linear interpolation between two rects with a 1-point minimum extent so
/// slight rubber-band overshoots can never produce zero or negative scales.
pub(super) fn safe_lerp(a: &Rect, b: &Rect, t: f64) -> Rect {
    let mut rect = a.lerp(b, t);
    rect.w = rect.w.max(1.0);
    rect.h = rect.h.max(1.0);
    rect
}

/// A row's workspace name, in `rect` (overview points): it stays put
/// while the overview opens and only fades in. Always allocated at natural
/// line height (`LABEL_FONT_SIZE * 1.3`) so rebuilding panels in Fit-All
/// never clips glyphs or distorts scaling on return to Normal.
pub(super) fn row_label(virtual_index: u32, rect: &Rect, scale: f64) -> Animated {
    let name = format!(
        "Workspace {}",
        crate::menubar::virtual_workspace_label(virtual_index)
    );
    let font = NSFont::boldSystemFontOfSize(LABEL_FONT_SIZE);
    let text = text_layer(
        &name,
        &font,
        LABEL_FONT_SIZE,
        unsafe { kCAAlignmentLeft },
        scale,
    );
    let natural_h = LABEL_FONT_SIZE * 1.3;
    let natural_w = (rect.w - 8.0).max(1.0);
    let base = Rect::new(
        rect.x + 4.0,
        rect.y + rect.h - natural_h - 2.0,
        natural_w,
        natural_h,
    );
    let shown = row_label_rect(rect, (natural_w, natural_h));
    let mut label = Animated::new(Retained::into_super(text), base, base, (0.0, 1.0));
    label.rest = shown;
    label.overview = shown;
    label
}

/// Size of the search field's text, in points.
const SEARCH_FONT_SIZE: f64 = 20.0;
const SEARCH_COUNT_FONT_SIZE: f64 = 13.0;

/// The search field's layers.
pub(super) struct SearchBar {
    pub(super) bar: Retained<CALayer>,
    text: Retained<CATextLayer>,
    /// "3 matches", on the right.
    count: Retained<CATextLayer>,
    /// The blinking insertion point, after the typed text.
    caret: Retained<CALayer>,
    /// Where the text starts, and how wide it may get, in bar points.
    text_x: f64,
    text_w: f64,
    /// Last rendered `(query, match_count)` while visible; avoids redundant
    /// `CATextLayer` re-rasterisation and caret measurement on unchanged updates.
    shown: Option<(String, usize)>,
}

impl SearchBar {
    /// Shows `query` and `matches`, re-rasterising only the parts that changed.
    pub(super) fn show(&mut self, query: &str, matches: usize) {
        if self
            .shown
            .as_ref()
            .is_some_and(|(prev_query, prev_matches)| {
                prev_query == query && *prev_matches == matches
            })
        {
            return;
        }
        let query_changed = self
            .shown
            .as_ref()
            .is_none_or(|(prev_query, _)| prev_query != query);
        let count_changed = self
            .shown
            .as_ref()
            .is_none_or(|(prev_query, prev_matches)| {
                prev_query.is_empty() != query.is_empty() || *prev_matches != matches
            });
        if query_changed {
            let (text, alpha) = if query.is_empty() {
                ("Search windows by title or app", 0.55)
            } else {
                (query, 1.0)
            };
            unsafe { self.text.setString(Some(&NSString::from_str(text))) };
            self.text
                .setForegroundColor(Some(&color(1.0, 1.0, 1.0, alpha)));
            self.place_caret(query);
            blink(&self.caret);
        }
        if count_changed {
            let count = match (query.is_empty(), matches) {
                (true, _) => String::new(),
                (false, 0) => "No matches".to_owned(),
                (false, 1) => "1 match".to_owned(),
                (false, n) => format!("{n} matches"),
            };
            unsafe { self.count.setString(Some(&NSString::from_str(&count))) };
            // Red edge when nothing matches, blue otherwise.
            let edge = if !query.is_empty() && matches == 0 {
                color(1.0, 0.45, 0.45, 1.0)
            } else {
                match_color()
            };
            self.bar.setBorderColor(Some(&edge));
        }
        if self.shown.is_none() {
            self.bar.setHidden(false);
        }
        self.shown = Some((query.to_owned(), matches));
    }

    /// Hides the search bar and stops the caret blink animation.
    pub(super) fn hide(&mut self) {
        if self.shown.take().is_some() {
            self.bar.setHidden(true);
            self.caret.removeAnimationForKey(ns_string!("blink"));
        }
    }

    /// Moves the caret to the end of `query`.
    fn place_caret(&self, query: &str) {
        // Before the placeholder when empty, as in a text field.
        let x = if query.is_empty() {
            self.text_x - 4.0
        } else {
            self.text_x + text_width(query, SEARCH_FONT_SIZE, true).min(self.text_w) + 1.0
        };
        let mut frame = self.caret.frame();
        frame.origin.x = x;
        self.caret.setFrame(frame);
    }
}

/// Width of `text` set in the system font at `size` points.
fn text_width(text: &str, size: f64, bold: bool) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    let string = NSString::from_str(text);
    let size: NSSize = unsafe {
        let attributes: Retained<AnyObject> = msg_send![
            class!(NSDictionary),
            dictionaryWithObject: &*font,
            forKey: ns_string!("NSFont")
        ];
        msg_send![&*string, sizeWithAttributes: &*attributes]
    };
    size.width
}

/// Blinks `layer` on and off like a text caret, until it is removed.
fn blink(layer: &CALayer) {
    let values = NSArray::from_retained_slice(&[ns_number(1.0), ns_number(0.0)]);
    let times = NSArray::from_retained_slice(&[ns_number(0.0), ns_number(0.5)]);
    unsafe {
        let animation: Retained<AnyObject> = msg_send![
            class!(CAKeyframeAnimation),
            animationWithKeyPath: ns_string!("opacity")
        ];
        let _: () = msg_send![&*animation, setValues: &*values];
        let _: () = msg_send![&*animation, setKeyTimes: &*times];
        let _: () = msg_send![&*animation, setCalculationMode: ns_string!("discrete")];
        let _: () = msg_send![&*animation, setDuration: 1.06_f64];
        let _: () = msg_send![&*animation, setRepeatCount: f32::INFINITY];
        let _: () = msg_send![layer, addAnimation: &*animation, forKey: ns_string!("blink")];
    }
}

/// The search field: a rounded bar centred near the top of a panel `width`
/// points wide, `top` points down (below a notch), above the rows (it
/// doesn't scroll with them).
pub(super) fn search_bar(width: f64, top: f64, scale: f64) -> SearchBar {
    let (w, h) = (560.0_f64.min(width - 32.0), 46.0);
    let bar = CALayer::new();
    bar.setFrame(CGRect::new(
        CGPoint::new((width - w) / 2.0, top + 12.0),
        CGSize::new(w, h),
    ));
    bar.setBackgroundColor(Some(&color(0.09, 0.10, 0.12, 0.94)));
    bar.setBorderColor(Some(&match_color()));
    bar.setBorderWidth(1.5);
    bar.setCornerRadius(h / 2.0);
    bar.setShadowColor(Some(&color(0.0, 0.0, 0.0, 1.0)));
    bar.setShadowOpacity(0.5);
    bar.setShadowRadius(12.0);
    bar.setShadowOffset(CGSize::new(0.0, 4.0));
    bar.setHidden(true);

    let count_w = 110.0;
    let text_w = (w - 48.0 - count_w).max(1.0);
    let text = text_layer(
        "",
        &NSFont::boldSystemFontOfSize(SEARCH_FONT_SIZE),
        SEARCH_FONT_SIZE,
        unsafe { kCAAlignmentLeft },
        scale,
    );
    let text_h = SEARCH_FONT_SIZE * 1.3;
    text.setFrame(CGRect::new(
        CGPoint::new(26.0, (h - text_h) / 2.0),
        CGSize::new(text_w, text_h),
    ));
    bar.addSublayer(&text);

    let count = text_layer(
        "",
        &NSFont::systemFontOfSize(SEARCH_COUNT_FONT_SIZE),
        SEARCH_COUNT_FONT_SIZE,
        unsafe { kCAAlignmentRight },
        scale,
    );
    count.setForegroundColor(Some(&color(1.0, 1.0, 1.0, 0.6)));
    let count_h = SEARCH_COUNT_FONT_SIZE * 1.3;
    count.setFrame(CGRect::new(
        CGPoint::new(w - 22.0 - count_w, (h - count_h) / 2.0),
        CGSize::new(count_w, count_h),
    ));
    bar.addSublayer(&count);

    let caret = CALayer::new();
    let caret_h = SEARCH_FONT_SIZE * 1.2;
    caret.setFrame(CGRect::new(
        CGPoint::new(22.0, (h - caret_h) / 2.0),
        CGSize::new(2.0, caret_h),
    ));
    caret.setBackgroundColor(Some(&match_color()));
    caret.setCornerRadius(1.0);
    bar.addSublayer(&caret);
    SearchBar {
        bar,
        text,
        count,
        caret,
        text_x: 26.0,
        text_w,
        shown: None,
    }
}

/// Colour of the characters a search matched.
fn match_color() -> CFRetained<CGColor> {
    color(0.55, 0.75, 1.0, 1.0)
}

struct RenderedLine {
    text: Arc<str>,
    hits: Vec<usize>,
}

impl RenderedLine {
    fn matches(&self, text: &str, hits: &[usize]) -> bool {
        &*self.text == text && self.hits.as_slice() == hits
    }
}

/// A strip along the bottom of a card naming its app and title, with the
/// characters the search matched highlighted. Laid out in the card's bounds
/// space (see [`add_tile`]).
pub(super) struct SearchLabel {
    pub(super) bar: Retained<CALayer>,
    app: Retained<CATextLayer>,
    title: Retained<CATextLayer>,
    /// Bounds-space length of one point once open.
    unit: f64,
    last_app: Option<RenderedLine>,
    last_title: Option<RenderedLine>,
}

impl SearchLabel {
    const APP_FONT: f64 = 14.0;
    const TITLE_FONT: f64 = 12.5;

    /// A label strip along the bottom of `card`, added to `parent` (a
    /// layer covering the card).
    pub(super) fn new(card: &Animated, parent: &CALayer, scale: f64) -> Self {
        let unit = card.open_points(1.0);
        let (w, h) = card.base;
        let bar_h = (unit * 48.0).min(h);
        let bar = CALayer::new();
        bar.setFrame(CGRect::new(
            CGPoint::new(0.0, h - bar_h),
            CGSize::new(w, bar_h),
        ));
        bar.setBackgroundColor(Some(&color(0.05, 0.06, 0.08, 0.88)));
        let line = |y: f64, size: f64| {
            let text = CATextLayer::new();
            text.setTruncationMode(unsafe { kCATruncationEnd });
            text.setAlignmentMode(unsafe { kCAAlignmentLeft });
            // Rendered at its size on screen, not at the window's: the card
            // scales it down, and big windows would make huge textures.
            text.setContentsScale(scale / unit.max(f64::EPSILON));
            text.setFrame(CGRect::new(
                CGPoint::new(unit * 8.0, y),
                CGSize::new((w - unit * 16.0).max(1.0), unit * size * 1.3),
            ));
            bar.addSublayer(&text);
            text
        };
        let app = line(unit * 5.0, Self::APP_FONT);
        let title = line(unit * 25.0, Self::TITLE_FONT);
        parent.addSublayer(&bar);
        Self {
            bar,
            app,
            title,
            unit,
            last_app: None,
            last_title: None,
        }
    }

    pub(super) fn show(&mut self, label: &CardMatch) {
        if self
            .last_app
            .as_ref()
            .is_none_or(|prev| !prev.matches(&label.app, &label.app_hits))
        {
            let string = highlighted(
                &label.app,
                &label.app_hits,
                self.unit * Self::APP_FONT,
                true,
            );
            unsafe { self.app.setString(Some(&string)) };
            self.last_app = Some(RenderedLine {
                text: label.app.clone(),
                hits: label.app_hits.clone(),
            });
        }
        if self
            .last_title
            .as_ref()
            .is_none_or(|prev| !prev.matches(&label.title, &label.title_hits))
        {
            let string = highlighted(
                &label.title,
                &label.title_hits,
                self.unit * Self::TITLE_FONT,
                false,
            );
            unsafe { self.title.setString(Some(&string)) };
            self.last_title = Some(RenderedLine {
                text: label.title.clone(),
                hits: label.title_hits.clone(),
            });
        }
        if self.bar.isHidden() {
            self.bar.setHidden(false);
        }
    }

    pub(super) fn hide(&self) {
        if !self.bar.isHidden() {
            self.bar.setHidden(true);
        }
    }
}

/// `text` at `size` points, with the characters at `hits` (char indices)
/// bold and in [`match_color`].
fn highlighted(text: &str, hits: &[usize], size: f64, bold: bool) -> Retained<AnyObject> {
    let string = NSString::from_str(text);
    let attributed: Retained<AnyObject> = unsafe {
        msg_send![
            msg_send![class!(NSMutableAttributedString), alloc],
            initWithString: &*string
        ]
    };
    // CoreText's keys: what CATextLayer draws with.
    let font_key = ns_string!("NSFont");
    let color_key = ns_string!("CTForegroundColor");
    let cf = |object: &objc2_core_foundation::CFType| -> *const AnyObject {
        std::ptr::from_ref(object).cast()
    };
    let add = |key: &NSString, value: *const AnyObject, range: NSRange| {
        let _: () =
            unsafe { msg_send![&*attributed, addAttribute: key, value: value, range: range] };
    };
    let regular = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    let hit_font = NSFont::boldSystemFontOfSize(size);
    let plain = color(1.0, 1.0, 1.0, if bold { 1.0 } else { 0.88 });
    let accent = match_color();
    let all = NSRange::new(0, string.length());
    add(font_key, Retained::as_ptr(&regular).cast(), all);
    add(color_key, cf(&plain), all);
    // Char indices to UTF-16 ranges.
    let mut offset = 0;
    let mut hits = hits.iter().peekable();
    for (i, c) in text.chars().enumerate() {
        let len = c.len_utf16();
        if hits.peek() == Some(&&i) {
            hits.next();
            let range = NSRange::new(offset, len);
            add(font_key, Retained::as_ptr(&hit_font).cast(), range);
            add(color_key, cf(&accent), range);
        }
        offset += len;
    }
    attributed
}

/// A card without a preview: a plain tile with the app icon and the window
/// title in the middle. Sized in `card`'s bounds space (the window's real
/// size, scaled down by the card's transform), so it reads the same on
/// every card once open.
pub(super) fn add_tile(
    content: &CALayer,
    card: &Animated,
    title: Option<&str>,
    icon: Option<&CGImage>,
    scale: f64,
) {
    content.setBackgroundColor(Some(&color(0.22, 0.24, 0.28, 1.0)));
    let (w, h) = card.base;
    let icon_size = card.open_points(ICON_SIZE).min(w).min(h);
    let font_size = card.open_points(TITLE_FONT_SIZE);
    let gap = card.open_points(8.0);
    let text_h = font_size * 1.4;
    let top = (h - icon_size - gap - text_h) / 2.0;
    if let Some(image) = icon {
        let layer = CALayer::new();
        layer.setFrame(CGRect::new(
            CGPoint::new((w - icon_size) / 2.0, top.max(0.0)),
            CGSize::new(icon_size, icon_size),
        ));
        layer.setContentsGravity(unsafe { kCAGravityResizeAspect });
        set_contents(&layer, image);
        content.addSublayer(&layer);
    }
    let Some(title) = title.filter(|t| !t.is_empty()) else {
        return;
    };
    let font = NSFont::systemFontOfSize(TITLE_FONT_SIZE);
    let text = text_layer(
        title,
        &font,
        font_size,
        unsafe { kCAAlignmentCenter },
        scale,
    );
    let margin = card.open_points(12.0);
    text.setFrame(CGRect::new(
        CGPoint::new(margin, (top + icon_size + gap).min(h - text_h)),
        CGSize::new((w - 2.0 * margin).max(1.0), text_h),
    ));
    content.addSublayer(&text);
}

pub(super) fn color(r: f64, g: f64, b: f64, a: f64) -> CFRetained<CGColor> {
    CGColor::new_srgb(r, g, b, a)
}

fn centre(r: &Rect) -> CGPoint {
    let (x, y) = r.centre();
    CGPoint::new(x, y)
}

fn ns_value_point(p: CGPoint) -> Retained<AnyObject> {
    unsafe { msg_send![class!(NSValue), valueWithPoint: p] }
}

pub(super) fn ns_number(v: f64) -> Retained<AnyObject> {
    unsafe { msg_send![class!(NSNumber), numberWithDouble: v] }
}

fn set_key_path(layer: &CALayer, key: &NSString, value: f64) {
    let value = ns_number(value);
    unsafe {
        let _: () = msg_send![layer, setValue: &*value, forKeyPath: key];
    }
}

fn spring_anim(
    key: &NSString,
    from: &AnyObject,
    to: &AnyObject,
    spring: &Spring,
    duration: f64,
) -> Retained<CASpringAnimation> {
    let anim = CASpringAnimation::animationWithKeyPath(Some(key));
    anim.setMass(1.0);
    anim.setStiffness(spring.stiffness());
    anim.setDamping(spring.damping());
    anim.setInitialVelocity(spring.normalized_velocity());
    unsafe {
        anim.setFromValue(Some(from));
        anim.setToValue(Some(to));
    }
    anim.setDuration(duration);
    anim
}

/// Fades `layer` out over the last [`FADE_SECS`] of a close lasting `secs`,
/// on the render server: the real windows show at the moment the close
/// lands even when the main thread is too busy to take the overlay down.
pub(super) fn fade_out_at_end(layer: &CALayer, secs: f64) {
    let fade = CABasicAnimation::animationWithKeyPath(Some(ns_string!("opacity")));
    unsafe {
        fade.setFromValue(Some(&ns_number(1.0)));
        fade.setToValue(Some(&ns_number(0.0)));
    }
    fade.setBeginTime(CACurrentMediaTime() + (secs - FADE_SECS).max(0.0));
    fade.setDuration(FADE_SECS.min(secs));
    fade.setFillMode(unsafe { kCAFillModeForwards });
    fade.setRemovedOnCompletion(false);
    layer.addAnimation_forKey(&fade, Some(fade_key()));
}

pub(super) fn set_contents(layer: &CALayer, image: &CGImage) {
    // SAFETY: a CGImage is a CF object, usable as `id` layer contents.
    let object = unsafe { &*(&raw const *image).cast::<AnyObject>() };
    unsafe { layer.setContents(Some(object)) };
}

/// A layer whose frame interpolates between `rest` (progress 0) and
/// `overview` (progress 1). Bounds stay at `base`; the frame is produced
/// with `position` and `transform.scale`.
pub(super) struct Animated {
    pub(super) layer: Retained<CALayer>,
    pub(super) rest: Rect,
    pub(super) overview: Rect,
    /// Opacity at progress 0 and 1.
    opacity: (f64, f64),
    pub(super) base: (f64, f64),
    /// Highlight ring width in bounds space when fully open; it grows in with
    /// progress so nothing outlines the real screen at the start.
    ring: f64,
    /// Corner radius in bounds space when fully open; grows in like `ring`
    /// so the full-size frame at progress 0 has square corners.
    pub(super) corner: f64,
    /// Rounded and clipped with `layer` (a card's content, which does the
    /// clipping so the outline can sit outside the card).
    clip: Option<Retained<CALayer>>,
    /// Draws the ring outside the layer, `gap` (bounds space, when fully
    /// open) away from its edge, instead of as `layer`'s own inward border.
    outline: Option<Retained<CALayer>>,
    gap: f64,
    /// Monotonic counter giving each additive morph animation a unique key on
    /// `layer` so rapid consecutive morphs compose rather than overwrite.
    morph_seq: u64,
}

impl Animated {
    pub(super) fn new(
        layer: Retained<CALayer>,
        rest: Rect,
        overview: Rect,
        opacity: (f64, f64),
    ) -> Self {
        let base = if rest.w >= 1.0 && rest.h >= 1.0 {
            (rest.w, rest.h)
        } else {
            (overview.w.max(1.0), overview.h.max(1.0))
        };
        layer.setBounds(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(base.0, base.1),
        ));
        Self {
            layer,
            rest,
            overview,
            opacity,
            base,
            ring: 0.0,
            corner: 0.0,
            clip: None,
            outline: None,
            gap: 0.0,
            morph_seq: 0,
        }
    }

    /// Clips to `clip` instead of the layer's own bounds and draws the ring
    /// on an outline around the layer, `gap` points out when fully open, so
    /// it doesn't cover the edge of what the layer shows.
    pub(super) fn ring_outside(
        &mut self,
        clip: Retained<CALayer>,
        color: &CGColor,
        width: f64,
        gap: f64,
    ) {
        self.layer.setMasksToBounds(false);
        clip.setMasksToBounds(true);
        let outline = CALayer::new();
        outline.setPosition(CGPoint::new(self.base.0 / 2.0, self.base.1 / 2.0));
        outline.setBorderColor(Some(color));
        self.layer.addSublayer(&outline);
        self.ring = self.open_points(width);
        self.gap = self.open_points(gap);
        self.clip = Some(clip);
        self.outline = Some(outline);
    }

    /// Visits each layer property that grows in with progress: the layer, the
    /// key path, its value at progress 0, and how much it grows by progress 1
    /// (the outline's size starts from the layer's).
    fn for_each_decoration(&self, mut visit: impl FnMut(&CALayer, &'static NSString, f64, f64)) {
        let corner = ns_string!("cornerRadius");
        visit(&self.layer, corner, 0.0, self.corner);
        if let Some(clip) = &self.clip {
            visit(clip, corner, 0.0, self.corner);
        }
        if let Some(outline) = &self.outline {
            let out = self.gap + self.ring;
            visit(outline, ns_string!("borderWidth"), 0.0, self.ring);
            visit(outline, corner, 0.0, self.corner + out);
            visit(
                outline,
                ns_string!("bounds.size.width"),
                self.base.0,
                2.0 * out,
            );
            visit(
                outline,
                ns_string!("bounds.size.height"),
                self.base.1,
                2.0 * out,
            );
        }
    }

    /// Sets the decorations for progress `p`, without animating.
    pub(super) fn decorate(&self, p: f64) {
        let p = p.clamp(0.0, 1.0);
        let corner = self.corner * p;
        self.layer.setCornerRadius(corner);
        if let Some(clip) = &self.clip {
            clip.setCornerRadius(corner);
        }
        if let Some(outline) = &self.outline {
            let out = self.gap + self.ring;
            outline.setBorderWidth(self.ring * p);
            outline.setCornerRadius((self.corner + out) * p);
            let grow = 2.0 * out * p;
            outline.setBounds(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(self.base.0 + grow, self.base.1 + grow),
            ));
        }
    }

    /// Changes selection without disturbing the ring's geometry animation.
    pub(super) fn show_ring(&self, on: bool) {
        if let Some(outline) = &self.outline {
            outline.setHidden(!on);
        }
    }

    /// Bounds-space length that renders as `points` when fully open.
    pub(super) fn open_points(&self, points: f64) -> f64 {
        points * self.base.0 / self.overview.w.max(1.0)
    }

    pub(super) fn frame(&self, p: f64) -> Rect {
        safe_lerp(&self.rest, &self.overview, p)
    }

    pub(super) fn stop_animations(&self) {
        self.layer.removeAllAnimations();
        if let Some(outline) = &self.outline {
            outline.removeAllAnimations();
        }
        if let Some(clip) = &self.clip {
            clip.removeAllAnimations();
        }
    }

    fn opacity_at(&self, p: f64) -> f64 {
        (self.opacity.0 + (self.opacity.1 - self.opacity.0) * p).clamp(0.0, 1.0)
    }

    fn apply(&self, f: &Rect, opacity: f64) {
        self.layer.setPosition(centre(f));
        self.layer.setAffineTransform(CGAffineTransform {
            a: f.w / self.base.0,
            b: 0.0,
            c: 0.0,
            d: f.h / self.base.1,
            tx: 0.0,
            ty: 0.0,
        });
        #[allow(clippy::cast_possible_truncation)]
        self.layer.setOpacity(opacity as f32);
    }

    pub(super) fn set(&self, p: f64) {
        self.apply(&self.frame(p), self.opacity_at(p));
        self.decorate(p);
    }

    /// Places a layer directly at `rect` with opacity and (optionally)
    /// decorations at open progress `p`, removing in-flight animations when
    /// `clear_animations` is set.
    pub(super) fn set_rect_at_progress(
        &self,
        rect: &Rect,
        p: f64,
        clear_animations: bool,
        update_decorations: bool,
    ) {
        if clear_animations {
            self.stop_animations();
        }
        self.apply(rect, self.opacity_at(p));
        if update_decorations {
            self.decorate(p);
        }
    }

    /// Springs a layer from `from` (at open progress `from_p`) to `to` (fully
    /// open, `1.0`), storing `target_overview` as its new open frame while
    /// keeping `rest` untouched for a later close.
    pub(super) fn animate_between(
        &mut self,
        from: &Rect,
        to: &Rect,
        target_overview: Rect,
        from_p: f64,
        spring: &Spring,
        duration: f64,
    ) {
        self.overview = target_overview;
        let opacity = (self.opacity_at(from_p), self.opacity_at(1.0));
        self.spring_between(from, to, opacity, spring, duration);
        if (1.0 - from_p).abs() > f64::EPSILON {
            self.animate_decorations(from_p, 1.0, spring, duration);
        } else {
            self.decorate(1.0);
        }
    }

    /// Springs from a live mid-zoom frame/progress (`from`, `from_p`) to `to`
    /// (closed, `0.0`) without overwriting `self.overview`, so reopening mid-close
    /// still targets the true settled stage.
    pub(super) fn animate_close_to(
        &self,
        from: &Rect,
        to: &Rect,
        from_p: f64,
        spring: &Spring,
        duration: f64,
    ) {
        let opacity = (self.opacity_at(from_p), self.opacity_at(0.0));
        self.spring_between(from, to, opacity, spring, duration);
        self.animate_decorations(from_p, 0.0, spring, duration);
    }

    fn spring_between(
        &self,
        a: &Rect,
        b: &Rect,
        opacity: (f64, f64),
        spring: &Spring,
        duration: f64,
    ) {
        self.stop_animations();
        self.apply(b, opacity.1);
        let anims = [
            spring_anim(
                ns_string!("position"),
                &ns_value_point(centre(a)),
                &ns_value_point(centre(b)),
                spring,
                duration,
            ),
            spring_anim(
                ns_string!("transform.scale.x"),
                &ns_number(a.w / self.base.0),
                &ns_number(b.w / self.base.0),
                spring,
                duration,
            ),
            spring_anim(
                ns_string!("transform.scale.y"),
                &ns_number(a.h / self.base.1),
                &ns_number(b.h / self.base.1),
                spring,
                duration,
            ),
        ];
        for anim in &anims {
            let key = anim.keyPath();
            self.layer.addAnimation_forKey(anim, key.as_deref());
        }
        if (opacity.0 - opacity.1).abs() > f64::EPSILON {
            let fade = spring_anim(
                ns_string!("opacity"),
                &ns_number(opacity.0),
                &ns_number(opacity.1),
                spring,
                duration,
            );
            let key = fade.keyPath();
            self.layer.addAnimation_forKey(&fade, key.as_deref());
        }
    }

    fn animate_decorations(&self, from_p: f64, to_p: f64, spring: &Spring, duration: f64) {
        self.for_each_decoration(|layer, key, start, full| {
            if full <= 0.0 {
                return;
            }
            let at = |p: f64| start + full * p.clamp(0.0, 1.0);
            set_key_path(layer, key, at(to_p));
            let grow = spring_anim(
                key,
                &ns_number(at(from_p)),
                &ns_number(at(to_p)),
                spring,
                duration,
            );
            layer.addAnimation_forKey(&grow, Some(key));
        });
    }

    /// Springs from progress `spring.from` to `spring.to` over `duration` seconds.
    pub(super) fn animate(&self, spring: &Spring, duration: f64) {
        let (a, b) = (self.frame(spring.from), self.frame(spring.to));
        let opacity = (self.opacity_at(spring.from), self.opacity_at(spring.to));
        self.spring_between(&a, &b, opacity, spring, duration);
        self.animate_decorations(spring.from, spring.to, spring, duration);
    }

    /// Moves the open (and rest) frame to new targets, springing from where
    /// it is now. Assumes the overview is fully open.
    ///
    /// Layers additive `CASpringAnimation`s (`delta → 0`) onto the updated
    /// model target instead of calling `removeAllAnimations()`, so repeated
    /// focus steps while an earlier slide is still in flight keep their live
    /// position and velocity rather than snapping to the previous target.
    pub(super) fn morph(&mut self, rest: Rect, overview: Rect, spring: &Spring, duration: f64) {
        let from = self.overview;
        self.rest = rest;
        self.overview = overview;
        if from != overview {
            self.apply(&overview, self.opacity_at(1.0));
            self.morph_seq += 1;
            let seq = self.morph_seq;
            let (ca, cb) = (centre(&from), centre(&overview));
            let (dx, dy) = (ca.x - cb.x, ca.y - cb.y);
            if dx.abs() > f64::EPSILON || dy.abs() > f64::EPSILON {
                let anim = spring_anim(
                    ns_string!("position"),
                    &ns_value_point(CGPoint::new(dx, dy)),
                    &ns_value_point(CGPoint::new(0.0, 0.0)),
                    spring,
                    duration,
                );
                anim.setAdditive(true);
                let key = NSString::from_str(&format!("paneru.morph.{seq:08}.position"));
                self.layer.addAnimation_forKey(&anim, Some(&key));
            }
            for (key_path, axis, delta) in [
                (
                    ns_string!("transform.scale.x"),
                    "x",
                    (from.w - overview.w) / self.base.0,
                ),
                (
                    ns_string!("transform.scale.y"),
                    "y",
                    (from.h - overview.h) / self.base.1,
                ),
            ] {
                if delta.abs() > f64::EPSILON {
                    let anim = spring_anim(
                        key_path,
                        &ns_number(delta),
                        &ns_number(0.0),
                        spring,
                        duration,
                    );
                    anim.setAdditive(true);
                    let key = NSString::from_str(&format!("paneru.morph.{seq:08}.scale.{axis}"));
                    self.layer.addAnimation_forKey(&anim, Some(&key));
                }
            }
        }
        self.decorate(1.0);
    }
}

/// Serializes headless `CALayer` tests and holds an explicit `CATransaction`
/// across each test body (committing and flushing before releasing the lock).
///
/// On headless worker threads (no `NSWindow` / `CAContext`), any thread exiting
/// with an uncommitted implicit `CATransaction` triggers Core Animation's root
/// flush, which strips `removedOnCompletion` animations from headless layers
/// process-wide — racing with tests that inspect live `CAAnimation`s.
#[cfg(test)]
pub(super) fn with_headless_ca<R>(f: impl FnOnce() -> R) -> R {
    use objc2_quartz_core::CATransaction;

    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    scopeguard::defer! {
        CATransaction::commit();
        CATransaction::flush();
    }
    f()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::overview::SPRING_RESPONSE;

    #[test]
    fn search_label_and_bar_skip_redundant_text_updates() {
        with_headless_ca(|| {
            let frame = Rect::new(0.0, 0.0, 640.0, 480.0);
            let card = Animated::new(CALayer::new(), frame, frame, (1.0, 1.0));
            let parent = CALayer::new();
            let mut label = SearchLabel::new(&card, &parent, 2.0);
            let first = CardMatch {
                app: "Brave Browser".into(),
                title: "GitHub - paneru".into(),
                app_hits: vec![0, 1, 2, 3, 4],
                title_hits: vec![],
            };
            label.show(&first);
            let app_ptr = label.app.string().map(|s| Retained::as_ptr(&s) as usize);
            let title_ptr = label.title.string().map(|s| Retained::as_ptr(&s) as usize);
            assert!(app_ptr.is_some() && title_ptr.is_some());

            // Identical match leaves both CATextLayers untouched.
            label.show(&first);
            assert_eq!(
                label.app.string().map(|s| Retained::as_ptr(&s) as usize),
                app_ptr
            );
            assert_eq!(
                label.title.string().map(|s| Retained::as_ptr(&s) as usize),
                title_ptr
            );

            // Changing only title_hits re-renders title without touching app.
            let second = CardMatch {
                title_hits: vec![0, 3],
                ..first
            };
            label.show(&second);
            assert_eq!(
                label.app.string().map(|s| Retained::as_ptr(&s) as usize),
                app_ptr
            );
            assert_ne!(
                label.title.string().map(|s| Retained::as_ptr(&s) as usize),
                title_ptr
            );

            // SearchBar caches `(query, matches)` and updates only count when query is unchanged.
            let mut bar = search_bar(1200.0, 0.0, 2.0);
            assert!(bar.bar.isHidden());
            bar.show("brave", 3);
            assert!(!bar.bar.isHidden());
            let text_ptr = bar.text.string().map(|s| Retained::as_ptr(&s) as usize);
            let count_ptr = bar.count.string().map(|s| Retained::as_ptr(&s) as usize);
            bar.show("brave", 3);
            assert_eq!(
                bar.text.string().map(|s| Retained::as_ptr(&s) as usize),
                text_ptr
            );
            assert_eq!(
                bar.count.string().map(|s| Retained::as_ptr(&s) as usize),
                count_ptr
            );
            bar.show("brave", 2);
            assert_eq!(
                bar.text.string().map(|s| Retained::as_ptr(&s) as usize),
                text_ptr
            );
            assert_ne!(
                bar.count.string().map(|s| Retained::as_ptr(&s) as usize),
                count_ptr
            );
            bar.hide();
            assert!(bar.bar.isHidden());
            assert!(unsafe { bar.caret.animationForKey(ns_string!("blink")) }.is_none());
        });
    }

    #[test]
    fn showing_a_ring_during_opening_preserves_its_animated_geometry() {
        with_headless_ca(|| {
            let frame = Rect::new(0.0, 0.0, 640.0, 480.0);
            let mut card = Animated::new(CALayer::new(), frame, frame, (1.0, 1.0));
            card.corner = 12.0;
            card.ring_outside(CALayer::new(), &color(1.0, 1.0, 1.0, 1.0), 4.0, 2.0);
            card.show_ring(false);
            card.set(0.25);

            let outline = card.outline.as_ref().unwrap();
            assert!(outline.isHidden());
            card.show_ring(true);
            assert!(!outline.isHidden());
            assert!((outline.borderWidth() - 1.0).abs() < 1e-6);
            assert!((card.layer.cornerRadius() - 3.0).abs() < 1e-6);
        });
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct AnimIdentity {
        from_x: u64,
        from_y: u64,
        to_x: u64,
        to_y: u64,
    }

    /// Tracks when each `CAAnimation` currently attached to a `CALayer` began,
    /// mirroring `CARenderServer` stamping `beginTime` on `addAnimation:forKey:`.
    #[derive(Default)]
    struct AnimationClock {
        started: HashMap<String, (AnimIdentity, f64)>,
    }

    impl AnimationClock {
        fn sync(&mut self, layer: &CALayer, now: f64) {
            let mut live = HashMap::new();
            let Some(keys) = layer.animationKeys() else {
                self.started.clear();
                return;
            };
            for key in &keys {
                let Some(anim) = (unsafe { layer.animationForKey(&key) }) else {
                    continue;
                };
                let Ok(spring) = anim.downcast::<CASpringAnimation>() else {
                    continue;
                };
                let id = anim_identity(&spring);
                let name = key.to_string();
                let start = match self.started.get(&name) {
                    Some((prev_id, t0)) if *prev_id == id => *t0,
                    _ => now,
                };
                live.insert(name, (id, start));
            }
            self.started = live;
        }

        /// Evaluates the composite presentation `(frame_x, vx, width)` of `card`
        /// at `now` using Core Animation's render-server composition rules
        /// (model value + active animations in key order).
        fn sample(&self, card: &Animated, now: f64) -> (f64, f64, f64) {
            let mut cx = card.layer.position().x;
            let mut vx = 0.0;
            let sx_key = NSString::from_str("transform.scale.x");
            let model_sx: f64 = unsafe {
                let num: Retained<AnyObject> = msg_send![&card.layer, valueForKeyPath: &*sx_key];
                msg_send![&*num, doubleValue]
            };
            let mut sx = model_sx;

            if let Some(keys) = card.layer.animationKeys() {
                let mut names: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
                names.sort();
                for name in names {
                    let Some((_, start)) = self.started.get(&name) else {
                        continue;
                    };
                    let dt = now - start;
                    let Some(anim) =
                        (unsafe { card.layer.animationForKey(&NSString::from_str(&name)) })
                    else {
                        continue;
                    };
                    let Ok(spring_anim) = anim.downcast::<CASpringAnimation>() else {
                        continue;
                    };
                    if dt < 0.0 || dt >= spring_anim.duration() {
                        continue;
                    }
                    let Some(key_path) = spring_anim.keyPath() else {
                        continue;
                    };
                    let omega = spring_anim.stiffness().sqrt();
                    let Some((from, to)) = endpoints(&spring_anim) else {
                        continue;
                    };
                    let eval = |a: f64, b: f64| -> (f64, f64) {
                        let s = Spring {
                            from: a,
                            to: b,
                            velocity: spring_anim.initialVelocity() * (b - a),
                            omega,
                        };
                        (s.value(dt), s.velocity_at(dt))
                    };
                    match key_path.to_string().as_str() {
                        "position" => {
                            let (px, pvx) = eval(from.0, to.0);
                            if spring_anim.isAdditive() {
                                cx += px;
                                vx += pvx;
                            } else {
                                cx = px;
                                vx = pvx;
                            }
                        }
                        "transform.scale.x" => {
                            let (psx, _) = eval(from.0, to.0);
                            if spring_anim.isAdditive() {
                                sx += psx;
                            } else {
                                sx = psx;
                            }
                        }
                        _ => {}
                    }
                }
            }
            let width = card.base.0 * sx;
            let frame_x = cx - width / 2.0;
            (frame_x, vx, width)
        }
    }

    fn endpoints(anim: &CASpringAnimation) -> Option<((f64, f64), (f64, f64))> {
        let key_path = anim.keyPath()?.to_string();
        let from = anim.fromValue()?;
        let to = anim.toValue()?;
        if key_path == "position" {
            let fp: CGPoint = unsafe { msg_send![&*from, pointValue] };
            let tp: CGPoint = unsafe { msg_send![&*to, pointValue] };
            Some(((fp.x, fp.y), (tp.x, tp.y)))
        } else {
            let fv: f64 = unsafe { msg_send![&*from, doubleValue] };
            let tv: f64 = unsafe { msg_send![&*to, doubleValue] };
            Some(((fv, 0.0), (tv, 0.0)))
        }
    }

    fn anim_identity(anim: &CASpringAnimation) -> AnimIdentity {
        let ((fx, fy), (tx, ty)) = endpoints(anim).unwrap_or_default();
        AnimIdentity {
            from_x: fx.to_bits(),
            from_y: fy.to_bits(),
            to_x: tx.to_bits(),
            to_y: ty.to_bits(),
        }
    }

    #[test]
    fn repeated_morphs_preserve_in_flight_position_and_velocity() {
        use objc2_quartz_core::CATransaction;

        with_headless_ca(|| {
            let rest = Rect::new(0.0, 0.0, 1200.0, 800.0);
            let open_0 = Rect::new(1000.0, 100.0, 600.0, 400.0);
            let mut card = Animated::new(CALayer::new(), rest, open_0, (1.0, 1.0));
            // Freeze the test layer's media clock so OS scheduler preemption >363ms
            // under heavy parallel test load never expires animations mid-assertion.
            card.layer.setSpeed(0.0);
            card.set(1.0);

            let spring = Spring::new(0.0, 1.0, 0.0, SPRING_RESPONSE);
            let duration = spring.visible_duration();
            let mut clock = AnimationClock::default();
            let step = |card: &mut Animated, clock: &mut AnimationClock, target: Rect, now: f64| {
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                card.morph(rest, target, &spring, duration);
                CATransaction::commit();
                clock.sync(&card.layer, now);
            };

            // 1st focus change at t = 0ms: strip slides left by 400pt (1000 -> 600).
            let open_1 = Rect::new(600.0, 100.0, 600.0, 400.0);
            step(&mut card, &mut clock, open_1, 0.0);

            let (x_start, vx_start, _) = clock.sample(&card, 0.0);
            assert!(
                (x_start - 1000.0).abs() < 1e-6 && vx_start.abs() < 1e-6,
                "first morph must start smoothly from 1000.0, got x={x_start}, vx={vx_start}"
            );

            // 60ms into the slide, the card is mid-flight with substantial leftward velocity.
            let (x_mid_1, vx_mid_1, _) = clock.sample(&card, 0.06);
            assert!(
                x_mid_1 > 750.0 && x_mid_1 < 900.0 && vx_mid_1 < -2000.0,
                "card should be mid-slide at t=60ms, got x={x_mid_1}, vx={vx_mid_1}"
            );

            // 2nd focus change in the same direction at t = 60ms (600 -> 200):
            // must NOT snap forward to 600.0 or zero out velocity!
            let open_2 = Rect::new(200.0, 100.0, 600.0, 400.0);
            step(&mut card, &mut clock, open_2, 0.06);

            let (x_after_2, vx_after_2, _) = clock.sample(&card, 0.06);
            assert!(
                (x_after_2 - x_mid_1).abs() < 1e-6,
                "2nd morph jumped position instantaneously from {x_mid_1:.2} to {x_after_2:.2}"
            );
            assert!(
                (vx_after_2 - vx_mid_1).abs() < 1e-6,
                "2nd morph reset velocity from {vx_mid_1:.1} to {vx_after_2:.1}"
            );

            // 3rd focus change in the same direction at t = 120ms (200 -> -200)
            // plus a width change (600 -> 450) to verify scale continuity too.
            let (x_mid_2, vx_mid_2, w_mid_2) = clock.sample(&card, 0.12);
            let open_3 = Rect::new(-200.0, 100.0, 450.0, 300.0);
            step(&mut card, &mut clock, open_3, 0.12);

            let (x_after_3, vx_after_3, w_after_3) = clock.sample(&card, 0.12);
            assert!(
                (x_after_3 - x_mid_2).abs() < 1e-6,
                "3rd morph jumped position instantaneously from {x_mid_2:.2} to {x_after_3:.2}"
            );
            assert!(
                (vx_after_3 - vx_mid_2).abs() < 1e-6,
                "3rd morph reset velocity from {vx_mid_2:.1} to {vx_after_3:.1}"
            );
            assert!(
                (w_after_3 - w_mid_2).abs() < 1e-6,
                "3rd morph jumped width from {w_mid_2:.2} to {w_after_3:.2}"
            );

            // Once all additive springs finish, the card rests at the final target.
            let settled_t = 0.12 + spring.visible_duration() + 0.01;
            let (x_end, vx_end, w_end) = clock.sample(&card, settled_t);
            assert!(
                (x_end - (-200.0)).abs() < 1e-6
                    && vx_end.abs() < 1e-6
                    && (w_end - 450.0).abs() < 1e-6,
                "settled card should rest at (-200, w=450), got x={x_end}, vx={vx_end}, w={w_end}"
            );

            // Reversing direction mid-flight (e.g. focus east then focus west 50ms
            // later) also preserves position and velocity without snapping.
            let open_4 = Rect::new(200.0, 100.0, 450.0, 300.0);
            step(&mut card, &mut clock, open_4, settled_t);
            let rev_t = settled_t + 0.05;
            let (x_before_rev, vx_before_rev, _) = clock.sample(&card, rev_t);
            step(&mut card, &mut clock, open_3, rev_t);
            let (x_after_rev, vx_after_rev, _) = clock.sample(&card, rev_t);
            assert!(
                (x_after_rev - x_before_rev).abs() < 1e-6
                    && (vx_after_rev - vx_before_rev).abs() < 1e-6,
                "direction reversal jumped from ({x_before_rev:.2}, {vx_before_rev:.1}) to ({x_after_rev:.2}, {vx_after_rev:.1})"
            );
        });
    }

    #[test]
    fn row_label_rect_scales_uniformly_when_band_shrinks_and_widens() {
        let base_h = LABEL_FONT_SIZE * 1.3;
        let base = (692.0, base_h);
        // Normal band: 1:1 scale, exact match with initial row_label placement.
        let normal_band = Rect::new(450.0, 48.0, 700.0, 26.0);
        let normal = row_label_rect(&normal_band, base);
        assert!((normal.w / base.0 - 1.0).abs() < 1e-9);
        assert!((normal.h / base.1 - 1.0).abs() < 1e-9);
        assert!((normal.x - 454.0).abs() < 1e-9);

        // Fit-all band: wider horizontally, shorter vertically -> uniform scale.
        let fit_band = Rect::new(24.0, 30.0, 1500.0, 13.0);
        let fit = row_label_rect(&fit_band, base);
        let sx = fit.w / base.0;
        let sy = fit.h / base.1;
        assert!(
            (sx - sy).abs() < 1e-9,
            "label must not stretch: {sx} vs {sy}"
        );
        assert!((fit.h - 13.0).abs() < 1e-9);
        assert!((fit.x - 28.0).abs() < 1e-9);
    }

    #[test]
    fn animate_between_from_mid_open_preserves_rest_and_finishes_opacity() {
        with_headless_ca(|| {
            let rest = Rect::new(0.0, 0.0, 1000.0, 800.0);
            let normal = Rect::new(200.0, 100.0, 500.0, 400.0);
            let fit = Rect::new(50.0, 40.0, 250.0, 200.0);
            let mut card = Animated::new(CALayer::new(), rest, normal, (0.0, 1.0));
            let spring = Spring::new(0.0, 1.0, 0.0, SPRING_RESPONSE);
            let duration = spring.visible_duration();

            let from = card.frame(0.4);
            card.animate_between(&from, &fit, fit, 0.4, &spring, duration);

            assert_eq!(card.rest, rest, "rest frame must remain intact for close");
            assert_eq!(card.overview, fit, "overview target must switch to fit-all");
            assert!((f64::from(card.layer.opacity()) - 1.0).abs() < 1e-6);
            assert!(
                unsafe { card.layer.animationForKey(ns_string!("position")) }.is_some(),
                "position spring must animate from the mid-open frame to fit-all"
            );
            assert!(
                unsafe { card.layer.animationForKey(ns_string!("opacity")) }.is_some(),
                "opacity spring must finish from mid-open opacity to 1.0"
            );
        });
    }

    #[test]
    fn animate_close_to_does_not_corrupt_overview_target() {
        with_headless_ca(|| {
            let rest = Rect::new(0.0, 0.0, 1000.0, 800.0);
            let fit = Rect::new(50.0, 40.0, 250.0, 200.0);
            let mid = Rect::new(120.0, 70.0, 380.0, 300.0);
            let card = Animated::new(CALayer::new(), rest, fit, (0.0, 1.0));
            let spring = Spring::new(0.7, 0.0, 0.0, SPRING_RESPONSE);
            let duration = spring.visible_duration();

            card.animate_close_to(&mid, &card.rest, 0.7, &spring, duration);

            assert_eq!(
                card.overview, fit,
                "closing from mid-zoom must keep settled overview intact for reopen"
            );
            assert!((f64::from(card.layer.opacity()) - 0.0).abs() < 1e-6);
        });
    }

    #[test]
    fn row_label_built_in_short_fit_all_band_preserves_natural_height() {
        with_headless_ca(|| {
            let fit_band = Rect::new(24.0, 30.0, 1500.0, 11.7);
            let label = row_label(0, &fit_band, 2.0);
            let natural_h = LABEL_FONT_SIZE * 1.3;
            assert!(
                (label.base.1 - natural_h).abs() < 1e-9,
                "label bounds height must stay at natural line height {natural_h}, got {}",
                label.base.1
            );
            assert!((label.overview.h - fit_band.h).abs() < 1e-9);
            // Scaling back up into a Normal band returns cleanly to 1:1.
            let normal_band = Rect::new(450.0, 48.0, 700.0, 26.0);
            let normal = row_label_rect(&normal_band, label.base);
            assert!((normal.h - natural_h).abs() < 1e-9);
        });
    }
}

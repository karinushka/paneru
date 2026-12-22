use arc_swap::ArcSwap;
use core::ptr::NonNull;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSEvent, NSEventType, NSTouch, NSTouchPhase};
use objc2_core_foundation::{
    CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};
use objc2_foundation::NSSet;
use scopeguard::ScopeGuard;
use std::ffi::c_void;
use std::marker::PhantomPinned;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use stdext::function_name;
use tracing::{error, info, warn};

use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::config::swipe::focus_direction;
use crate::errors::{Error, Result};
use crate::events::{Event, EventSender, MouseButton};
use crate::platform::Modifiers;

fn mouse_button(event_type: CGEventType) -> MouseButton {
    if matches!(
        event_type,
        CGEventType::RightMouseDown | CGEventType::RightMouseUp | CGEventType::RightMouseDragged
    ) {
        MouseButton::Right
    } else {
        MouseButton::Left
    }
}

const NX_DEVICEFNKEYMASK: u64 = 0x0080_0100;

/// The currently active set of passthrough keybindings, shared lock-free with
/// the `CGEvent` tap callback thread via `ArcSwap`.
static FOCUSED_PASSTHROUGH: LazyLock<ArcSwap<Vec<(u8, Modifiers)>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

/// Replace the passthrough keybinding set that the event tap checks on every
/// key-down. Called from the ECS thread on focus change and config reload.
pub fn set_focused_passthrough(keys: Vec<(u8, Modifiers)>) {
    if **FOCUSED_PASSTHROUGH.load() == keys {
        return;
    }
    FOCUSED_PASSTHROUGH.store(Arc::new(keys));
}

/// When the keys a client holds are let through till, as milliseconds since
/// [`HOLD_EPOCH`]; 0 when none are held.
static KEYS_HELD_UNTIL: AtomicU64 = AtomicU64::new(0);
static HOLD_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Let bound key presses and modifier scrolls through for `span` from now, or
/// no longer with zero:
/// [`wire::Request::HoldKeys`](crate::types::wire::Request::HoldKeys).
pub fn hold_keys(span: Duration) {
    let now = HOLD_EPOCH.elapsed().as_millis();
    let until = if span.is_zero() {
        0
    } else {
        u64::try_from(now + span.as_millis()).unwrap_or(u64::MAX)
    };
    let was = KEYS_HELD_UNTIL.swap(until, Ordering::Relaxed);
    let was_held = was != 0 && u128::from(was) > now;
    let is_held = until != 0 && u128::from(until) > now;
    if was_held != is_held {
        info!("keys {}", if is_held { "held" } else { "released" });
    }
}

/// Whether a client holds the keys now.
fn keys_held() -> bool {
    let until = KEYS_HELD_UNTIL.load(Ordering::Relaxed);
    if until == 0 {
        return false;
    }
    if u128::from(until) > HOLD_EPOCH.elapsed().as_millis() {
        return true;
    }
    let _ = KEYS_HELD_UNTIL.compare_exchange(until, 0, Ordering::Relaxed, Ordering::Relaxed);
    false
}

/// Escape's key code.
const ESCAPE: i64 = 53;

/// The left button as the tap has seen it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LeftButton {
    #[default]
    Up,
    Down,
    /// Down, with the drag it held called off by Escape: the window server
    /// sees the pointer move without it till the button comes up, and its
    /// drag ends then.
    Cancelled,
}

/// What the tap does with an event, for a drag Escape calls off.
#[derive(Debug, PartialEq, Eq)]
enum DragInput {
    /// Handled as ever.
    Pass,
    /// Escape during a drag: swallowed, and the drag called off.
    Cancel,
    /// Escape again before the button comes up, or repeating: swallowed.
    Swallow,
    /// A drag after a cancel: the pointer only moves, and the window stays.
    Move,
    /// The release after a cancel: it ends the window server's drag, which
    /// only the hand's own release does, but drops nothing here.
    Release,
}

/// Follows the left button through `event_type`, and says what becomes of
/// the event. `keycode` and `modifiers` are a key press's, and `dragging`
/// whether a window is being dragged.
fn drag_input(
    button: &mut LeftButton,
    event_type: CGEventType,
    keycode: i64,
    modifiers: Modifiers,
    dragging: bool,
) -> DragInput {
    let plain_escape = keycode == ESCAPE && modifiers.is_empty();
    match (event_type, *button) {
        (CGEventType::LeftMouseDown, _) => {
            *button = LeftButton::Down;
            DragInput::Pass
        }
        (CGEventType::LeftMouseUp, was) => {
            *button = LeftButton::Up;
            if was == LeftButton::Cancelled {
                DragInput::Release
            } else {
                DragInput::Pass
            }
        }
        (CGEventType::LeftMouseDragged, LeftButton::Cancelled) => DragInput::Move,
        // The pointer moving without the button: its release was lost.
        (CGEventType::MouseMoved, _) => {
            *button = LeftButton::Up;
            DragInput::Pass
        }
        (CGEventType::KeyDown, LeftButton::Down) if plain_escape && dragging => {
            *button = LeftButton::Cancelled;
            DragInput::Cancel
        }
        (CGEventType::KeyDown, LeftButton::Cancelled) if plain_escape => DragInput::Swallow,
        _ => DragInput::Pass,
    }
}

/// How long to suppress scroll wheel events after a swipe gesture,
/// covering macOS momentum scroll that continues after finger lift.
const VERTICAL_GESTURE_SCROLL_SUPPRESS: Duration = Duration::from_millis(1200);

/// Hard upper bound for carrying an already-active momentum coast past
/// `VERTICAL_GESTURE_SCROLL_SUPPRESS` in case macOS never sends `End`.
const GESTURE_MOMENTUM_MAX_SUPPRESS: Duration = Duration::from_millis(2500);

/// Fingers of a 4-finger touch land a few tens of milliseconds apart, so a
/// touch passes through three fingers first. Strip and row swipes from this
/// long after a finger landed are held back, and dropped if the overview
/// claims the touch.
const LANDING_GRACE_SECS: f64 = 0.08;

/// `kCGScrollPhaseBegan`: the first event of a trackpad scroll.
const SCROLL_PHASE_BEGAN: i64 = 1;

/// `kCGMomentumScrollPhaseEnd`: the final event of a macOS momentum coast.
const MOMENTUM_PHASE_END: i64 = 3;

/// Whether a `ScrollWheel` event belongs to a recent swipe gesture (or its
/// continuing momentum tail) and should be dropped.
fn should_suppress_swipe_scroll(
    last_swipe_time: Option<Instant>,
    suppressing_momentum: &mut bool,
    scroll_phase: i64,
    momentum: i64,
    now: Instant,
) -> bool {
    let elapsed = last_swipe_time.map(|t| now.saturating_duration_since(t));
    if elapsed.is_some_and(|e| e < VERTICAL_GESTURE_SCROLL_SUPPRESS) {
        *suppressing_momentum = momentum != 0 && momentum != MOMENTUM_PHASE_END;
        return true;
    }
    if *suppressing_momentum {
        let within_tail = elapsed.is_some_and(|e| e < GESTURE_MOMENTUM_MAX_SUPPRESS);
        if within_tail && scroll_phase == 0 && momentum != 0 {
            if momentum == MOMENTUM_PHASE_END {
                *suppressing_momentum = false;
            }
            return true;
        }
        // A fresh user scroll, non-momentum wheel tick, or tail cap ended it.
        *suppressing_momentum = false;
    }
    false
}

/// Limit repeated wheel inputs while the next window moves into view.
const WINDOW_SCROLL_INTERVAL: Duration = Duration::from_millis(180);

/// One finger, as a single gesture event saw it.
#[derive(Clone)]
struct Touch<I> {
    identity: I,
    x: f64,
    y: f64,
    device_width_points: f64,
    /// Whether the finger landed this event, which starts a new sample series.
    began: bool,
    /// Whether the finger lifted (or was cancelled) this event.
    ended: bool,
}

/// Whether a sample at `timestamp` is too soon after a finger landed to
/// tell a strip swipe from a higher-finger overview gesture still arriving.
fn within_landing_grace(landed: Option<f64>, timestamp: f64) -> bool {
    landed.is_some_and(|landed| (0.0..LANDING_GRACE_SECS).contains(&(timestamp - landed)))
}

/// Whether any finger in `fingers` is one of `claimed`.
fn shares_finger<I>(fingers: &[Touch<I>], claimed: &[I], same: impl Fn(&I, &I) -> bool) -> bool {
    fingers
        .iter()
        .any(|finger| claimed.iter().any(|c| same(c, &finger.identity)))
}

fn same_touch_identity(a: &Retained<AnyObject>, b: &Retained<AnyObject>) -> bool {
    // SAFETY: `NSTouch` identities conform to `NSObject` and answer `isEqual:`.
    unsafe { msg_send![&**a, isEqual: &**b] }
}

impl Touch<Retained<AnyObject>> {
    /// Samples the whole set in one pass.
    fn sample(touches: &NSSet<NSTouch>) -> Vec<Self> {
        touches
            .iter()
            .map(|touch| {
                let position = touch.normalizedPosition();
                Self {
                    identity: touch.identity(),
                    x: position.x,
                    y: position.y,
                    device_width_points: touch.deviceSize().width,
                    began: touch.phase() == NSTouchPhase::Began,
                    ended: touch
                        .phase()
                        .intersects(NSTouchPhase::Ended | NSTouchPhase::Cancelled),
                }
            })
            .collect()
    }
}

#[derive(Debug, PartialEq)]
enum SwipeMovement {
    Horizontal {
        delta: f64,
        distance_cm: Option<f64>,
    },
    Vertical(f64),
}

/// Compare consecutive touch samples. Matching identities matters because
/// `NSSet` can change iteration order between gesture events.
fn swipe_movement<I>(
    previous_touches: &[Touch<I>],
    touches: &[Touch<I>],
    same_identity: impl Fn(&I, &I) -> bool,
) -> Option<SwipeMovement> {
    if previous_touches.len() != touches.len() || previous_touches.is_empty() {
        return None;
    }

    let mut stack_buf = [(0.0_f64, 0.0_f64, 0.0_f64); 16];
    let mut heap_buf;
    let deltas: &mut [(f64, f64, f64)] = if touches.len() <= stack_buf.len() {
        &mut stack_buf[..touches.len()]
    } else {
        heap_buf = vec![(0.0, 0.0, 0.0); touches.len()];
        &mut heap_buf
    };

    let mut x_sum = 0.0;
    let mut y_sum = 0.0;
    for (slot, current) in deltas.iter_mut().zip(touches) {
        let previous = previous_touches
            .iter()
            .find(|previous| same_identity(&previous.identity, &current.identity))?;
        let dx = previous.x - current.x;
        let dy = previous.y - current.y;
        *slot = (dx, dy, current.device_width_points);
        x_sum += dx;
        y_sum += dy;
    }

    let horizontal = x_sum.abs() >= y_sum.abs();
    let moved_fingers = deltas
        .iter()
        .filter(|(x, y, _)| (if horizontal { *x } else { *y }).abs() > SWIPE_THRESHOLD)
        .count();
    if moved_fingers == 0 {
        return None;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "a gesture cannot have enough fingers to lose precision"
    )]
    let moved_fingers = moved_fingers as f64;
    if horizontal {
        Some(SwipeMovement::Horizontal {
            delta: x_sum / moved_fingers,
            distance_cm: physical_swipe_distance_cm(
                deltas
                    .iter()
                    .filter(|(x, _, _)| x.abs() > SWIPE_THRESHOLD)
                    .map(|(x, _, width)| (*x, *width)),
            ),
        })
    } else {
        Some(SwipeMovement::Vertical(y_sum / moved_fingers))
    }
}

/// Keybinds registered by the Lua runtime as `(keycode, modifiers, handler_id)`,
/// shared lock-free with the event tap. Checked before the config bindings so a
/// scripted bind can override a TOML one.
static LUA_KEYBINDS: LazyLock<ArcSwap<Vec<(u8, Modifiers, u32)>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

/// Replace the Lua keybind set that the event tap checks on every key-down.
/// Called from the main thread on script load and hot reload.
#[cfg(feature = "lua")]
pub fn set_lua_keybinds(keys: Vec<(u8, Modifiers, u32)>) {
    LUA_KEYBINDS.store(Arc::new(keys));
}

const SWIPE_THRESHOLD: f64 = 0.0005;
const GESTURE_MINIMAL_FINGERS: usize = 3;

/// Outcome of an event tap health check.
///
/// A dead tap is silent: the socket keeps answering and windows keep tiling on
/// command, so only an explicit check distinguishes it from a healthy daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapHealth {
    Healthy,
    Reenabled,
    Rebuilt,
    Failed,
}

/// `InputHandler` manages low-level input events from the macOS `CGEventTap`.
/// It intercepts keyboard and mouse events, processes gestures, and dispatches them as higher-level `Event`s.
#[allow(clippy::struct_excessive_bools, reason = "independent gesture flags")]
pub(super) struct InputHandler {
    left_button: LeftButton,
    /// Shared with the ECS `WindowDrag` resource so the tap knows when
    /// unmodified Escape should cancel an active title-bar drag.
    dragging: Arc<AtomicBool>,
    /// The `EventSender` for dispatching input events.
    events: Option<EventSender>,
    /// The application `Config` for looking up keybindings.
    config: Config,
    /// The preceding gesture event's touch positions.
    previous_touches: Vec<Touch<Retained<AnyObject>>>,
    /// Timestamp of `previous_touches`.
    last_swipe_sample_timestamp: Option<f64>,
    /// Set once the overview's finger count lands, and held until every
    /// finger is off: the whole touch sequence belongs to the overview, so
    /// fingers landing or lifting one at a time never pass through the
    /// 3-finger strip/row gestures.
    overview_tracking: bool,
    /// The overview was already told this sequence's scrub is over (fingers
    /// started lifting); the rest of the sequence is swallowed.
    overview_released: bool,
    /// The fingers that started the overview's sequence. The claim lasts
    /// while any of them is still down: macOS restarts the gesture when the
    /// finger count changes, and may then report the remaining fingers as
    /// newly began, so phases alone can't tell the sequence apart.
    overview_touches: Vec<Retained<AnyObject>>,
    /// The `CFMachPort` representing the `CGEventTap`.
    tap_port: Option<CFRetained<CFMachPort>>,
    /// Run loop source feeding `tap_port`. Retained so the tap can be torn down
    /// and rebuilt when macOS invalidates the mach port across a sleep cycle.
    run_loop_source: Option<CFRetained<CFRunLoopSource>>,
    /// Timestamp of the last swipe gesture event. Scroll wheel events
    /// are suppressed for a short window after this to prevent the OS from
    /// scrolling windows underneath (including momentum scroll after finger lift).
    last_swipe_time: Option<Instant>,
    /// Whether a macOS momentum coast started inside `VERTICAL_GESTURE_SCROLL_SUPPRESS`
    /// and should keep being dropped until `MOMENTUM_PHASE_END` or a fresh scroll.
    suppressing_momentum: bool,
    /// Whether the overview may take the current trackpad scroll stream:
    /// only one that began after the overview's touch was over. Scrolls
    /// from the overview's own fingers lifting, and their momentum, are
    /// dropped instead of scrolling the overview.
    overview_scroll_live: bool,
    /// Gesture timestamp of the last finger landing.
    finger_landed_at: Option<f64>,
    /// Strip/row swipe events from just after a finger landed, held back in
    /// case it is the overview's fingers arriving one by one; see
    /// [`LANDING_GRACE_SECS`].
    held_swipes: Vec<Event>,
    /// Whether a configured multi-finger strip/row swipe is active.
    strip_swipe_active: bool,
    last_window_scroll: Option<(Instant, Direction)>,
    invalid_device_size_warned: bool,
    // Prevents from being Unpin automatically
    _pin: PhantomPinned,
}

pub(super) type PinnedInputHandler =
    ScopeGuard<Pin<Box<InputHandler>>, Box<dyn FnOnce(Pin<Box<InputHandler>>)>>;

impl InputHandler {
    /// Creates a new `InputHandler` instance.
    ///
    /// # Arguments
    ///
    /// * `events` - An `EventSender` to send input-related events.
    /// * `config` - The `Config` object for looking up keybindings.
    ///
    /// # Returns
    ///
    /// A new `InputHandler`.
    pub(super) fn new(events: EventSender, config: Config, dragging: Arc<AtomicBool>) -> Self {
        InputHandler {
            left_button: LeftButton::default(),
            dragging,
            events: Some(events),
            config,
            previous_touches: Vec::new(),
            last_swipe_sample_timestamp: None,
            overview_tracking: false,
            overview_released: false,
            overview_touches: Vec::new(),
            tap_port: None,
            run_loop_source: None,
            last_swipe_time: None,
            suppressing_momentum: false,
            overview_scroll_live: false,
            finger_landed_at: None,
            held_swipes: Vec::new(),
            strip_swipe_active: false,
            last_window_scroll: None,
            invalid_device_size_warned: false,
            _pin: PhantomPinned,
        }
    }

    /// Starts the input handler by creating and enabling a `CGEventTap`. It also sets up a cleanup hook.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the event tap is created and started successfully, otherwise `Err(Error)`.
    pub(super) fn start(self) -> Result<PinnedInputHandler> {
        let mut pinned = Box::pin(self);
        // Safety: the handler stays pinned in its Box for the life of the
        // daemon, so the pointer handed to the tap callback stays valid.
        unsafe { pinned.as_mut().get_unchecked_mut() }.install_tap()?;

        Ok(scopeguard::guard(
            pinned,
            Box::new(|mut handler: Pin<Box<Self>>| {
                info!("Unregistering event_handler");
                // Safety: as above. Tearing the tap down does not move it.
                unsafe { handler.as_mut().get_unchecked_mut() }.uninstall_tap();
            }),
        ))
    }

    /// Creates the `CGEventTap` and wires its mach port into the main run loop.
    ///
    /// The caller must keep `self` pinned: the tap callback holds a raw pointer
    /// back to this handler and dereferences it on every event.
    fn install_tap(&mut self) -> Result<()> {
        let mouse_event_mask = (1 << CGEventType::MouseMoved.0)
            | (1 << CGEventType::LeftMouseDown.0)
            | (1 << CGEventType::LeftMouseUp.0)
            | (1 << CGEventType::LeftMouseDragged.0)
            | (1 << CGEventType::RightMouseDown.0)
            | (1 << CGEventType::RightMouseUp.0)
            | (1 << CGEventType::RightMouseDragged.0)
            | (1 << CGEventType::ScrollWheel.0)
            | (1 << NSEventType::Gesture.0)
            | (1 << CGEventType::KeyDown.0);

        let this = NonNull::from(&mut *self).as_ptr();
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::HIDEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mouse_event_mask,
                Some(Self::callback),
                this.cast(),
            )
        }
        .ok_or_else(|| {
            Error::PermissionDenied(format!("{}: Can not create EventTap.", function_name!()))
        })?;

        let (run_loop_source, main_loop) = CFMachPort::new_run_loop_source(None, Some(&port), 0)
            .zip(CFRunLoop::main())
            .ok_or_else(|| {
                Error::PermissionDenied(format!(
                    "{}: Unable to create run loop source",
                    function_name!()
                ))
            })?;
        CFRunLoop::add_source(&main_loop, Some(&run_loop_source), unsafe {
            kCFRunLoopCommonModes
        });

        self.tap_port = Some(port);
        self.run_loop_source = Some(run_loop_source);
        Ok(())
    }

    fn uninstall_tap(&mut self) {
        if let Some(run_loop_source) = self.run_loop_source.take()
            && let Some(main_loop) = CFRunLoop::main()
        {
            CFRunLoop::remove_source(&main_loop, Some(&run_loop_source), unsafe {
                kCFRunLoopCommonModes
            });
        }
        if let Some(port) = self.tap_port.take()
            && port.is_valid()
        {
            CGEvent::tap_enable(&port, false);
            CFMachPort::invalidate(&port);
        }
    }

    /// Verifies the tap still delivers events, and revives it when it does not.
    ///
    /// macOS can invalidate the tap's mach port across a sleep cycle without
    /// ever delivering `TapDisabled` to the callback. No further event then
    /// reaches the callback, so the re-arm branch there can never fire and the
    /// tap stays dead until the daemon restarts. Re-enabling an invalid port is
    /// a no-op, so that case needs a full rebuild.
    pub(super) fn ensure_tap_alive(&mut self) -> TapHealth {
        let Some(port) = self.tap_port.clone().filter(|port| port.is_valid()) else {
            return self.rebuild_tap();
        };

        if CGEvent::tap_is_enabled(&port) {
            return TapHealth::Healthy;
        }

        CGEvent::tap_enable(&port, true);
        if CGEvent::tap_is_enabled(&port) {
            warn!("event tap was disabled, re-enabled it");
            self.reset_transient_state();
            TapHealth::Reenabled
        } else {
            self.rebuild_tap()
        }
    }

    fn rebuild_tap(&mut self) -> TapHealth {
        self.reset_transient_state();
        self.uninstall_tap();
        match self.install_tap() {
            Ok(()) => {
                warn!("event tap was unusable, rebuilt it");
                TapHealth::Rebuilt
            }
            Err(err) => {
                error!("unable to rebuild event tap: {err}");
                TapHealth::Failed
            }
        }
    }

    /// Clears transient drag/gesture tracking after the event tap is disabled
    /// or rebuilt so missed up/lift events cannot wedge swipes, overview
    /// scrubbing, or drag-cancel state.
    fn reset_transient_state(&mut self) {
        self.left_button = LeftButton::Up;
        self.finger_landed_at = None;
        self.overview_scroll_live = false;
        self.suppressing_momentum = false;
        self.last_swipe_time = None;
        self.end_strip_swipe(false);
        if self.overview_tracking {
            if !self.overview_released
                && let Some(events) = &self.events
            {
                _ = events.send(Event::OverviewSwipeEnd);
            }
            self.clear_overview_tracking();
        }
    }

    /// The C-callback function for the `CGEventTap`. It dispatches to the `input_handler` method.
    /// This function is declared as `extern "C-unwind"`.
    ///
    /// # Arguments
    ///
    /// * `_` - The `CGEventTapProxy` (unused).
    /// * `event_type` - The `CGEventType` of the event.
    /// * `event_ref` - A mutable `NonNull` pointer to the `CGEvent`.
    /// * `this` - A raw pointer to the `InputHandler` instance.
    ///
    /// # Returns
    ///
    /// A raw mutable pointer to `CGEvent`. Returns `null_mut()` if the event is intercepted.
    extern "C-unwind" fn callback(
        _: CGEventTapProxy,
        event_type: CGEventType,
        mut event_ref: NonNull<CGEvent>,
        this: *mut c_void,
    ) -> *mut CGEvent {
        if let Some(this) =
            NonNull::new(this).map(|this| unsafe { this.cast::<InputHandler>().as_mut() })
        {
            let intercept = this.input_handler(event_type, unsafe { event_ref.as_ref() });
            if intercept {
                return null_mut();
            }
        } else {
            error!("Zero passed to Event Handler.");
        }
        unsafe { event_ref.as_mut() }
    }

    /// Handles various input events received from the `CGEventTap` callback. It sends corresponding `Event`s.
    ///
    /// # Arguments
    ///
    /// * `event_type` - The `CGEventType` of the event.
    /// * `event` - A reference to the `CGEvent`.
    ///
    /// # Returns
    ///
    /// `true` if the event should be intercepted (not passed further), `false` otherwise.
    fn input_handler(&mut self, event_type: CGEventType, event: &CGEvent) -> bool {
        // Re-arm before any early return can swallow it. This is the only
        // notice macOS gives that it switched the tap off, and dropping it
        // leaves paneru deaf for the rest of the process lifetime.
        if matches!(
            event_type,
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
        ) {
            warn!("Tap Disabled, re-enabling");
            self.reset_transient_state();
            if let Some(port) = &self.tap_port {
                CGEvent::tap_enable(port, true);
            }
            return false;
        }

        if self.events.is_none() {
            return false;
        }

        // Scroll wheel and trackpad gesture events never affect drag-cancel
        // tracking and either read modifiers lazily or don't use them at all.
        if event_type == CGEventType::ScrollWheel {
            return self.handle_scroll_wheel(event);
        }
        if !matches!(
            event_type,
            CGEventType::LeftMouseDown
                | CGEventType::RightMouseDown
                | CGEventType::LeftMouseUp
                | CGEventType::RightMouseUp
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::MouseMoved
                | CGEventType::KeyDown
        ) {
            return self.handle_swipe(event);
        }

        let flags = CGEvent::flags(Some(event));
        let (keycode, modifiers) = if event_type == CGEventType::KeyDown {
            (
                CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode),
                get_modifiers(flags),
            )
        } else {
            (0, get_pointer_modifiers(flags))
        };

        let dragging = self.dragging.load(Ordering::Relaxed)
            && !crate::overview::OVERVIEW_OPEN.load(Ordering::Relaxed);
        match drag_input(
            &mut self.left_button,
            event_type,
            keycode,
            modifiers,
            dragging,
        ) {
            DragInput::Pass => {}
            DragInput::Swallow => return true,
            DragInput::Cancel => {
                info!("drag called off by Escape");
                if let Some(events) = &self.events
                    && let Err(err) = events.send(Event::CancelDrag)
                {
                    error!("error sending event: {err}");
                }
                return true;
            }
            DragInput::Move => {
                // Rewrite to MouseMoved so WindowServer stops pulling the
                // window with the pointer, without forwarding MouseMoved into
                // ECS while the button is still held (which would let
                // focus-follows-mouse steal focus before release).
                CGEvent::set_type(Some(event), CGEventType::MouseMoved);
                return false;
            }
            DragInput::Release => {
                // Let the real LeftMouseUp reach WindowServer to end its drag
                // loop without forwarding a drop or synthetic MouseMoved to
                // Paneru; normal pointer movement resumes FFM afterwards.
                return false;
            }
        }

        if event_type == CGEventType::KeyDown {
            // handle_keypress can intercept the event, so it may return true.
            return self.handle_keypress(keycode, modifiers);
        }

        self.send_mouse_event(event_type, event, modifiers);
        // Do not intercept mouse events; let them fall through.
        false
    }

    fn send_mouse_event(&mut self, event_type: CGEventType, event: &CGEvent, modifiers: Modifiers) {
        let Some(events) = &self.events else {
            return;
        };
        let point = CGEvent::location(Some(event));
        let event = match event_type {
            CGEventType::LeftMouseDown | CGEventType::RightMouseDown => Event::MouseDown {
                point,
                modifiers,
                button: mouse_button(event_type),
            },
            CGEventType::LeftMouseUp | CGEventType::RightMouseUp => Event::MouseUp {
                point,
                modifiers,
                button: mouse_button(event_type),
            },
            CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => Event::MouseDragged {
                point,
                modifiers,
                button: mouse_button(event_type),
            },
            CGEventType::MouseMoved => Event::MouseMoved { point, modifiers },
            _ => unreachable!("handled above"),
        };
        if let Err(err) = events.send(event) {
            error!("error sending event: {err}");
            // The socket is dead, so no use trying to send to it.
            // Trigger cleanup destructor, unregistering the handler.
            self.events = None;
        }
    }

    /// Use the configured modifier to scroll the strip or select an adjacent window.
    fn handle_scroll_wheel(&mut self, event: &CGEvent) -> bool {
        let int = |f| CGEvent::integer_value_field(Some(event), f);
        let scroll_phase = int(CGEventField::ScrollWheelEventScrollPhase);
        let momentum = int(CGEventField::ScrollWheelEventMomentumPhase);

        // The open overview owns every scroll: it pans and scrolls its
        // strips, and nothing should reach the windows behind it.
        if crate::overview::OVERVIEW_OPEN.load(std::sync::atomic::Ordering::Relaxed) {
            if self.overview_tracking {
                // The overview's fingers are (partly) still down.
                self.overview_scroll_live = false;
                return true;
            }
            if scroll_phase == SCROLL_PHASE_BEGAN {
                self.overview_scroll_live = true;
            }
            // Wheels report neither phase and always count.
            let trackpad = scroll_phase != 0 || momentum != 0;
            if trackpad && !self.overview_scroll_live {
                return true;
            }
            if let Some(events) = &self.events {
                let field = |f| CGEvent::double_value_field(Some(event), f);
                let precise = int(CGEventField::ScrollWheelEventIsContinuous) != 0;
                // Trackpads report points; wheels report lines.
                let (dx, dy) = if precise {
                    (
                        field(CGEventField::ScrollWheelEventPointDeltaAxis2),
                        field(CGEventField::ScrollWheelEventPointDeltaAxis1),
                    )
                } else {
                    (
                        field(CGEventField::ScrollWheelEventFixedPtDeltaAxis2) * 12.0,
                        field(CGEventField::ScrollWheelEventFixedPtDeltaAxis1) * 12.0,
                    )
                };
                _ = events.send(Event::OverviewScroll {
                    point: CGEvent::location(Some(event)),
                    dx,
                    dy,
                });
            }
            return true;
        }
        // Suppress scroll events shortly after a swipe gesture to prevent
        // the OS from scrolling windows underneath, including momentum scroll events
        // that arrive after finger lift (and tails that outlive the fixed window).
        if should_suppress_swipe_scroll(
            self.last_swipe_time,
            &mut self.suppressing_momentum,
            scroll_phase,
            momentum,
            Instant::now(),
        ) {
            return true;
        }

        // A client holding the keys also owns the modifier's wheel.
        if keys_held() {
            return false;
        }
        let flags = CGEvent::flags(Some(event));
        let modifiers = get_pointer_modifiers(flags);

        let target_modifier = self.config.swipe_scroll_modifier();
        let vertical_mod = self.config.swipe_scroll_vertical_modifier();

        // Check the combined modifier (base + vertical) first, then fall back to
        // base-only. matches() rejects extra modifier groups, so cmd+shift held
        // would fail a cmd-only check. We need to accept both.
        let base_match = target_modifier.matches(modifiers);
        let combined_match =
            vertical_mod.is_some_and(|vm| (target_modifier | vm).matches(modifiers));
        if !combined_match && !base_match {
            return false;
        }

        if let Some(events) = &self.events {
            let h_delta = CGEvent::double_value_field(
                Some(event),
                CGEventField::ScrollWheelEventFixedPtDeltaAxis2,
            );
            let v_delta = CGEvent::double_value_field(
                Some(event),
                CGEventField::ScrollWheelEventFixedPtDeltaAxis1,
            );

            // Vertical workspace switching when vertical modifier is also held.
            // Don't set last_vertical_gesture here: the suppress timer is for
            // trackpad momentum scroll, not discrete wheel ticks.
            if combined_match && v_delta.abs() > 0.001 {
                _ = events.send(Event::VerticalScrollTick { delta: v_delta });
                return true;
            }

            // Normalize macOS scroll deltas into Paneru's horizontal gesture sign
            // convention (positive = fingers left / forward) so modifier+scroll
            // matches multi-finger swipes under the shared `direction` setting.
            let continuous = int(CGEventField::ScrollWheelEventIsContinuous) != 0;
            let inverted = !continuous
                || h_delta.abs() <= 0.001
                || objc2::rc::autoreleasepool(|_| {
                    NSEvent::eventWithCGEvent(event)
                        .is_none_or(|ns_event| ns_event.isDirectionInvertedFromDevice())
                });
            let delta = horizontal_scroll_delta(h_delta, v_delta, continuous, inverted);

            if delta.abs() > 0.001 {
                if self.config.swipe_scroll_window_step() {
                    let direction = scroll_step_direction(&self.config, delta);
                    if accept_window_scroll(
                        &mut self.last_window_scroll,
                        &direction,
                        momentum != 0,
                        Instant::now(),
                    ) {
                        _ = events.send(Event::Command {
                            command: Command::Window(Operation::Focus(direction)),
                        });
                    }
                } else {
                    _ = events.send(Event::Scroll { delta });
                }
                return true; // Intercept: don't let the window scroll
            }
        }
        false
    }

    /// Sends a strip/row swipe, or holds it back while a finger has only
    /// just landed and an overview gesture with more fingers may still be
    /// arriving (see [`LANDING_GRACE_SECS`]).
    fn send_swipe(&mut self, event: Event, configured_fingers: usize, timestamp: f64) {
        // Arm scroll suppression even while holding swipes in the landing
        // grace: macOS synthesizes horizontal `ScrollWheel` events alongside
        // 3-finger motion immediately, and leaving `last_swipe_time` unset
        // during the 80 ms grace lets a full swipe leak to the browser.
        self.last_swipe_time = Some(Instant::now());
        let may_escalate_to_overview = self
            .config
            .overview_gesture_fingers()
            .is_some_and(|overview| overview > configured_fingers);
        if may_escalate_to_overview && within_landing_grace(self.finger_landed_at, timestamp) {
            self.held_swipes.push(event);
            return;
        }
        self.flush_held_swipes();
        if let Some(events) = &self.events {
            _ = events.send(event);
        }
    }

    fn flush_held_swipes(&mut self) {
        let held = std::mem::take(&mut self.held_swipes);
        if held.is_empty() {
            return;
        }
        if let Some(events) = &self.events {
            for event in held {
                _ = events.send(event);
            }
            self.last_swipe_time = Some(Instant::now());
        }
    }

    fn clear_overview_tracking(&mut self) {
        self.overview_tracking = false;
        self.overview_released = false;
        self.overview_touches.clear();
        self.previous_touches.clear();
        self.last_swipe_sample_timestamp = None;
    }

    /// A gesture sample while the touch sequence belongs to the overview.
    /// Returns `ControlFlow::Break(intercept)` when the overview claims the
    /// event, or `ControlFlow::Continue(fingers)` when a new touch sequence
    /// began and the caller should handle `fingers` as usual.
    fn overview_sample(
        &mut self,
        fingers: Vec<Touch<Retained<AnyObject>>>,
        overview_fingers: Option<usize>,
        timestamp: f64,
    ) -> ControlFlow<bool, Vec<Touch<Retained<AnyObject>>>> {
        if fingers.is_empty() {
            // AppKit interleaves empty touch sets; they don't mean a lift.
            return ControlFlow::Break(true);
        }
        // Every finger lifted: end the scrub if still active and release
        // tracking immediately so subsequent mouse-wheel / 2-finger scrolling
        // in the open overview is never swallowed.
        if fingers.iter().all(|finger| finger.ended) {
            if !self.overview_released
                && let Some(events) = &self.events
            {
                _ = events.send(Event::OverviewSwipeEnd);
            }
            self.clear_overview_tracking();
            return ControlFlow::Break(true);
        }
        if self.overview_released {
            // Swallowed while any finger of the overview's sequence is down.
            // Only fingers that are all new start a new sequence.
            if !shares_finger(&fingers, &self.overview_touches, same_touch_identity) {
                self.clear_overview_tracking();
                return ControlFlow::Continue(fingers);
            }
            return ControlFlow::Break(true);
        }
        // Any finger ended, or count changed: end the scrub immediately while
        // still claiming remaining fingers of this sequence until they lift.
        if fingers.iter().any(|finger| finger.ended) || overview_fingers != Some(fingers.len()) {
            self.overview_released = true;
            self.previous_touches.clear();
            self.last_swipe_sample_timestamp = None;
            if let Some(events) = &self.events {
                _ = events.send(Event::OverviewSwipeEnd);
            }
            return ControlFlow::Break(true);
        }
        let movement = swipe_movement(&self.previous_touches, &fingers, same_touch_identity);
        let elapsed_secs = self
            .last_swipe_sample_timestamp
            .replace(timestamp)
            .map_or(0.0, |previous| (timestamp - previous).max(0.0));
        self.previous_touches = fingers;
        // Only the vertical component drives the overview. Touch positions
        // are Y-up and the delta is previous - current, so up is negative.
        if let (Some(SwipeMovement::Vertical(delta)), Some(events)) = (movement, &self.events) {
            _ = events.send(Event::OverviewSwipe {
                delta: -delta,
                elapsed_secs,
            });
        }
        ControlFlow::Break(true)
    }

    /// Ends an active multi-finger strip/row swipe and emits `Event::TouchpadUp`
    /// once so release does not depend on macOS delivering `NS_EVENT_PHASE_ENDED`
    /// (which `AppKit` omits when native gestures for that finger count are off).
    fn end_strip_swipe(&mut self, flush_held: bool) {
        self.previous_touches.clear();
        self.invalid_device_size_warned = false;
        self.last_swipe_sample_timestamp = None;
        if flush_held {
            self.flush_held_swipes();
        } else {
            self.held_swipes.clear();
        }
        if self.strip_swipe_active {
            self.strip_swipe_active = false;
            if let Some(events) = &self.events {
                _ = events.send(Event::TouchpadUp);
            }
        }
    }

    fn handle_swipe_phase_ended(&mut self) {
        // A quick flick shorter than the grace still counts when not owned by
        // the overview; `end_strip_swipe` only emits `TouchpadUp` when a strip
        // swipe was actually active.
        self.end_strip_swipe(!self.overview_tracking);
        // macOS also ends the gesture when the finger count changes (one finger
        // lifts), with the rest still down. End the overview's scrub but keep
        // claiming the sequence: only a finger landing again (see
        // `overview_sample`) starts a new one, otherwise the remaining fingers
        // would drive the strip gestures.
        if self.overview_tracking && !self.overview_released {
            self.overview_released = true;
            if let Some(events) = &self.events {
                _ = events.send(Event::OverviewSwipeEnd);
            }
        }
    }

    fn handle_swipe_touches(
        &mut self,
        configured_fingers: Option<usize>,
        overview_fingers: Option<usize>,
        mut fingers: Vec<Touch<Retained<AnyObject>>>,
        timestamp: f64,
    ) -> bool {
        if self.overview_tracking {
            let has_fingers = !fingers.is_empty();
            match self.overview_sample(fingers, overview_fingers, timestamp) {
                ControlFlow::Break(intercept) => {
                    if intercept && has_fingers {
                        self.last_swipe_time = Some(Instant::now());
                    }
                    return intercept;
                }
                ControlFlow::Continue(rest) => fingers = rest,
            }
        }
        let overview =
            overview_fingers == Some(fingers.len()) && !fingers.iter().any(|finger| finger.ended);
        if overview {
            // Swipes from the first fingers to land were the overview's:
            // drop held swipes and pair any premature `TouchpadDown` with a
            // release so `Scrolling.is_user_swiping` is never left stuck true.
            self.end_strip_swipe(false);
            // The overview's fingers just landed: claim the sequence and
            // let the ECS build the overview now, while nothing moves
            // yet, so the first movement doesn't wait on captures.
            self.overview_tracking = true;
            self.overview_released = false;
            self.overview_touches = fingers.iter().map(|f| f.identity.clone()).collect();
            self.previous_touches = fingers;
            self.last_swipe_sample_timestamp = Some(timestamp);
            self.last_swipe_time = Some(Instant::now());
            self.overview_scroll_live = false;
            if let Some(events) = &self.events {
                _ = events.send(Event::OverviewTouchDown);
            }
            return true;
        }
        if !gesture_should_intercept(configured_fingers, fingers.len()) {
            // AppKit interleaves phase events with an empty touch set
            // between usable samples. They do not mean the fingers lifted;
            // swallow them while a swipe is active so macOS does not see
            // stray gesture phases mid-swipe.
            if should_intercept_empty_gesture(fingers.len(), self.previous_touches.len()) {
                return true;
            }
            if should_reset_swipe_samples(fingers.len(), self.previous_touches.len()) {
                self.end_strip_swipe(true);
            }
            return false;
        }
        // Arm scroll suppression immediately on configured multi-finger
        // contact (including `TouchpadDown`, lift, and sub-threshold frames)
        // so macOS-synthesized `ScrollWheel` events cannot sneak through
        // before the first dispatched swipe sample.
        self.last_swipe_time = Some(Instant::now());
        // As soon as any finger lifts, fewer than `configured_fingers` remain
        // down. Release immediately rather than waiting for `NS_EVENT_PHASE_ENDED`,
        // which AppKit often omits when macOS's own gesture for this finger count
        // is disabled.
        if fingers.iter().any(|finger| finger.ended) {
            self.end_strip_swipe(true);
            return true;
        }
        if fingers.iter().any(|finger| finger.began) {
            self.finger_landed_at = Some(timestamp);
            self.invalid_device_size_warned = false;
            // A fresh gesture: nothing carries over from the last one.
            self.previous_touches.clear();
            self.last_swipe_sample_timestamp = None;
            if let Some(events) = &self.events {
                _ = events.send(Event::TouchpadDown);
            }
        }
        self.strip_swipe_active = true;

        let movement = swipe_movement(&self.previous_touches, &fingers, same_touch_identity);
        let elapsed_secs = self
            .last_swipe_sample_timestamp
            .replace(timestamp)
            .map(|previous| (timestamp - previous).max(0.0));
        self.previous_touches = fingers;
        let Some(configured_fingers) = configured_fingers else {
            return false;
        };
        self.dispatch_swipe_movement(movement, configured_fingers, elapsed_secs, timestamp);

        // If we have 3 or more fingers on the trackpad, we intercept the event
        // to prevent it from being interpreted as a scroll by the OS.
        true
    }

    /// Handles swipe gesture events. Routes to horizontal `Swipe` or vertical
    /// `VerticalSwipe` based on axis dominance. Returns true to intercept the event.
    fn handle_swipe(&mut self, event: &CGEvent) -> bool {
        const NS_EVENT_PHASE_ENDED: usize = 1 << 3; // 8
        const NS_EVENT_PHASE_CANCELLED: usize = 1 << 4; // 16

        let (configured_fingers, overview_fingers) =
            self.config.gesture_finger_counts(GESTURE_MINIMAL_FINGERS);
        if configured_fingers.is_none() && overview_fingers.is_none() {
            // No valid gesture is configured, so leave native macOS gestures alone.
            return false;
        }

        objc2::rc::autoreleasepool(|_| {
            let Some(ns_event) = NSEvent::eventWithCGEvent(event) else {
                error!("{}: Unable to convert CGEvent to NSEvent", function_name!());
                return false;
            };
            if ns_event.r#type() != NSEventType::Gesture {
                return false;
            }

            // Fingers lifted off touchpad.
            let phase = ns_event.phase();
            if phase.0 & NS_EVENT_PHASE_CANCELLED != 0 || phase.0 & NS_EVENT_PHASE_ENDED != 0 {
                self.handle_swipe_phase_ended();
                return false;
            }

            let touches = ns_event.allTouches();
            let count = touches.count();
            if !self.overview_tracking
                && self.previous_touches.is_empty()
                && !self.strip_swipe_active
                && self.held_swipes.is_empty()
                && overview_fingers != Some(count)
                && !gesture_should_intercept(configured_fingers, count)
            {
                return false;
            }

            let timestamp = ns_event.timestamp();
            let fingers = Touch::sample(&touches);
            self.handle_swipe_touches(configured_fingers, overview_fingers, fingers, timestamp)
        })
    }

    fn dispatch_swipe_movement(
        &mut self,
        movement: Option<SwipeMovement>,
        configured_fingers: usize,
        elapsed_secs: Option<f64>,
        timestamp: f64,
    ) {
        match movement {
            Some(SwipeMovement::Horizontal { delta, distance_cm }) => {
                if distance_cm.is_none() && !self.invalid_device_size_warned {
                    warn!("trackpad did not provide a valid device size for paging");
                    self.invalid_device_size_warned = true;
                }
                self.send_swipe(
                    Event::Swipe {
                        delta,
                        fingers: configured_fingers,
                        distance_cm: distance_cm.unwrap_or(0.0),
                        elapsed_secs,
                    },
                    configured_fingers,
                    timestamp,
                );
            }
            Some(SwipeMovement::Vertical(delta)) => {
                if self.config.swipe_vertical() {
                    self.send_swipe(
                        Event::VerticalSwipe {
                            delta,
                            fingers: configured_fingers,
                        },
                        configured_fingers,
                        timestamp,
                    );
                } else {
                    // Vertical swipes are disabled, but still swallow the
                    // gesture so the OS does not scroll the window under it.
                    self.last_swipe_time = Some(Instant::now());
                }
            }
            None => (),
        }
    }

    /// Handles key press events. It checks active modifiers and attempts to find a matching keybinding in the configuration.
    /// If a binding is found, it sends a `Command` event and intercepts the key press.
    ///
    /// # Arguments
    ///
    /// * `keycode` - The key code of the pressed key.
    /// * `mask` - The active keybinding `Modifiers`.
    ///
    /// # Returns
    ///
    /// `true` if the key press was handled and should be intercepted, `false` otherwise.
    fn handle_keypress(&self, keycode: i64, mask: Modifiers) -> bool {
        let Some(events) = &self.events else {
            return false;
        };

        // On a native fullscreen space, keybindings are still intercepted so
        // that paneru can actively switch back to the previous workspace.
        // Non-paneru keys pass through naturally (find_keybind returns None).

        let keycode: Option<u8> = keycode.try_into().ok();
        if mask.is_empty()
            && crate::overview::OVERVIEW_ACCEPTS_KEYS.load(std::sync::atomic::Ordering::Relaxed)
            && let Some(event) = keycode.and_then(|c| Event::from_overview_keycode(u16::from(c)))
        {
            return events
                .send(event)
                .inspect_err(|err| error!("Error sending overview key event: {err}"))
                .is_ok();
        }

        if keys_held() {
            return false;
        }

        keycode
            .and_then(|keycode| {
                let passthrough = FOCUSED_PASSTHROUGH.load();
                if passthrough
                    .iter()
                    .any(|(c, m)| *c == keycode && m.matches(mask))
                {
                    return None;
                }
                // Lua-registered binds take precedence over the TOML config.
                let lua_binds = LUA_KEYBINDS.load();
                if let Some((_, _, id)) = lua_binds
                    .iter()
                    .find(|(c, m, _)| *c == keycode && m.matches(mask))
                {
                    return Some(Command::Lua(*id));
                }
                self.config.find_keybind(keycode, mask)
            })
            .and_then(|command| {
                events
                    .send(Event::Command { command })
                    .inspect_err(|err| error!("Error sending command: {err}"))
                    .ok()
            })
            .is_some()
    }
}

fn gesture_should_intercept(configured_fingers: Option<usize>, actual_fingers: usize) -> bool {
    configured_fingers.is_some_and(|configured| {
        configured >= GESTURE_MINIMAL_FINGERS && configured == actual_fingers
    })
}

fn should_reset_swipe_samples(actual_fingers: usize, previous_fingers: usize) -> bool {
    actual_fingers != 0 && actual_fingers != previous_fingers
}

fn should_intercept_empty_gesture(actual_fingers: usize, previous_fingers: usize) -> bool {
    actual_fingers == 0 && previous_fingers > 0
}

// Pointer and scroll events can carry non-modifier flags (such as
// MaskNonCoalesced or CapsLock), remote mouse tools may send group flags
// without left or right bits, and pointer/scroll events never suffer from the
// KeyDown arrow-key MaskSecondaryFn quirk.
pub(crate) fn get_pointer_modifiers(eventflags: CGEventFlags) -> Modifiers {
    const GROUP_FLAGS: [(Modifiers, u64); 4] = [
        (Modifiers::ALT, CGEventFlags::MaskAlternate.0),
        (Modifiers::SHIFT, CGEventFlags::MaskShift.0),
        (Modifiers::CMD, CGEventFlags::MaskCommand.0),
        (Modifiers::CTRL, CGEventFlags::MaskControl.0),
    ];

    let mut modifiers =
        GROUP_FLAGS
            .iter()
            .fold(get_modifiers(eventflags), |modifiers, (group, flag)| {
                if !modifiers.intersects(*group) && eventflags.0 & flag != 0 {
                    modifiers | *group
                } else {
                    modifiers
                }
            });
    if eventflags.0 & CGEventFlags::MaskSecondaryFn.0 != 0 {
        modifiers |= Modifiers::FN;
    }
    modifiers
}

/// Returns the currently held pointer modifier keys from the combined HID session state.
pub(crate) fn current_pointer_modifiers() -> Modifiers {
    get_pointer_modifiers(CGEventSource::flags_state(
        CGEventSourceStateID::CombinedSessionState,
    ))
}

fn get_modifiers(eventflags: CGEventFlags) -> Modifiers {
    const MODIFIER_MASKS: [(Modifiers, u64); 8] = [
        (Modifiers::LALT, 0x0000_0020),
        (Modifiers::RALT, 0x0000_0040),
        (Modifiers::LSHIFT, 0x0000_0002),
        (Modifiers::RSHIFT, 0x0000_0004),
        (Modifiers::LCMD, 0x0000_0008),
        (Modifiers::RCMD, 0x0000_0010),
        (Modifiers::LCTRL, 0x0000_0001),
        (Modifiers::RCTRL, 0x0000_2000),
    ];

    // Fn key should be checked for separately, because pressing
    // some keys (i.e. leftarrow) seems to inadvertently toggling it.
    if eventflags.0 == NX_DEVICEFNKEYMASK {
        tracing::debug!("event flags {:#x}", eventflags.0);
        return Modifiers::FN;
    }

    MODIFIER_MASKS
        .iter()
        .fold(Modifiers::empty(), |modifiers, (modifier, mask)| {
            if eventflags.0 & mask != 0 {
                modifiers | *modifier
            } else {
                modifiers
            }
        })
}

/// Converts macOS `CGEvent` scroll-wheel deltas into Paneru's horizontal
/// gesture sign convention (matching [`swipe_movement`]: positive = fingers
/// moving left / advancing forward through the strip, negative = right).
///
/// For continuous trackpad horizontal scrolls, macOS already applies its system
/// "Natural scrolling" inversion (`isDirectionInvertedFromDevice`). Undoing
/// that inversion recovers physical finger direction so two-finger
/// modifier-scroll and multi-finger `NSTouch` swipes always agree under
/// Paneru's single `direction = "Natural" | "Reversed"` setting.
/// For discrete wheels and vertical-wheel fallback, macOS reports negative
/// deltas for forward motion (right / down), so negating aligns them too.
fn horizontal_scroll_delta(h_delta: f64, v_delta: f64, continuous: bool, inverted: bool) -> f64 {
    if h_delta.abs() > 0.001 {
        if continuous && !inverted {
            h_delta
        } else {
            -h_delta
        }
    } else if v_delta.abs() > 0.001 {
        -v_delta
    } else {
        0.0
    }
}

fn scroll_step_direction(config: &Config, delta: f64) -> Direction {
    focus_direction(config.swipe_gesture_direction(), delta)
}

fn physical_swipe_distance_cm(deltas: impl IntoIterator<Item = (f64, f64)>) -> Option<f64> {
    let (total, count) = deltas.into_iter().try_fold(
        (0.0, 0_u32),
        |(total, count), (normalized_delta, width_points)| {
            (normalized_delta.is_finite() && width_points.is_finite() && width_points > 0.0)
                .then_some((
                    total + normalized_delta * width_points * 2.54 / 72.0,
                    count + 1,
                ))
        },
    )?;
    (count > 0).then_some(total / f64::from(count))
}

fn accept_window_scroll(
    last: &mut Option<(Instant, Direction)>,
    direction: &Direction,
    momentum: bool,
    now: Instant,
) -> bool {
    if momentum
        || last.as_ref().is_some_and(|(time, previous)| {
            previous == direction && now.duration_since(*time) < WINDOW_SCROLL_INTERVAL
        })
    {
        return false;
    }
    *last = Some((now, direction.clone()));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_calls_off_a_drag_till_the_button_comes_up() {
        let mut button = LeftButton::Up;
        let mut step = |event_type, keycode, dragging| {
            drag_input(
                &mut button,
                event_type,
                keycode,
                Modifiers::empty(),
                dragging,
            )
        };
        // Escape with no drag, or only a press, is the app's.
        assert_eq!(step(CGEventType::KeyDown, ESCAPE, true), DragInput::Pass);
        assert_eq!(step(CGEventType::LeftMouseDown, 0, false), DragInput::Pass);
        assert_eq!(step(CGEventType::KeyDown, ESCAPE, false), DragInput::Pass);
        assert_eq!(
            step(CGEventType::LeftMouseDragged, 0, true),
            DragInput::Pass
        );
        // Another key during the drag is too.
        assert_eq!(step(CGEventType::KeyDown, 0, true), DragInput::Pass);
        assert_eq!(step(CGEventType::KeyDown, ESCAPE, true), DragInput::Cancel);
        assert_eq!(
            step(CGEventType::KeyDown, ESCAPE, false),
            DragInput::Swallow
        );
        assert_eq!(
            step(CGEventType::LeftMouseDragged, 0, false),
            DragInput::Move
        );
        assert_eq!(step(CGEventType::LeftMouseUp, 0, false), DragInput::Release);
        // After the release, all is as ever.
        assert_eq!(
            step(CGEventType::LeftMouseDragged, 0, false),
            DragInput::Pass
        );
        assert_eq!(step(CGEventType::KeyDown, ESCAPE, true), DragInput::Pass);
        // A drop's release, then Escape before the drag's end is shared.
        assert_eq!(step(CGEventType::LeftMouseDown, 0, true), DragInput::Pass);
        assert_eq!(step(CGEventType::LeftMouseUp, 0, true), DragInput::Pass);
        assert_eq!(step(CGEventType::KeyDown, ESCAPE, true), DragInput::Pass);
    }

    #[test]
    fn modified_escape_passes_through_during_drag() {
        let mut button = LeftButton::Down;
        for modifiers in [
            Modifiers::LCMD | Modifiers::LALT,
            Modifiers::LCMD,
            Modifiers::LCTRL,
            Modifiers::LSHIFT,
        ] {
            assert_eq!(
                drag_input(&mut button, CGEventType::KeyDown, ESCAPE, modifiers, true),
                DragInput::Pass,
                "modified Escape ({modifiers:?}) must not cancel a drag"
            );
            assert_eq!(button, LeftButton::Down);
        }

        // Plain Escape still cancels, and modified Escape afterwards is not swallowed.
        assert_eq!(
            drag_input(
                &mut button,
                CGEventType::KeyDown,
                ESCAPE,
                Modifiers::empty(),
                true
            ),
            DragInput::Cancel
        );
        assert_eq!(
            drag_input(
                &mut button,
                CGEventType::KeyDown,
                ESCAPE,
                Modifiers::LCMD | Modifiers::LALT,
                false
            ),
            DragInput::Pass
        );
    }

    #[test]
    fn a_lost_release_after_escape_ends_the_cancel() {
        let mut button = LeftButton::Down;
        assert_eq!(
            drag_input(
                &mut button,
                CGEventType::KeyDown,
                ESCAPE,
                Modifiers::empty(),
                true
            ),
            DragInput::Cancel
        );
        assert_eq!(
            drag_input(
                &mut button,
                CGEventType::MouseMoved,
                0,
                Modifiers::empty(),
                true
            ),
            DragInput::Pass
        );
        assert_eq!(button, LeftButton::Up);
        assert_eq!(
            drag_input(
                &mut button,
                CGEventType::LeftMouseDragged,
                0,
                Modifiers::empty(),
                true
            ),
            DragInput::Pass
        );
    }

    fn three_fingers(x: f64) -> Vec<Touch<usize>> {
        (0..3)
            .map(|identity| Touch {
                identity,
                x,
                y: 0.0,
                device_width_points: 144.0,
                began: false,
                ended: false,
            })
            .collect()
    }

    #[test]
    fn swipes_wait_out_the_landing_grace() {
        assert!(within_landing_grace(Some(10.0), 10.03));
        assert!(!within_landing_grace(Some(10.0), 10.0 + LANDING_GRACE_SECS));
        assert!(!within_landing_grace(None, 10.0));
    }

    #[test]
    fn overview_claim_lasts_while_any_of_its_fingers_is_down() {
        let claimed = [0, 1, 2, 3];
        let same = |a: &usize, b: &usize| a == b;
        // One finger lifted: the three left are still the overview's, even
        // if macOS restarts the gesture and reports them as began.
        let mut rest = three_fingers(0.0);
        for f in &mut rest {
            f.began = true;
        }
        assert!(shares_finger(&rest, &claimed, same));
        // A single original finger left among new ones still holds it.
        let mut mixed = three_fingers(0.0);
        mixed[0].identity = 10;
        mixed[1].identity = 11;
        assert!(shares_finger(&mixed, &claimed, same));
        // All new fingers: a new sequence.
        let fresh: Vec<_> = three_fingers(0.0)
            .into_iter()
            .map(|mut f| {
                f.identity += 20;
                f
            })
            .collect();
        assert!(!shares_finger(&fresh, &claimed, same));
    }

    fn movement(previous: &[Touch<usize>], current: &[Touch<usize>]) -> Option<SwipeMovement> {
        swipe_movement(previous, current, |a, b| a == b)
    }

    fn assert_horizontal(movement: Option<SwipeMovement>, expected: f64) {
        let Some(SwipeMovement::Horizontal { delta, .. }) = movement else {
            panic!("expected horizontal swipe, got {movement:?}");
        };
        assert!((delta - expected).abs() < 1e-12, "{delta} != {expected}");
    }

    #[test]
    fn horizontal_sample_reports_its_physical_distance() {
        let actual = movement(&three_fingers(0.0), &three_fingers(0.0006));
        let Some(SwipeMovement::Horizontal { delta, distance_cm }) = actual else {
            panic!("expected horizontal swipe, got {actual:?}");
        };
        assert!((delta + 0.0006).abs() < 1e-12);
        assert_eq!(distance_cm, Some(-0.003_048));
    }

    #[test]
    fn subthreshold_samples_do_not_accumulate() {
        assert_eq!(movement(&three_fingers(0.0), &three_fingers(0.0002)), None);
        assert_eq!(
            movement(&three_fingers(0.0002), &three_fingers(0.0004)),
            None
        );
        assert_eq!(
            movement(&three_fingers(0.0004), &three_fingers(0.0006)),
            None
        );
        assert_horizontal(
            movement(&three_fingers(0.0006), &three_fingers(0.0012)),
            -0.0006,
        );
    }

    #[test]
    fn subthreshold_reversal_is_ignored() {
        assert_eq!(movement(&three_fingers(0.0), &three_fingers(0.0004)), None);
        assert_eq!(
            movement(&three_fingers(0.0004), &three_fingers(0.0001)),
            None
        );
    }

    #[test]
    fn still_fingers_emit_no_motion() {
        assert_eq!(
            movement(&three_fingers(0.0004), &three_fingers(0.0004)),
            None
        );
    }

    #[test]
    fn finger_replacement_does_not_report_a_jump() {
        let mut replacement = three_fingers(0.002);
        replacement[2].identity = 3;
        assert_eq!(movement(&three_fingers(0.0004), &replacement), None);
        let mut next = three_fingers(0.0026);
        next[2].identity = 3;
        assert_horizontal(movement(&replacement, &next), -0.0006);
    }

    #[test]
    fn finger_order_changes_do_not_change_delta() {
        let mut current = three_fingers(0.0006);
        current.reverse();
        assert_horizontal(movement(&three_fingers(0.0), &current), -0.0006);
    }

    #[test]
    fn sustained_swipe_continues_when_one_finger_lags() {
        let mut next = three_fingers(0.004);
        next[2].x = 0.002;
        assert_horizontal(movement(&three_fingers(0.002), &next), -0.004 / 2.0);

        let mut later = three_fingers(0.006);
        later[2].x = 0.002;
        assert_horizontal(movement(&next, &later), -0.004 / 2.0);
    }

    #[test]
    fn one_moving_finger_can_start_a_swipe() {
        let mut one_finger_moves = three_fingers(0.0);
        one_finger_moves[0].x = 0.02;
        assert_horizontal(movement(&three_fingers(0.0), &one_finger_moves), -0.02);
    }

    #[test]
    fn one_moving_finger_sets_vertical_delta() {
        let previous = three_fingers(0.0);
        let mut current = three_fingers(0.0);
        current[0].y = 0.02;
        let actual = movement(&previous, &current);
        assert_eq!(actual, Some(SwipeMovement::Vertical(-0.02)));
    }

    #[test]
    fn fast_vertical_motion_keeps_its_existing_direction() {
        let vertical = |y| {
            (0..3)
                .map(|identity| Touch {
                    identity,
                    x: 0.0,
                    y,
                    device_width_points: 144.0,
                    began: false,
                    ended: false,
                })
                .collect::<Vec<_>>()
        };
        let actual = movement(&vertical(0.0), &vertical(0.002));
        let Some(SwipeMovement::Vertical(delta)) = actual else {
            panic!("expected vertical swipe, got {actual:?}");
        };
        assert!((delta + 0.002).abs() < 1e-12);
    }

    fn step_config(extra: &str) -> Config {
        Config::try_from(format!(
            "[options]\n[bindings]\n[swipe.scroll]\nmodifier = 'alt'\nwindow_step = true\n{extra}"
        ).as_str()).expect("valid test config")
    }

    #[test]
    fn wheel_steps_use_delta_sign_and_configured_direction() {
        for reversed in [false, true] {
            let config = step_config(if reversed {
                "[swipe.gesture]\ndirection = 'Reversed'\n"
            } else {
                ""
            });
            for delta in [0.1, 1.0, 3.0, 120.0] {
                for signed_delta in [delta, -delta] {
                    let direction = scroll_step_direction(&config, signed_delta);
                    let expected = if (signed_delta > 0.0) == reversed {
                        Direction::West
                    } else {
                        Direction::East
                    };
                    assert_eq!(direction, expected);
                }
            }
        }
    }

    #[test]
    fn horizontal_scroll_delta_matches_swipe_sign_across_macos_direction_settings() {
        // Trackpad fingers moving left:
        // - macOS Natural scrolling ON (`inverted = true`): CGEvent reports h_delta < 0.
        // - macOS Natural scrolling OFF (`inverted = false`): CGEvent reports h_delta > 0.
        // Both must normalize to positive, matching `swipe_movement` (previous.x - current.x > 0).
        assert!((horizontal_scroll_delta(-2.5, 0.0, true, true) - 2.5).abs() < f64::EPSILON);
        assert!((horizontal_scroll_delta(2.5, 0.0, true, false) - 2.5).abs() < f64::EPSILON);

        // Trackpad fingers moving right normalize to negative.
        assert!((horizontal_scroll_delta(2.5, 0.0, true, true) + 2.5).abs() < f64::EPSILON);
        assert!((horizontal_scroll_delta(-2.5, 0.0, true, false) + 2.5).abs() < f64::EPSILON);

        // Discrete mouse horizontal/vertical wheels: negative macOS delta means forward -> positive.
        assert!((horizontal_scroll_delta(-1.0, 0.0, false, false) - 1.0).abs() < f64::EPSILON);
        assert!((horizontal_scroll_delta(0.0, -1.0, false, false) - 1.0).abs() < f64::EPSILON);
        assert!((horizontal_scroll_delta(0.0, -1.0, true, true) - 1.0).abs() < f64::EPSILON);
        assert!((horizontal_scroll_delta(0.0, 1.0, false, false) + 1.0).abs() < f64::EPSILON);

        // Sub-threshold noise yields 0.0.
        assert!(horizontal_scroll_delta(0.0005, -0.0005, true, true).abs() < f64::EPSILON);
    }

    #[test]
    fn horizontal_scroll_and_swipe_step_in_the_same_direction() {
        let touch = |x| {
            [0usize, 1, 2]
                .into_iter()
                .map(|identity| Touch {
                    identity,
                    x,
                    y: 0.5,
                    device_width_points: 144.0,
                    began: false,
                    ended: false,
                })
                .collect::<Vec<_>>()
        };
        // Fingers move left: x decreases from 0.6 to 0.4.
        let Some(SwipeMovement::Horizontal {
            delta: swipe_left, ..
        }) = swipe_movement(&touch(0.6), &touch(0.4), |a, b| a == b)
        else {
            panic!("expected horizontal swipe");
        };

        for reversed in [false, true] {
            let config = step_config(if reversed {
                "[swipe.gesture]\ndirection = 'Reversed'\n"
            } else {
                ""
            });
            let swipe_dir = focus_direction(config.swipe_gesture_direction(), swipe_left);
            for (h_delta, inverted) in [(-2.0, true), (2.0, false)] {
                let scroll_delta = horizontal_scroll_delta(h_delta, 0.0, true, inverted);
                assert_eq!(
                    scroll_step_direction(&config, scroll_delta),
                    swipe_dir,
                    "reversed={reversed}, inverted={inverted}"
                );
            }
        }
    }

    #[test]
    fn physical_swipe_distance_averages_finger_travel_and_preserves_sign() {
        // 144 device points at 72 ppi is 5.08 cm wide; half its width is 2.54 cm.
        let left = [(0.5, 144.0); 3];
        assert_eq!(physical_swipe_distance_cm(left), Some(2.54));
        let right = [(-0.5, 144.0); 4];
        assert_eq!(physical_swipe_distance_cm(right), Some(-2.54));
        assert_eq!(physical_swipe_distance_cm([(0.5, 0.0)]), None);
    }

    #[test]
    fn wheel_scroll_stays_free_unless_step_mode_is_enabled() {
        assert!(!Config::default().swipe_scroll_window_step());
        let disabled = Config::try_from("[swipe.scroll]\nwindow_step = false\n").unwrap();
        assert!(!disabled.swipe_scroll_window_step());
        let enabled = Config::try_from("[swipe.scroll]\nwindow_step = true\n").unwrap();
        assert!(enabled.swipe_scroll_window_step());
    }

    #[test]
    fn wheel_steps_limit_repeats_but_allow_immediate_reversal() {
        let now = Instant::now();
        let mut last = None;
        assert!(accept_window_scroll(
            &mut last,
            &Direction::East,
            false,
            now
        ));
        assert!(!accept_window_scroll(
            &mut last,
            &Direction::East,
            false,
            now + Duration::from_millis(100)
        ));
        assert!(accept_window_scroll(
            &mut last,
            &Direction::East,
            false,
            now + WINDOW_SCROLL_INTERVAL
        ));
        assert!(accept_window_scroll(
            &mut last,
            &Direction::West,
            false,
            now + WINDOW_SCROLL_INTERVAL
        ));
    }

    #[test]
    fn wheel_momentum_does_not_select_a_window_or_delay_the_next_input() {
        let now = Instant::now();
        let mut last = None;
        assert!(!accept_window_scroll(
            &mut last,
            &Direction::East,
            true,
            now
        ));
        assert!(last.is_none());
        assert!(accept_window_scroll(
            &mut last,
            &Direction::East,
            false,
            now
        ));
        assert!(!accept_window_scroll(
            &mut last,
            &Direction::West,
            true,
            now
        ));
        assert!(accept_window_scroll(
            &mut last,
            &Direction::East,
            false,
            now + WINDOW_SCROLL_INTERVAL
        ));
    }

    #[test]
    fn wheel_steps_focus_adjacent_windows_and_stop_at_strip_edges() {
        use crate::tests::TestHarness;

        let config = step_config("");
        let mut events = vec![Event::MenuOpened { window_id: 0 }];
        events.extend(
            [120.0, 3.0, 3.0, -120.0, -3.0, -3.0].map(|delta| Event::Command {
                command: Command::Window(Operation::Focus(scroll_step_direction(&config, delta))),
            }),
        );
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        for (iteration, expected) in [0, 1, 2, 2, 1, 0, 0].into_iter().enumerate() {
            harness = harness.on_iteration(iteration, move |world, _| {
                crate::assert_focused!(world, expected);
                assert_eq!(
                    world.query::<&crate::ecs::Scrolling>().iter(world).count(),
                    0
                );
            });
        }
        harness.run(events);
    }

    const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
    const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
    const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
    const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
    const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
    const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
    const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
    const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

    #[test]
    fn no_modifiers() {
        assert_eq!(get_modifiers(CGEventFlags(0)), Modifiers::empty());
    }

    #[test]
    fn fn_modifier() {
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICEFNKEYMASK)),
            Modifiers::FN
        );
    }

    #[test]
    fn single_left_modifier() {
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICELALTKEYMASK)),
            Modifiers::LALT
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICELSHIFTKEYMASK)),
            Modifiers::LSHIFT
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICELCMDKEYMASK)),
            Modifiers::LCMD
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICELCTLKEYMASK)),
            Modifiers::LCTRL
        );
    }

    #[test]
    fn single_right_modifier() {
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICERALTKEYMASK)),
            Modifiers::RALT
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICERSHIFTKEYMASK)),
            Modifiers::RSHIFT
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICERCMDKEYMASK)),
            Modifiers::RCMD
        );
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICERCTLKEYMASK)),
            Modifiers::RCTRL
        );
    }

    #[test]
    fn both_sides_of_same_modifier() {
        let flags = NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK;
        assert_eq!(get_modifiers(CGEventFlags(flags)), Modifiers::ALT);
    }

    #[test]
    fn multiple_different_modifiers() {
        let flags = NX_DEVICELCTLKEYMASK | NX_DEVICELALTKEYMASK;
        assert_eq!(
            get_modifiers(CGEventFlags(flags)),
            Modifiers::LCTRL | Modifiers::LALT
        );
    }

    #[test]
    fn mixed_sides_across_groups() {
        let flags = NX_DEVICELCMDKEYMASK | NX_DEVICERALTKEYMASK | NX_DEVICERSHIFTKEYMASK;
        assert_eq!(
            get_modifiers(CGEventFlags(flags)),
            Modifiers::LCMD | Modifiers::RALT | Modifiers::RSHIFT
        );
    }

    #[test]
    fn device_independent_flags_ignored() {
        let generic_alt: u64 = 0x0008_0000;
        assert_eq!(get_modifiers(CGEventFlags(generic_alt)), Modifiers::empty());
    }

    #[test]
    fn shared_mouse_alt_scroll_matches_generic_binding() {
        // Deskflow uses the group flag for scroll events from Windows Alt.
        let modifiers = get_pointer_modifiers(CGEventFlags(0x2008_0000));
        assert!(Modifiers::ALT.matches(modifiers));
        // The event does not identify a side. Do not select one.
        assert!(!Modifiers::LALT.matches(modifiers));
        assert!(!Modifiers::RALT.matches(modifiers));
    }

    #[test]
    fn shared_mouse_extra_modifier_does_not_trigger_alt_scroll() {
        let modifiers = get_pointer_modifiers(CGEventFlags(0x200c_0000));
        assert!(!Modifiers::ALT.matches(modifiers));
        assert!((Modifiers::ALT | Modifiers::CTRL).matches(modifiers));
    }

    #[test]
    fn physical_scroll_keeps_the_reported_modifier_side() {
        let modifiers = get_pointer_modifiers(CGEventFlags(0x0008_0000 | NX_DEVICERALTKEYMASK));
        assert!(Modifiers::ALT.matches(modifiers));
        assert!(Modifiers::RALT.matches(modifiers));
        assert!(!Modifiers::LALT.matches(modifiers));
    }

    #[test]
    fn ordinary_scroll_does_not_trigger_alt_scroll() {
        assert!(!Modifiers::ALT.matches(get_pointer_modifiers(CGEventFlags(0x2000_0000))));
    }

    #[test]
    fn shared_mouse_scroll_supports_other_modifier_groups() {
        for (group, flag) in [
            (Modifiers::SHIFT, 0x0002_0000),
            (Modifiers::CTRL, 0x0004_0000),
            (Modifiers::CMD, 0x0010_0000),
        ] {
            assert!(group.matches(get_pointer_modifiers(CGEventFlags(flag))));
        }
    }

    #[test]
    fn secondary_fn_flag_is_not_ignored() {
        // Ensure we don't accidentally filter out the fn mask as "device independent"
        assert_eq!(
            get_modifiers(CGEventFlags(NX_DEVICEFNKEYMASK)),
            Modifiers::FN
        );
    }

    #[test]
    fn pointer_modifiers_detect_fn_with_non_coalesced_caps_lock_and_other_modifiers() {
        let non_coalesced = CGEventFlags::MaskNonCoalesced.0;
        let caps_lock = CGEventFlags::MaskAlphaShift.0;
        let fn_flag = CGEventFlags::MaskSecondaryFn.0;

        assert_eq!(
            get_pointer_modifiers(CGEventFlags(fn_flag | non_coalesced | caps_lock)),
            Modifiers::FN
        );
        assert_eq!(
            get_pointer_modifiers(CGEventFlags(fn_flag | NX_DEVICELALTKEYMASK | non_coalesced)),
            Modifiers::FN | Modifiers::LALT
        );
        // Remote mouse tools may send group flags alongside fn without left/right bits.
        assert_eq!(
            get_pointer_modifiers(CGEventFlags(
                fn_flag | CGEventFlags::MaskAlternate.0 | non_coalesced
            )),
            Modifiers::FN | Modifiers::ALT
        );
    }

    #[test]
    fn only_intercepts_the_explicitly_configured_gesture() {
        assert!(!gesture_should_intercept(None, 3));
        assert!(!gesture_should_intercept(Some(2), 2));
        assert!(gesture_should_intercept(Some(3), 3));
        assert!(!gesture_should_intercept(Some(4), 3));
        assert!(gesture_should_intercept(Some(4), 4));
    }

    #[test]
    fn empty_intermediate_gesture_event_keeps_the_previous_sample() {
        assert!(!should_reset_swipe_samples(0, 3));
        assert_horizontal(
            movement(&three_fingers(0.0), &three_fingers(0.0006)),
            -0.0006,
        );
    }

    #[test]
    fn nonempty_finger_count_change_starts_new_samples() {
        assert!(should_reset_swipe_samples(2, 3));
        assert_eq!(
            movement(&three_fingers(0.0), &three_fingers(0.0006)[..2]),
            None
        );
    }

    #[test]
    fn disabled_vertical_swipe_suppresses_scroll_without_emitting_vertical_event() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\nvertical = false\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        handler.dispatch_swipe_movement(Some(SwipeMovement::Vertical(0.02)), 3, Some(0.008), 0.0);

        assert!(
            receiver.try_recv().is_err(),
            "vertical = false must not emit Event::VerticalSwipe"
        );
        assert!(
            handler.last_swipe_time.is_some(),
            "vertical = false must still arm scroll suppression for the configured gesture"
        );
    }

    #[test]
    fn swipes_are_not_held_back_without_higher_finger_overview_gesture() {
        for toml in [
            "[swipe.gesture]\nfingers_count = 3\n",
            "[swipe.gesture]\nfingers_count = 4\noverview_fingers = 3\n",
        ] {
            let (sender, receiver) = EventSender::new();
            let config = Config::try_from(toml).unwrap();
            let fingers = config.swipe_gesture_fingers().unwrap();
            let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));
            handler.finger_landed_at = Some(10.0);

            handler.dispatch_swipe_movement(
                Some(SwipeMovement::Horizontal {
                    delta: 0.02,
                    distance_cm: Some(0.5),
                }),
                fingers,
                Some(0.008),
                10.01,
            );

            assert!(
                handler.held_swipes.is_empty(),
                "swipe should not be buffered for config:\n{toml}"
            );
            assert!(
                matches!(receiver.try_recv(), Ok(Event::Swipe { .. })),
                "swipe must dispatch immediately without landing grace delay"
            );
        }
    }

    #[test]
    fn swipes_wait_out_landing_grace_when_higher_finger_overview_is_configured() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));
        handler.finger_landed_at = Some(10.0);

        handler.dispatch_swipe_movement(
            Some(SwipeMovement::Horizontal {
                delta: 0.01,
                distance_cm: Some(0.25),
            }),
            3,
            Some(0.008),
            10.02,
        );
        assert_eq!(handler.held_swipes.len(), 1);
        assert!(receiver.try_recv().is_err());
        assert!(
            handler.last_swipe_time.is_some(),
            "swipes held during overview landing grace must still arm scroll suppression"
        );

        handler.dispatch_swipe_movement(
            Some(SwipeMovement::Horizontal {
                delta: 0.02,
                distance_cm: Some(0.5),
            }),
            3,
            Some(0.008),
            10.0 + LANDING_GRACE_SECS,
        );
        assert!(handler.held_swipes.is_empty());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Swipe { delta, .. }) if (delta - 0.01).abs() < 1e-12
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Swipe { delta, .. }) if (delta - 0.02).abs() < 1e-12
        ));
    }

    #[test]
    fn scroll_suppression_carries_momentum_tail_past_fixed_window() {
        let swipe_at = Instant::now();
        let mut suppressing_momentum = false;

        // During the swipe itself: Began/Changed/Ended are suppressed, no momentum yet.
        assert!(should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            SCROLL_PHASE_BEGAN,
            0,
            swipe_at + Duration::from_millis(50),
        ));
        assert!(!suppressing_momentum);

        // Momentum starts inside the fixed window -> tail flag arms.
        assert!(should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            0,
            1,
            swipe_at + Duration::from_millis(200),
        ));
        assert!(suppressing_momentum);

        // Momentum still coasting past 1200ms -> stays suppressed.
        assert!(should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            0,
            2,
            swipe_at + Duration::from_millis(1250),
        ));
        assert!(suppressing_momentum);

        // Momentum End is suppressed and clears the tail flag.
        assert!(should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            0,
            MOMENTUM_PHASE_END,
            swipe_at + Duration::from_millis(1265),
        ));
        assert!(!suppressing_momentum);

        // Next scroll passes straight through.
        assert!(!should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            SCROLL_PHASE_BEGAN,
            0,
            swipe_at + Duration::from_millis(1300),
        ));
    }

    #[test]
    fn deliberate_scroll_interrupts_momentum_tail_and_cap_bounds_stale_flag() {
        let swipe_at = Instant::now();
        let mut suppressing_momentum = true;

        // A fresh user trackpad scroll (scroll_phase != 0) past 1200ms passes
        // immediately and clears the momentum tail flag.
        assert!(!should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            SCROLL_PHASE_BEGAN,
            0,
            swipe_at + Duration::from_millis(1250),
        ));
        assert!(!suppressing_momentum);

        // Even if macOS never delivers MomentumPhase::End, the hard upper bound
        // stops suppressing momentum past GESTURE_MOMENTUM_MAX_SUPPRESS.
        suppressing_momentum = true;
        assert!(!should_suppress_swipe_scroll(
            Some(swipe_at),
            &mut suppressing_momentum,
            0,
            2,
            swipe_at + GESTURE_MOMENTUM_MAX_SUPPRESS,
        ));
        assert!(!suppressing_momentum);
    }

    #[test]
    fn empty_gesture_event_intercepted_only_during_active_swipe() {
        assert!(should_intercept_empty_gesture(0, 3));
        assert!(!should_intercept_empty_gesture(0, 0));
        assert!(!should_intercept_empty_gesture(2, 3));
    }

    static KEYS_HELD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn overview_intercepts_escape_and_return_even_without_key_window_focus() {
        use std::sync::atomic::Ordering;

        let _keys_guard = KEYS_HELD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = crate::overview::OVERVIEW_OPEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = scopeguard::guard((), |()| {
            crate::overview::OVERVIEW_OPEN.store(false, Ordering::Relaxed);
            crate::overview::OVERVIEW_ACCEPTS_KEYS.store(false, Ordering::Relaxed);
        });

        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[bindings]\nwindow_focus_west = \"cmd - h\"\n").expect("config");
        let handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        // When closed, bare Escape (53) and Return (36) pass through untouched.
        crate::overview::OVERVIEW_OPEN.store(false, Ordering::Relaxed);
        crate::overview::OVERVIEW_ACCEPTS_KEYS.store(false, Ordering::Relaxed);
        assert!(!handler.handle_keypress(53, Modifiers::empty()));
        assert!(!handler.handle_keypress(36, Modifiers::empty()));
        assert!(receiver.try_recv().is_err());

        // While open (including after `cmd - h` / `cmd - l` moves key-window focus
        // to another app), focus chords still dispatch and bare Escape / Return
        // are intercepted globally by the event tap.
        crate::overview::OVERVIEW_OPEN.store(true, Ordering::Relaxed);
        crate::overview::OVERVIEW_ACCEPTS_KEYS.store(true, Ordering::Relaxed);

        // `cmd - h` (keycode 4, LCMD) dispatches Focus(West).
        assert!(handler.handle_keypress(4, Modifiers::LCMD));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Command {
                command: Command::Window(Operation::Focus(Direction::West)),
            })
        ));

        // Bare Escape -> OverviewDismiss, bare Return / keypad Enter -> OverviewAccept.
        assert!(handler.handle_keypress(53, Modifiers::empty()));
        assert!(matches!(receiver.try_recv(), Ok(Event::OverviewDismiss)));

        assert!(handler.handle_keypress(36, Modifiers::empty()));
        assert!(matches!(receiver.try_recv(), Ok(Event::OverviewAccept)));

        assert!(handler.handle_keypress(0x4C, Modifiers::empty()));
        assert!(matches!(receiver.try_recv(), Ok(Event::OverviewAccept)));

        // Modified Escape / Return / keypad Enter (e.g. Cmd+Escape) must NOT trigger dismiss/accept.
        assert!(!handler.handle_keypress(53, Modifiers::LCMD));
        assert!(!handler.handle_keypress(36, Modifiers::LCMD));
        assert!(!handler.handle_keypress(0x4C, Modifiers::LCMD));
        assert!(receiver.try_recv().is_err());

        // During touch-down prebuild or closing (`OVERVIEW_OPEN == true`,
        // `OVERVIEW_ACCEPTS_KEYS == false`), bare Escape / Return / keypad Enter
        // pass through to the focused app instead of being swallowed.
        crate::overview::OVERVIEW_ACCEPTS_KEYS.store(false, Ordering::Relaxed);
        assert!(!handler.handle_keypress(53, Modifiers::empty()));
        assert!(!handler.handle_keypress(36, Modifiers::empty()));
        assert!(!handler.handle_keypress(0x4C, Modifiers::empty()));
        assert!(receiver.try_recv().is_err());
    }

    fn obj_touch(id: &str, x: f64, began: bool, ended: bool) -> Touch<Retained<AnyObject>> {
        let identity: Retained<AnyObject> =
            Retained::into_super(objc2_foundation::NSString::from_str(id)).into();
        Touch {
            identity,
            x,
            y: 0.5,
            device_width_points: 144.0,
            began,
            ended,
        }
    }

    fn drain_events(receiver: &std::sync::mpsc::Receiver<Event>) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn strip_swipe_releases_immediately_when_a_finger_ends_without_phase_ended() {
        let (sender, receiver) = EventSender::new();
        let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        // Land 3 fingers and swipe left.
        let down = vec![
            obj_touch("a", 0.50, true, false),
            obj_touch("b", 0.55, true, false),
            obj_touch("c", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), None, down, 1.00));

        let moved = vec![
            obj_touch("a", 0.45, false, false),
            obj_touch("b", 0.50, false, false),
            obj_touch("c", 0.55, false, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), None, moved, 1.02));

        // Interleaved empty touch packet mid-swipe must stay intercepted without releasing.
        assert!(handler.handle_swipe_touches(Some(3), None, Vec::new(), 1.03));

        // One finger lifts (`ended = true`) while AppKit sends no `NS_EVENT_PHASE_ENDED`.
        let one_lifted = vec![
            obj_touch("a", 0.45, false, false),
            obj_touch("b", 0.50, false, false),
            obj_touch("c", 0.55, false, true),
        ];
        assert!(handler.handle_swipe_touches(Some(3), None, one_lifted, 1.04));

        let events = drain_events(&receiver);
        assert!(
            matches!(
                events.as_slice(),
                [Event::TouchpadDown, Event::Swipe { .. }, Event::TouchpadUp]
            ),
            "lifting one finger must emit TouchpadUp right away, got {events:?}"
        );

        // If AppKit later delivers a trailing phase-ended event, it must not emit a duplicate TouchpadUp.
        handler.handle_swipe_phase_ended();
        assert!(drain_events(&receiver).is_empty());
    }

    #[test]
    fn strip_swipe_releases_when_finger_count_drops_without_ended_flag() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        let down = vec![
            obj_touch("a", 0.50, true, false),
            obj_touch("b", 0.55, true, false),
            obj_touch("c", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), down, 1.00));

        // Movement within the overview landing grace is held in `held_swipes`.
        let moved = vec![
            obj_touch("a", 0.44, false, false),
            obj_touch("b", 0.49, false, false),
            obj_touch("c", 0.54, false, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), moved, 1.02));
        assert_eq!(handler.held_swipes.len(), 1);

        // Finger count drops 3 -> 2 directly (no `ended` touch, no `phase == Ended`).
        let two_left = vec![
            obj_touch("a", 0.44, false, false),
            obj_touch("b", 0.49, false, false),
        ];
        assert!(!handler.handle_swipe_touches(Some(3), Some(4), two_left, 1.04));

        let events = drain_events(&receiver);
        assert!(
            matches!(
                events.as_slice(),
                [Event::TouchpadDown, Event::Swipe { .. }, Event::TouchpadUp]
            ),
            "3 -> 2 drop must flush held swipes and emit TouchpadUp, got {events:?}"
        );
    }

    #[test]
    fn strip_swipe_releases_when_all_fingers_end_without_phase_ended() {
        let (sender, receiver) = EventSender::new();
        let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        let down = vec![
            obj_touch("a", 0.50, true, false),
            obj_touch("b", 0.55, true, false),
            obj_touch("c", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), None, down, 2.00));

        let all_ended = vec![
            obj_touch("a", 0.50, false, true),
            obj_touch("b", 0.55, false, true),
            obj_touch("c", 0.60, false, true),
        ];
        assert!(handler.handle_swipe_touches(Some(3), None, all_ended, 2.02));

        let events = drain_events(&receiver);
        assert!(
            matches!(events.as_slice(), [Event::TouchpadDown, Event::TouchpadUp]),
            "all fingers ending without phase-ended must still emit TouchpadUp, got {events:?}"
        );
    }

    #[test]
    fn escalating_to_overview_drops_held_swipes_and_releases_premature_touchpad_down() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        let three_down = vec![
            obj_touch("a", 0.50, true, false),
            obj_touch("b", 0.55, true, false),
            obj_touch("c", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), three_down, 3.00));

        let three_moved = vec![
            obj_touch("a", 0.45, false, false),
            obj_touch("b", 0.50, false, false),
            obj_touch("c", 0.55, false, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), three_moved, 3.02));
        assert_eq!(handler.held_swipes.len(), 1);

        // Fourth finger lands within landing grace -> overview takes over.
        let four_down = vec![
            obj_touch("a", 0.45, false, false),
            obj_touch("b", 0.50, false, false),
            obj_touch("c", 0.55, false, false),
            obj_touch("d", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), four_down, 3.03));
        assert!(handler.held_swipes.is_empty());

        let events = drain_events(&receiver);
        assert!(
            matches!(
                events.as_slice(),
                [
                    Event::TouchpadDown,
                    Event::TouchpadUp,
                    Event::OverviewTouchDown
                ]
            ),
            "overview takeover must drop held swipes and release TouchpadDown, got {events:?}"
        );
    }

    #[test]
    fn lifting_all_overview_fingers_clears_tracking_so_scroll_works() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        let four_down = vec![
            obj_touch("a", 0.40, true, false),
            obj_touch("b", 0.45, true, false),
            obj_touch("c", 0.50, true, false),
            obj_touch("d", 0.55, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), four_down, 4.00));
        assert!(handler.overview_tracking);

        // Lifting 1 of 4 fingers ends the scrub immediately while continuing
        // to claim the remaining 3 fingers of the same gesture.
        let one_ended = vec![
            obj_touch("a", 0.40, false, true),
            obj_touch("b", 0.45, false, false),
            obj_touch("c", 0.50, false, false),
            obj_touch("d", 0.55, false, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), one_ended, 4.02));
        assert!(handler.overview_tracking);
        assert!(handler.overview_released);

        // Lifting the remaining 3 fingers clears `overview_tracking` immediately
        // without emitting a duplicate `OverviewSwipeEnd`.
        let rest_ended = vec![
            obj_touch("b", 0.45, false, true),
            obj_touch("c", 0.50, false, true),
            obj_touch("d", 0.55, false, true),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), rest_ended, 4.04));
        assert!(!handler.overview_tracking);
        assert!(!handler.overview_released);

        let events = drain_events(&receiver);
        assert!(
            matches!(
                events.as_slice(),
                [Event::OverviewTouchDown, Event::OverviewSwipeEnd]
            ),
            "partial then full lift must emit one OverviewSwipeEnd, got {events:?}"
        );
    }

    #[test]
    fn phase_ended_without_active_strip_swipe_emits_no_events() {
        let (sender, receiver) = EventSender::new();
        let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        // Ordinary 2-finger trackpad scroll ends with a gesture phase-ended event.
        handler.handle_swipe_phase_ended();
        assert!(
            drain_events(&receiver).is_empty(),
            "phase-ended with no active strip swipe must not emit spurious TouchpadUp"
        );
    }

    #[test]
    fn reset_transient_state_releases_active_gestures_and_drag_button() {
        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n").unwrap();
        let mut handler = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));

        let three_down = vec![
            obj_touch("a", 0.50, true, false),
            obj_touch("b", 0.55, true, false),
            obj_touch("c", 0.60, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), three_down, 1.0));
        handler.left_button = LeftButton::Down;
        let _ = drain_events(&receiver);

        handler.reset_transient_state();
        assert_eq!(handler.left_button, LeftButton::Up);
        assert!(!handler.strip_swipe_active);
        assert!(matches!(
            drain_events(&receiver).as_slice(),
            [Event::TouchpadUp]
        ));

        // Now start an overview gesture and ensure reset releases it cleanly.
        let four_down = vec![
            obj_touch("a", 0.40, true, false),
            obj_touch("b", 0.45, true, false),
            obj_touch("c", 0.50, true, false),
            obj_touch("d", 0.55, true, false),
        ];
        assert!(handler.handle_swipe_touches(Some(3), Some(4), four_down, 2.0));
        let _ = drain_events(&receiver);

        handler.reset_transient_state();
        assert!(!handler.overview_tracking);
        assert!(matches!(
            drain_events(&receiver).as_slice(),
            [Event::OverviewSwipeEnd]
        ));
    }

    fn option_notch() -> CFRetained<CGEvent> {
        let notch = CGEvent::new_scroll_wheel_event2(
            None,
            objc2_core_graphics::CGScrollEventUnit::Line,
            1,
            1,
            0,
            0,
        )
        .expect("a scroll event");
        CGEvent::set_flags(Some(&notch), CGEventFlags::MaskAlternate);
        notch
    }

    #[test]
    fn held_keys_are_let_through_till_released_or_run_out() {
        let _keys_guard = KEYS_HELD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An open overview takes the wheel before a hold is looked at.
        let _overview_guard = crate::overview::OVERVIEW_OPEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = scopeguard::guard((), |()| hold_keys(Duration::ZERO));
        let (sender, events) = EventSender::new();
        let config = Config::try_from(
            "[swipe.scroll]\nmodifier = 'alt'\n[bindings]\nwindow_focus_west = \"cmd - h\"\n",
        )
        .expect("valid test config");
        let mut input = InputHandler::new(sender, config, Arc::new(AtomicBool::new(false)));
        let notch = option_notch();
        assert!(!keys_held());
        assert!(
            input.handle_scroll_wheel(&notch),
            "the strip's, with nothing held"
        );
        assert!(matches!(events.try_recv(), Ok(Event::Scroll { .. })));
        assert!(
            input.handle_keypress(4, Modifiers::LCMD),
            "bound key intercepted with nothing held"
        );
        assert!(matches!(events.try_recv(), Ok(Event::Command { .. })));
        hold_keys(Duration::from_secs(60));
        assert!(keys_held());
        assert!(
            !input.handle_scroll_wheel(&notch),
            "the client's view's, while it holds the keys"
        );
        assert!(
            !input.handle_keypress(4, Modifiers::LCMD),
            "bound key passed through while held"
        );
        assert!(events.try_recv().is_err(), "and the strip doesn't move");
        hold_keys(Duration::ZERO);
        assert!(!keys_held(), "released");
        assert!(input.handle_scroll_wheel(&notch), "the strip's again");
        assert!(
            input.handle_keypress(4, Modifiers::LCMD),
            "bound key intercepted again after release"
        );
        hold_keys(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !keys_held(),
            "run out, as when the client that held them died"
        );
        assert_eq!(KEYS_HELD_UNTIL.load(Ordering::Relaxed), 0);
    }
}

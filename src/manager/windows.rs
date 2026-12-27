use accessibility_sys::{
    AXUIElementCreateApplication, AXUIElementRef, AXValueCreate, AXValueGetValue,
    kAXErrorAttributeUnsupported, kAXErrorCannotComplete, kAXErrorInvalidUIElement,
    kAXErrorNoValue, kAXErrorSuccess, kAXFloatingWindowSubrole, kAXPositionAttribute,
    kAXRaiseAction, kAXRoleAttribute, kAXSizeAttribute, kAXStandardWindowSubrole, kAXUnknownRole,
    kAXUnknownSubrole, kAXValueTypeCGPoint, kAXValueTypeCGSize, kAXWindowRole,
};
use bevy::ecs::component::Component;
use bevy::math::IRect;
use bevy::tasks::{AsyncComputeTaskPool, TaskPool};
use core::ptr::NonNull;
use derive_more::{DerefMut, with_trait::Deref};
use mockall::automock;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGRect, CGSize, kCFBooleanFalse,
    kCFBooleanTrue,
};
use std::collections::{HashMap, VecDeque};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, RwLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};
use stdext::function_name;
use stdext::sync::rw_lock::RwLockExt;
use tracing::{Level, debug, instrument, trace, warn};

use super::skylight::{
    _AXUIElementGetWindow, _SLPSSetFrontProcessWithOptions, AXUIElementCopyAttributeValue,
    AXUIElementCopyMultipleAttributeValues, AXUIElementIsAttributeSettable,
    AXUIElementPerformAction, AXUIElementSetAttributeValue, SLPSPostEventRecordTo,
};
use crate::config::Config;
use crate::errors::{Error, Result};
use crate::manager::position_writer::{PositionWrite, WriteOutcome};
use crate::manager::{Origin, Size, irect_from, origin_to};
use crate::platform::{OSStatus, Pid, ProcessSerialNumber, WinID, macos_major_version};
use crate::util::{AXUIAttributes, AXUIWrapper, MacResult};

/// The registry lock only looks up per-app locks; AX calls never hold it.
static ENHANCED_UI_STATES: LazyLock<Mutex<HashMap<Pid, Arc<Mutex<EnhancedUiState>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Number of [`EnhancedUiState`] entries that currently hold a `Some`
/// `deferred_restore`. Lets the per-tick run condition and pump timeout skip
/// locking `ENHANCED_UI_STATES` when nothing is waiting.
static DEFERRED_RESTORE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Dedicated background worker for `kAXRaiseAction` IPCs so raising windows
/// never blocks the main thread or `CGEventTap` behind a slow target app.
static AX_RAISE_WORKER: LazyLock<AxRaiseWorker> = LazyLock::new(AxRaiseWorker::spawn);

/// Maximum number of pending ordered raises (`raise_without_focus`) retained
/// if a target application hangs while the user switches workspaces repeatedly.
const MAX_ORDERED_RAISES: usize = 32;

enum RaiseItem<T> {
    Ordered(T),
    Focus(T),
}

/// Queue feeding [`AxRaiseWorker`]:
/// - Ordered raises (`raise_without_focus`) preserve FIFO z-order (bounded by
///   [`MAX_ORDERED_RAISES`], dropping oldest ordered entries if saturated).
/// - Focus raises (`focus_with_raise`) are latest-wins: a newer focus raise
///   replaces any unstarted focus raise and appends at the back so it finishes
///   above any preceding ordered raises.
struct RaiseQueue<T> {
    items: VecDeque<RaiseItem<T>>,
}

impl<T> Default for RaiseQueue<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
        }
    }
}

impl<T> RaiseQueue<T> {
    fn push_ordered(&mut self, item: T) {
        let ordered_count = self
            .items
            .iter()
            .filter(|existing| matches!(existing, RaiseItem::Ordered(_)))
            .count();
        if ordered_count >= MAX_ORDERED_RAISES
            && let Some(oldest) = self
                .items
                .iter()
                .position(|existing| matches!(existing, RaiseItem::Ordered(_)))
        {
            self.items.remove(oldest);
        }
        self.items.push_back(RaiseItem::Ordered(item));
    }

    fn push_focus(&mut self, item: T) {
        self.items
            .retain(|existing| !matches!(existing, RaiseItem::Focus(_)));
        self.items.push_back(RaiseItem::Focus(item));
    }

    fn pop(&mut self) -> Option<T> {
        self.items.pop_front().map(|item| match item {
            RaiseItem::Ordered(value) | RaiseItem::Focus(value) => value,
        })
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

type RaiseWorkerState = (Mutex<RaiseQueue<CFRetained<AXUIWrapper>>>, Condvar);

struct AxRaiseWorker {
    state: Option<Arc<RaiseWorkerState>>,
}

impl AxRaiseWorker {
    fn spawn() -> Self {
        let state = Arc::new((Mutex::new(RaiseQueue::default()), Condvar::new()));
        let worker_state = Arc::clone(&state);
        match thread::Builder::new()
            .name("paneru-ax-raise".to_string())
            .spawn(move || Self::run(&worker_state))
        {
            Ok(_) => Self { state: Some(state) },
            Err(err) => {
                warn!("failed to spawn paneru-ax-raise worker; raising synchronously: {err}");
                Self { state: None }
            }
        }
    }

    fn run(state: &RaiseWorkerState) {
        let (lock, condvar) = state;
        loop {
            let element = {
                let mut queue = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while queue.is_empty() {
                    queue = condvar
                        .wait(queue)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                queue.pop()
            };
            if let Some(element) = element {
                objc2::rc::autoreleasepool(|_| perform_ax_raise(&element));
            }
        }
    }

    fn enqueue_focus(&self, element: CFRetained<AXUIWrapper>) {
        let Some(state) = self.state.as_ref() else {
            perform_ax_raise(&element);
            return;
        };
        let (lock, condvar) = &**state;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.push_focus(element);
        condvar.notify_one();
    }

    fn enqueue_ordered(&self, element: CFRetained<AXUIWrapper>) {
        let Some(state) = self.state.as_ref() else {
            perform_ax_raise(&element);
            return;
        };
        let (lock, condvar) = &**state;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.push_ordered(element);
        condvar.notify_one();
    }
}

fn perform_ax_raise(element: &AXUIWrapper) {
    let action = CFString::from_static_str(kAXRaiseAction);
    unsafe { AXUIElementPerformAction(element.as_ptr(), &action) };
}

/// How long `AXEnhancedUserInterface` stays disabled after an app's last window
/// operation. An animation writes every frame; restoring the flag between
/// frames makes Gecko and Chromium tear down and rebuild their accessibility
/// trees each time, which is what makes them stutter.
const ENHANCED_UI_RESTORE_DELAY: Duration = Duration::from_millis(250);

/// How long a flag observed off is trusted. Chromium and Gecko turn it on
/// whenever an assistive client connects, which can happen at any time.
const ENHANCED_UI_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

type RestoreFn = Box<dyn FnOnce() -> Result<()> + Send>;

/// What an app's `AXEnhancedUserInterface` attribute reads as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnhancedUiFlag {
    Enabled,
    Disabled,
    /// The app does not implement the attribute at all.
    Unsupported,
}

/// What [`acquire_enhanced_ui`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnhancedUiAcquired {
    /// The flag is (now) disabled by us and must be restored later.
    Held,
    /// The flag was off recently; nothing to do.
    Off,
    /// The app never implements the attribute; callers may stop asking.
    Unsupported,
}

#[derive(Default)]
struct EnhancedUiState {
    active_operations: usize,
    /// Permanently skip apps that do not implement the attribute.
    unsupported: bool,
    /// A confirmed false value is trusted until this instant, never a read error.
    off_until: Option<Instant>,
    /// Retained after a failed restoration so our own false value isn't cached.
    restore_pending: bool,
    /// Set while a non-forced deferred restoration task is queued or running on
    /// `AsyncComputeTaskPool`, so the main loop neither spins nor spawns duplicates.
    restore_in_flight: bool,
    /// The restoration owed once no operation has run for
    /// [`ENHANCED_UI_RESTORE_DELAY`], and when it becomes due.
    deferred_restore: Option<(Instant, RestoreFn)>,
}

impl std::fmt::Debug for EnhancedUiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnhancedUiState")
            .field("active_operations", &self.active_operations)
            .field("unsupported", &self.unsupported)
            .field("off_until", &self.off_until)
            .field("restore_pending", &self.restore_pending)
            .field("restore_in_flight", &self.restore_in_flight)
            .field(
                "deferred_restore",
                &self.deferred_restore.as_ref().map(|(due, _)| due),
            )
            .finish()
    }
}

impl EnhancedUiState {
    fn acquire(
        &mut self,
        now: Instant,
        read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
        disable: impl FnOnce(),
    ) -> Result<EnhancedUiAcquired> {
        if self.unsupported {
            return Ok(EnhancedUiAcquired::Unsupported);
        }
        if self.active_operations > 0 {
            self.active_operations += 1;
            return Ok(EnhancedUiAcquired::Held);
        }
        // Still disabled from a recent operation: pick the hold back up.
        if self.take_deferred_restore().is_some() {
            self.active_operations = 1;
            return Ok(EnhancedUiAcquired::Held);
        }
        if self.off_until.is_some_and(|until| now < until) {
            return Ok(EnhancedUiAcquired::Off);
        }
        if !self.restore_pending {
            match read_flag()? {
                EnhancedUiFlag::Unsupported => {
                    self.unsupported = true;
                    return Ok(EnhancedUiAcquired::Unsupported);
                }
                EnhancedUiFlag::Disabled => {
                    self.off_until = Some(now + ENHANCED_UI_RECHECK_INTERVAL);
                    return Ok(EnhancedUiAcquired::Off);
                }
                EnhancedUiFlag::Enabled => self.off_until = None,
            }
        }
        // AX setters can change app state before returning an error. Once a
        // write is attempted, owe a restoration even if it reports failure.
        self.restore_pending = true;
        disable();
        self.active_operations = 1;
        Ok(EnhancedUiAcquired::Held)
    }

    fn set_deferred_restore(&mut self, value: (Instant, RestoreFn)) {
        if self.deferred_restore.replace(value).is_none() {
            DEFERRED_RESTORE_COUNT.fetch_add(1, Ordering::Release);
        }
    }

    fn take_deferred_restore(&mut self) -> Option<(Instant, RestoreFn)> {
        let taken = self.deferred_restore.take();
        if taken.is_some() {
            DEFERRED_RESTORE_COUNT.fetch_sub(1, Ordering::Release);
        }
        taken
    }

    /// Ends one operation. The last one defers `restore` instead of running
    /// it, so the next frame of an animation finds the flag still disabled.
    fn release(&mut self, now: Instant, restore: RestoreFn) {
        self.active_operations -= 1;
        if self.active_operations == 0 {
            self.set_deferred_restore((now + ENHANCED_UI_RESTORE_DELAY, restore));
        }
    }

    /// Runs the deferred restoration once it is due (or at once when `force`).
    fn flush(&mut self, now: Instant, force: bool) -> Result<()> {
        let due = self
            .deferred_restore
            .as_ref()
            .is_some_and(|(due, _)| force || now >= *due);
        if !due {
            return Ok(());
        }
        let Some((_, restore)) = self.take_deferred_restore() else {
            return Ok(());
        };
        let result = restore();
        if result.is_ok() {
            self.restore_pending = false;
        }
        result
    }
}

impl Drop for EnhancedUiState {
    fn drop(&mut self) {
        let _ = self.take_deferred_restore();
    }
}

fn try_lock_recover<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

struct ClearRestoreInFlight<'a>(&'a mut EnhancedUiState);

impl Drop for ClearRestoreInFlight<'_> {
    fn drop(&mut self) {
        self.0.restore_in_flight = false;
    }
}

fn flush_enhanced_ui_state(pid: Pid, state: &mut EnhancedUiState, now: Instant, force: bool) {
    let had_restore = state.deferred_restore.is_some();
    let result = state.flush(now, force);
    if had_restore && state.deferred_restore.is_none() {
        trace!(
            target: "paneru::ax_diagnostics",
            pid,
            restore_pending = state.restore_pending,
            "ran deferred enhanced UI restoration"
        );
    }
    let _ = result.inspect_err(|err| warn!(pid, "error restoring enhanced UI: {err}"));
}

/// Owns one acquisition, without keeping the PID lock across window operations.
struct EnhancedUiGuard {
    state: Arc<Mutex<EnhancedUiState>>,
    restore: Option<RestoreFn>,
    pid: Pid,
}

impl Drop for EnhancedUiGuard {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.release(Instant::now(), restore);
            trace!(
                target: "paneru::ax_diagnostics",
                pid = self.pid,
                active_operations = state.active_operations,
                restore_pending = state.restore_pending,
                "released enhanced UI guard"
            );
        }
    }
}

fn enhanced_ui_state(pid: Pid) -> Arc<Mutex<EnhancedUiState>> {
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(pid)
        .or_default()
        .clone()
}

/// Retires a terminated app's cached flag and restoration debt before PID reuse.
/// Outstanding window operations keep their own `Arc` and finish independently.
pub(crate) fn forget_enhanced_ui_state(pid: Pid) {
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pid);
}

/// Whether any app's deferred `AXEnhancedUserInterface` restoration is due.
pub(crate) fn enhanced_ui_restore_pending() -> bool {
    if DEFERRED_RESTORE_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let now = Instant::now();
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .any(|state| {
            try_lock_recover(state).is_some_and(|state| {
                !state.restore_in_flight
                    && state
                        .deferred_restore
                        .as_ref()
                        .is_some_and(|(due, _)| now >= *due)
            })
        })
}

/// Milliseconds until the earliest deferred `AXEnhancedUserInterface`
/// restoration is due, if any app is waiting for one.
pub(crate) fn next_enhanced_ui_restore_timeout_ms() -> Option<u32> {
    if DEFERRED_RESTORE_COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let now = Instant::now();
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .filter_map(|state| {
            let state = try_lock_recover(state)?;
            if state.restore_in_flight {
                return None;
            }
            let due = state.deferred_restore.as_ref()?.0;
            let remaining = due.saturating_duration_since(now).as_millis();
            Some(u32::try_from(remaining).unwrap_or(u32::MAX).max(1))
        })
        .min()
}

/// Restores `AXEnhancedUserInterface` on every app whose last window operation
/// finished more than [`ENHANCED_UI_RESTORE_DELAY`] ago, or on all of them when
/// `force` (on exit, so no app is left with the flag disabled).
///
/// Non-forced restorations are dispatched off the main thread onto
/// `AsyncComputeTaskPool` so a hung app's AX timeout cannot stall `CGEventTap`.
/// Unless forced, skips apps whose lock another thread holds or that already
/// have a restoration in flight.
pub(crate) fn restore_deferred_enhanced_ui(force: bool) {
    let now = Instant::now();
    let states = ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, state)| {
            force
                || try_lock_recover(state).is_some_and(|s| {
                    !s.restore_in_flight
                        && s.deferred_restore
                            .as_ref()
                            .is_some_and(|(due, _)| now >= *due)
                })
        })
        .map(|(pid, state)| (*pid, state.clone()))
        .collect::<Vec<_>>();
    for (pid, state) in states {
        if force {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            flush_enhanced_ui_state(pid, &mut state, now, true);
            continue;
        }
        let Some(mut guard) = try_lock_recover(&state) else {
            continue;
        };
        if guard.restore_in_flight
            || guard
                .deferred_restore
                .as_ref()
                .is_none_or(|(due, _)| now < *due)
        {
            continue;
        }
        guard.restore_in_flight = true;
        drop(guard);

        let pool = AsyncComputeTaskPool::get_or_init(TaskPool::new);
        pool.spawn(async move {
            objc2::rc::autoreleasepool(|_| {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let clear = ClearRestoreInFlight(&mut guard);
                flush_enhanced_ui_state(pid, clear.0, Instant::now(), false);
            });
        })
        .detach();
    }
}

fn acquire_enhanced_ui(
    state: Arc<Mutex<EnhancedUiState>>,
    pid: Pid,
    read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
    disable: impl FnOnce() -> Result<()>,
    make_restore: impl FnOnce() -> RestoreFn,
) -> Result<(EnhancedUiAcquired, Option<EnhancedUiGuard>)> {
    let mut locked = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let acquired = locked.acquire(Instant::now(), read_flag, || {
        if let Err(err) = disable() {
            warn!(
                pid,
                "error disabling enhanced UI; retaining restoration guard: {err}"
            );
        }
    })?;
    trace!(
        target: "paneru::ax_diagnostics",
        pid,
        ?acquired,
        active_operations = locked.active_operations,
        unsupported = locked.unsupported,
        restore_pending = locked.restore_pending,
        "acquired enhanced UI guard"
    );
    drop(locked);
    let guard = (acquired == EnhancedUiAcquired::Held).then(|| EnhancedUiGuard {
        state,
        restore: Some(make_restore()),
        pid,
    });
    Ok((acquired, guard))
}

fn decode_enhanced_ui_read(ax_error: OSStatus, value: Option<bool>) -> Result<EnhancedUiFlag> {
    if ax_error == kAXErrorSuccess {
        value
            .map(|enabled| {
                if enabled {
                    EnhancedUiFlag::Enabled
                } else {
                    EnhancedUiFlag::Disabled
                }
            })
            .ok_or_else(|| {
                Error::InvalidInput(
                    "nullptr while getting attribute AXEnhancedUserInterface.".into(),
                )
            })
    } else if ax_error == kAXErrorAttributeUnsupported {
        Ok(EnhancedUiFlag::Unsupported)
    } else if ax_error == kAXErrorNoValue {
        // Implemented but never set: it may still be set later.
        Ok(EnhancedUiFlag::Disabled)
    } else {
        ax_error
            .to_result("read AXEnhancedUserInterface")
            .map(|()| EnhancedUiFlag::Disabled)
    }
}

/// Only an invalid AX element proves a window is gone; a busy app does not.
fn alive_after_role_read(ax_error: OSStatus) -> bool {
    ax_error != kAXErrorInvalidUIElement
}

/// Resolves whether a window is resizable from an `AXUIElementIsAttributeSettable`
/// probe, caching the result once a definitive non-transient answer is read.
///
/// Transient AX failures fail open (`true`) without caching. Native fullscreen
/// temporarily makes `AXSize` non-settable on macOS, so `Ok(false)` while
/// fullscreen also returns `true` without poisoning the cache.
fn resolve_resizable(
    cache: &OnceLock<bool>,
    probe_settable: impl FnOnce() -> Result<bool>,
    is_full_screen: impl FnOnce() -> bool,
) -> bool {
    if let Some(&resizable) = cache.get() {
        return resizable;
    }
    let Ok(resizable) = probe_settable() else {
        return true;
    };
    if !resizable && is_full_screen() {
        return true;
    }
    let _ = cache.set(resizable);
    resizable
}

fn read_enhanced_ui(app_element: &CFRetained<AXUIWrapper>) -> Result<EnhancedUiFlag> {
    let name = CFString::from_static_str("AXEnhancedUserInterface");
    let mut attribute: *mut CFType = null_mut();
    let ax_error =
        unsafe { AXUIElementCopyAttributeValue(app_element.as_ptr(), &name, &mut attribute) };
    let value = NonNull::new(attribute).map(|ptr| {
        let boolean: CFRetained<CFBoolean> = unsafe { CFRetained::from_raw(ptr.cast()) };
        CFBoolean::value(&boolean)
    });
    decode_enhanced_ui_read(ax_error, value)
}

fn verify_enhanced_ui_write(
    enabled: bool,
    result: Result<()>,
    read_enabled: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    if result.is_err() && read_enabled().is_ok_and(|observed| observed == enabled) {
        return Ok(());
    }
    result
}

fn set_enhanced_ui(
    app_element: &CFRetained<AXUIWrapper>,
    enabled: bool,
    pid: Pid,
    window_id: WinID,
) -> Result<()> {
    let value = unsafe {
        if enabled {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    };
    let ax_error = unsafe {
        AXUIElementSetAttributeValue(
            app_element.as_ptr(),
            CFString::from_static_str("AXEnhancedUserInterface").as_ref(),
            value.unwrap(),
        )
    };
    trace!(
        target: "paneru::ax_diagnostics",
        pid,
        window_id,
        requested = enabled,
        ax_error,
        "AXEnhancedUserInterface write"
    );
    verify_enhanced_ui_write(
        enabled,
        ax_error.to_result("set AXEnhancedUserInterface"),
        || {
            let observed =
                read_enhanced_ui(app_element).map(|flag| flag == EnhancedUiFlag::Enabled);
            if observed.as_ref().is_ok_and(|value| *value == enabled) {
                debug!(
                    pid,
                    window_id,
                    requested = enabled,
                    ax_error,
                    observed = ?observed,
                    "AXEnhancedUserInterface changed despite reported error"
                );
            } else {
                warn!(
                    pid,
                    window_id,
                    requested = enabled,
                    ax_error,
                    observed = ?observed,
                    "AXEnhancedUserInterface write failed verification"
                );
            }
            observed
        },
    )
}

/// macOS may partially apply an AX width increase when the requested right edge
/// would be far outside the display. Moving the partial result left by the
/// missing width before retrying gives `WindowServer` enough offscreen room.
///
/// Only retry when the first attempt actually grew the window. Fixed-size apps
/// otherwise look identical to this failure mode and must not be moved offscreen.
fn resize_staging_origin(
    previous_frame: IRect,
    actual_frame: IRect,
    target_width: i32,
) -> Option<Origin> {
    let actual_width = actual_frame.width();
    (actual_width > previous_frame.width() && actual_width < target_width).then(|| {
        actual_frame
            .min
            .with_x(actual_frame.min.x - (target_width - actual_width))
    })
}

#[derive(Debug)]
pub enum WindowPadding {
    Vertical(i32),
    Horizontal(i32),
}

#[automock]
pub trait WindowApi: Send + Sync {
    fn id(&self) -> WinID;
    fn frame(&self) -> IRect;
    fn element(&self) -> Option<CFRetained<AXUIWrapper>>;
    fn title(&self) -> Result<String>;
    /// Drops the cached title so the next [`Self::title`] reads it afresh.
    /// Called when the app reports the title changed.
    fn invalidate_title(&self);
    fn identifier(&self) -> Result<String>;
    /// Cached after the first successful read. Not a liveness check: use
    /// [`Self::is_alive`] for that.
    fn role(&self) -> Result<String>;
    fn subrole(&self) -> Result<String>;
    /// Whether the window's AX element still answers. Always a fresh
    /// cross-process read, never cached.
    fn is_alive(&self) -> bool;
    fn is_minimized(&self) -> bool;
    fn is_full_screen(&self) -> bool;
    /// Whether the app lets the window's size change. Cached after the first
    /// definitive read; failed reads and native fullscreen windows count as
    /// resizable without poisoning the cache.
    fn is_resizable(&self) -> bool;
    fn reposition(&mut self, origin: Origin);
    /// Like [`Self::reposition`], but leaves the accessibility calls to the
    /// returned write. [`Self::frame`] reports the new origin at once. `None`
    /// when the window is already there.
    fn queue_position(&mut self, origin: Origin) -> Option<PositionWrite>;
    fn resize(&mut self, size: Size);
    /// Reads the frame from the app. While a queued write is pending this
    /// returns the frame the window is leaving, so callers must wait it out.
    fn update_frame(&mut self) -> Result<IRect>;
    /// Tells the owning application that this window lost focus, as the first
    /// half of a same-app non-raising focus switch.
    fn deactivate_window(&self, psn: ProcessSerialNumber);
    /// Focuses the window without raising it. When `send_activate` is `true`,
    /// also posts the matching same-app window-gained-focus event first.
    fn focus_without_raise(&self, psn: ProcessSerialNumber, send_activate: bool);
    fn focus_with_raise(&self, psn: ProcessSerialNumber);
    /// Raises the window in the OS z-order without changing focus. Used to
    /// shuffle the floating-vs-tiled tier order. Best-effort: AX raise can't
    /// lift a window above another app's frontmost window.
    fn raise_without_focus(&self);
    fn pid(&self) -> Result<Pid>;
    fn set_padding(&mut self, padding: WindowPadding);
    fn horizontal_padding(&self) -> i32;
    fn vertical_padding(&self) -> i32;
    fn border_radius(&self) -> Option<f64>;
}

#[derive(Component, Deref, DerefMut)]
pub struct Window(Box<dyn WindowApi>);

impl Window {
    pub fn new(window: Box<dyn WindowApi>) -> Self {
        Window(window)
    }

    /// Returns `frame` inset by this window's horizontal and vertical padding
    /// (the visual bounds macOS renders, excluding Paneru's inter-window gap).
    pub fn inset_frame(&self, frame: IRect) -> IRect {
        let padding = bevy::math::IVec2::new(self.horizontal_padding(), self.vertical_padding());
        let min = frame.min + padding;
        let max = (frame.max - padding).max(min);
        IRect::from_corners(min, max)
    }

    /// Returns this window's current frame inset by its padding.
    pub fn visual_frame(&self) -> IRect {
        self.inset_frame(self.frame())
    }
}

/// Retrieves the window ID (`WinID`) from an `AXUIElementRef`.
///
/// # Arguments
///
/// * `element_ref` - The `AXUIElementRef` to extract the window ID from.
///
/// # Returns
///
/// `Ok(WinID)` with the window ID if successful, otherwise `Err(Error)`.
pub fn ax_window_id(element_ref: AXUIElementRef) -> Result<WinID> {
    try_ax_window_id(element_ref).ok_or_else(|| {
        Error::InvalidInput(format!(
            "{}: Unable to get window id from element {element_ref:?}.",
            function_name!()
        ))
    })
}

/// Allocation-free variant of [`ax_window_id`].
///
/// [`crate::manager::bruteforce_windows`] calls this tens of thousands of times in
/// a row and discards nearly every result, so the error path must not format a
/// message it will only drop.
pub fn try_ax_window_id(element_ref: AXUIElementRef) -> Option<WinID> {
    let ptr = NonNull::new(element_ref)?;
    let mut window_id: WinID = 0;
    if unsafe { _AXUIElementGetWindow(ptr.as_ptr(), &mut window_id) } != 0 || window_id == 0 {
        return None;
    }
    Some(window_id)
}

const CPS_USER_GENERATED: u32 = 0x200;
const WINDOW_FOCUS_ACTIVATE: u8 = 0x01;
const WINDOW_FOCUS_DEACTIVATE: u8 = 0x02;

/// Sends a synthesized `SkyLight` window-focus event (`ACTIVATE` or
/// `DEACTIVATE`) to `psn` for `window_id`.
fn post_window_focus_event(psn: ProcessSerialNumber, window_id: WinID, action: u8) {
    let mut event_bytes = [0u8; 0xf8];
    event_bytes[0x04] = 0xf8;
    event_bytes[0x08] = 0x0d;
    event_bytes[0x8a] = action;
    event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
    unsafe {
        SLPSPostEventRecordTo(&psn, event_bytes.as_ptr().cast());
    }
}

/// What it takes to move one window over accessibility. Holds no frame, so it
/// can be shared with another thread while the [`WindowOS`] stays in the world.
#[derive(Debug)]
struct WindowMover {
    window_id: WinID,
    element: CFRetained<AXUIWrapper>,
    pid: OnceLock<Result<Pid>>,
    app_reference: OnceLock<Option<CFRetained<AXUIWrapper>>>,
    enhanced_ui_state: OnceLock<Arc<Mutex<EnhancedUiState>>>,
    /// Set once this window's app is known not to implement
    /// `AXEnhancedUserInterface`, so the steady-state check
    /// in [`Self::disable_enhanced_ui`] is a relaxed atomic load instead of
    /// acquiring the PID lock from every worker.
    enhanced_ui_absent: AtomicBool,
    /// The newest position write the app answered. A write that was dropped
    /// or timed out leaves this behind, so the same position is asked again.
    landed: AtomicU64,
}

impl WindowMover {
    fn new(window_id: WinID, element: CFRetained<AXUIWrapper>) -> Self {
        Self {
            window_id,
            element,
            pid: OnceLock::new(),
            app_reference: OnceLock::new(),
            enhanced_ui_state: OnceLock::new(),
            enhanced_ui_absent: AtomicBool::new(false),
            landed: AtomicU64::new(0),
        }
    }

    fn pid(&self) -> Result<Pid> {
        self.pid
            .get_or_init(|| {
                let pid: Pid = unsafe {
                    NonNull::new_unchecked(self.element.as_ptr::<Pid>())
                        .byte_add(0x10)
                        .read()
                };
                (pid != 0).then_some(pid).ok_or_else(|| {
                    Error::InvalidInput(format!("can not get pid from {:?}.", self.element))
                })
            })
            .clone()
    }

    fn app_reference(&self) -> Option<CFRetained<AXUIWrapper>> {
        self.app_reference
            .get_or_init(|| {
                self.pid()
                    .map(|pid| unsafe { AXUIElementCreateApplication(pid) })
                    .and_then(AXUIWrapper::from_retained)
                    .inspect_err(|err| warn!("error getting app reference: {err}"))
                    .ok()
            })
            .clone()
    }

    /// Binds this window's per-PID `EnhancedUiState` slot on the main thread
    /// before an async move is queued, so a worker thread running after
    /// `ApplicationTerminated` cannot resurrect a dead PID in `ENHANCED_UI_STATES`.
    fn prime_enhanced_ui_state(&self) {
        if self.enhanced_ui_absent.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(pid) = self.pid() {
            let _ = self
                .enhanced_ui_state
                .get_or_init(|| enhanced_ui_state(pid));
        }
    }

    /// Suppresses app-driven move/resize animations. The flag is restored
    /// [`ENHANCED_UI_RESTORE_DELAY`] after the app's last guard drops, by
    /// [`restore_deferred_enhanced_ui`], so an animation toggles it only once.
    /// The PID lock covers flag/counter transitions, not the window operations.
    fn disable_enhanced_ui(&self) -> Option<EnhancedUiGuard> {
        if self.enhanced_ui_absent.load(Ordering::Relaxed) {
            return None;
        }
        let pid = self.pid().ok()?;
        let state = self
            .enhanced_ui_state
            .get_or_init(|| enhanced_ui_state(pid))
            .clone();
        let app_element = self.app_reference()?;
        let window_id = self.window_id;
        match acquire_enhanced_ui(
            state,
            pid,
            || {
                read_enhanced_ui(&app_element).inspect(|flag| {
                    debug!(
                        target: "paneru::ax_diagnostics",
                        pid,
                        window_id,
                        ?flag,
                        "read AXEnhancedUserInterface"
                    );
                })
            },
            || set_enhanced_ui(&app_element, false, pid, window_id),
            || {
                let restore_element = app_element.clone();
                Box::new(move || set_enhanced_ui(&restore_element, true, pid, window_id))
            },
        ) {
            Ok((acquired, guard)) => {
                if acquired == EnhancedUiAcquired::Unsupported {
                    debug!(
                        target: "paneru::ax_diagnostics",
                        pid,
                        window_id,
                        "attribute unsupported; skipping enhanced UI workaround"
                    );
                    self.enhanced_ui_absent.store(true, Ordering::Relaxed);
                }
                guard
            }
            Err(err) => {
                warn!(pid, window_id, "error reading enhanced UI: {err}");
                None
            }
        }
    }

    fn set_position(&self, origin: Origin) -> WriteOutcome {
        let mut point = origin_to(origin);
        let position_ref = unsafe {
            AXValueCreate(
                kAXValueTypeCGPoint,
                NonNull::from(&mut point).as_ptr().cast(),
            )
        };
        let Ok(position) = AXUIWrapper::from_retained(position_ref) else {
            return WriteOutcome::Answered;
        };
        let ax_error = unsafe {
            AXUIElementSetAttributeValue(
                self.element.as_ptr(),
                CFString::from_static_str(kAXPositionAttribute).as_ref(),
                position.as_ref(),
            )
        };
        if ax_error == kAXErrorCannotComplete {
            WriteOutcome::TimedOut
        } else {
            WriteOutcome::Answered
        }
    }
}

#[derive(Debug)]
pub struct WindowOS {
    id: WinID,
    ax_element: CFRetained<AXUIWrapper>,
    frame: IRect,
    vertical_padding: i32,
    horizontal_padding: i32,
    border_radius: OnceLock<Option<f64>>,
    mover: Arc<WindowMover>,
    /// Counts position writes. `frame` is known to match the window's real
    /// origin only once [`WindowMover::landed`] has caught up.
    position_request: u64,

    /// The last title read off the element, cached because reading one is a
    /// synchronous cross-process call and many callers want it for every
    /// window at once.
    ///
    /// An `RwLock` rather than a `OnceLock` like its neighbours: a title can
    /// change, and [`Self::invalidate_title`] clears it when the app reports
    /// `kAXTitleChangedNotification`. Missing that notification is the one
    /// way this can go stale.
    title: RwLock<Option<String>>,

    /// Role, subrole, and identifier, cached after the first permanent answer:
    /// all are cross-process calls and none change over a window's life.
    /// Transient failures are not cached, so a busy app is asked again.
    /// Dropped with the `Window` component when the entity despawns.
    role: OnceLock<String>,
    /// Never caches `AXUnknown`: some apps report it briefly while a window
    /// is still being created.
    subrole: OnceLock<String>,
    /// `Some(id)` when the window reports `AXIdentifier`, `None` when the app
    /// permanently reports unsupported/no-value; transient errors stay uncached.
    identifier: OnceLock<Option<String>>,
    /// Cached result of `AXUIElementIsAttributeSettable(kAXSizeAttribute)`.
    /// Failed reads and temporary native-fullscreen states are not cached.
    resizable: OnceLock<bool>,
}

impl WindowOS {
    /// Creates a new `Window` instance using an empty configuration.
    /// Non-standard windows are rejected unless they match a `manage = true` rule.
    ///
    /// # Arguments
    ///
    /// * `element` - A `CFRetained<AXUIWrapper>` reference to the Accessibility UI element.
    ///
    /// # Returns
    ///
    /// `Ok(Window)` if the window is created successfully, otherwise `Err(Error)`.
    #[instrument(level = Level::TRACE, skip_all)]
    pub fn new(element: &CFRetained<AXUIWrapper>) -> Result<Self> {
        Self::new_with_config(element, &Config::default(), None)
    }

    /// Creates a new `Window` instance.
    ///
    /// # Arguments
    ///
    /// * `element` - A `CFRetained<AXUIWrapper>` reference to the Accessibility UI element.
    /// * `config` - The current Paneru configuration, used to evaluate window rules.
    /// * `bundle_id` - The bundle identifier of the owning application, if known.
    ///
    /// # Returns
    ///
    /// `Ok(Window)` if the window is created successfully, otherwise `Err(Error)`.
    #[instrument(level = Level::TRACE, skip_all)]
    pub fn new_with_config(
        element: &CFRetained<AXUIWrapper>,
        config: &Config,
        bundle_id: Option<&str>,
    ) -> Result<Self> {
        let id = ax_window_id(element.as_ptr())?;
        let window = Self {
            id,
            ax_element: element.clone(),
            frame: IRect::default(),
            vertical_padding: 0,
            horizontal_padding: 0,
            border_radius: OnceLock::new(),
            mover: Arc::new(WindowMover::new(id, element.clone())),
            position_request: 0,
            title: RwLock::new(None),
            role: OnceLock::new(),
            subrole: OnceLock::new(),
            identifier: OnceLock::new(),
            resizable: OnceLock::new(),
        };

        let subrole = window.subrole().ok();
        let is_unknown = subrole.as_deref() == Some(kAXUnknownSubrole);
        let role = if is_unknown || subrole.as_deref() == Some(kAXStandardWindowSubrole) {
            None
        } else {
            window.role().ok()
        };
        let is_real = subrole.as_deref() == Some(kAXStandardWindowSubrole)
            || (role.as_deref() == Some(kAXWindowRole)
                && subrole.as_deref() == Some(kAXFloatingWindowSubrole));

        if is_unknown || !is_real {
            let role_for_check = role.or_else(|| window.role().ok());
            let forced = config.has_forced_manage_rules()
                && window.is_forced_manage(
                    config,
                    bundle_id,
                    role_for_check.as_deref(),
                    subrole.as_deref(),
                );
            if !forced {
                let kind = if is_unknown { "AXUnknown" } else { "non-real" };
                return Err(Error::invalid_window(&format!(
                    "Ignoring {kind} window, id: {}, role {}, subrole {}",
                    window.id(),
                    role_for_check.as_deref().unwrap_or_default(),
                    subrole.as_deref().unwrap_or_default(),
                )));
            }
        }

        if tracing::enabled!(Level::TRACE) {
            trace!(
                "created {} title: {} role: {} subrole: {}",
                window.id(),
                window.title().unwrap_or_default(),
                window.role().unwrap_or_default(),
                subrole.as_deref().unwrap_or_default(),
            );
        }
        Ok(window)
    }

    /// Checks whether a configured window rule forces this window to be managed
    /// despite having a non-standard role/subrole.
    fn is_forced_manage(
        &self,
        config: &Config,
        bundle_id: Option<&str>,
        role: Option<&str>,
        subrole: Option<&str>,
    ) -> bool {
        let Ok(title) = self.title() else {
            return false;
        };
        config
            .find_window_properties(&title, bundle_id.unwrap_or_default(), role, subrole)
            .iter()
            .any(|params| params.manage.is_some_and(|manage| manage))
    }

    fn set_ax_position(&mut self, origin: Origin) {
        self.frame = IRect::from_corners(origin, origin + self.frame.size());
        if self.mover.set_position(self.padded(origin)) == WriteOutcome::Answered {
            self.position_is_current();
        } else {
            self.position_request += 1;
        }
    }

    /// `frame` holds the window's real origin, or the one just written.
    fn position_is_current(&self) {
        self.mover
            .landed
            .store(self.position_request, Ordering::Release);
    }

    fn is_at(&self, origin: Origin) -> bool {
        self.frame.min == origin
            && self.mover.landed.load(Ordering::Acquire) == self.position_request
    }

    /// Where the OS window goes for a padded frame at `origin`.
    fn padded(&self, origin: Origin) -> Origin {
        origin + Origin::new(self.horizontal_padding, self.vertical_padding)
    }

    fn set_ax_size(&mut self, size: Size) {
        let width_padding = 2 * self.horizontal_padding;
        let height_padding = 2 * self.vertical_padding;
        let mut cgsize = CGSize::new(
            f64::from(size.x - width_padding),
            f64::from(size.y - height_padding),
        );
        let size_ref = unsafe {
            AXValueCreate(
                kAXValueTypeCGSize,
                NonNull::from(&mut cgsize).as_ptr().cast(),
            )
        };
        if let Ok(size_value) = AXUIWrapper::from_retained(size_ref) {
            unsafe {
                AXUIElementSetAttributeValue(
                    self.ax_element.as_ptr(),
                    CFString::from_static_str(kAXSizeAttribute).as_ref(),
                    size_value.as_ref(),
                )
            };
            self.frame.max = self.frame.min + size;
        }
    }

    /// Makes the window the key window for its application by sending synthesized events.
    ///
    /// # Arguments
    ///
    /// * `psn` - The process serial number of the application.
    fn make_key_window(&self, psn: &ProcessSerialNumber) {
        // Reason: On macOS 14 (Sonoma), CGSEncodeEventRecord serializes the raw event
        // buffer via NSKeyedArchiver, misinterpreting 0xFF fill as an ObjC class pointer,
        // causing SIGABRT. See https://github.com/karinushka/paneru/issues/123
        if macos_major_version() == 14 {
            debug!("make_key_window: skipped on macOS 14 (Sonoma) to prevent crash");
            return;
        }
        let window_id = self.id();
        let mut event_bytes = [0u8; 0xf8];
        event_bytes[0x04] = 0xf8;
        event_bytes[0x3a] = 0x10;
        event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
        event_bytes[0x20..0x30].fill(0xff);

        event_bytes[0x08] = 0x01;
        unsafe { SLPSPostEventRecordTo(psn, event_bytes.as_ptr().cast()) };

        event_bytes[0x08] = 0x02;
        unsafe { SLPSPostEventRecordTo(psn, event_bytes.as_ptr().cast()) };
    }

    fn front_and_key(&self, psn: ProcessSerialNumber) {
        unsafe {
            _SLPSSetFrontProcessWithOptions(&psn, self.id(), CPS_USER_GENERATED);
        }
        self.make_key_window(&psn);
    }
}

impl WindowApi for WindowOS {
    /// Returns the ID of the window.
    ///
    /// # Returns
    ///
    /// The window ID as `WinID`.
    fn id(&self) -> WinID {
        self.id
    }

    /// Returns the current frame (`CGRect`) of the window.
    ///
    /// # Returns
    ///
    /// The window's frame as `CGRect`.
    fn frame(&self) -> IRect {
        self.frame
    }

    /// Returns the accessibility element of the window.
    ///
    /// # Returns
    ///
    /// A `CFRetained<AXUIWrapper>` representing the accessibility element.
    fn element(&self) -> Option<CFRetained<AXUIWrapper>> {
        Some(self.ax_element.clone())
    }

    /// Retrieves the title of the window.
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window title if successful, otherwise `Err(Error)`.
    fn title(&self) -> Result<String> {
        if let Some(cached) = self.title.force_read().clone() {
            return Ok(cached);
        }
        let title = self.ax_element.title()?;
        *self.title.force_write() = Some(title.clone());
        Ok(title)
    }

    fn invalidate_title(&self) {
        self.title.force_write().take();
    }

    fn identifier(&self) -> Result<String> {
        if let Some(cached) = self.identifier.get() {
            return cached.clone().ok_or_else(|| {
                Error::NotFound(format!(
                    "{}: window {} has no AXIdentifier",
                    function_name!(),
                    self.id
                ))
            });
        }
        let name = CFString::from_static_str("AXIdentifier");
        let mut attribute: *mut CFType = null_mut();
        let ax_error = unsafe {
            AXUIElementCopyAttributeValue(self.ax_element.as_ptr(), &name, &mut attribute)
        };
        if ax_error == kAXErrorSuccess
            && let Some(ptr) = NonNull::new(attribute)
        {
            let value = unsafe { CFRetained::<CFType>::from_raw(ptr) };
            if let Ok(cf_str) = value.downcast::<CFString>() {
                let id = cf_str.to_string();
                let _ = self.identifier.set(Some(id.clone()));
                return Ok(id);
            }
        }
        if ax_error == kAXErrorAttributeUnsupported || ax_error == kAXErrorNoValue {
            let _ = self.identifier.set(None);
        }
        Err(Error::Generic(format!(
            "{}: MacOS Error Code: {ax_error}",
            function_name!()
        )))
    }

    /// Retrieves the role of the window (e.g., "`AXWindow`").
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window role if successful, otherwise `Err(Error)`.
    fn role(&self) -> Result<String> {
        if let Some(role) = self.role.get() {
            return Ok(role.clone());
        }
        let role = self.ax_element.role()?;
        if role != kAXUnknownRole {
            let _ = self.role.set(role.clone());
        }
        Ok(role)
    }

    /// Retrieves the subrole of the window (e.g., "`AXStandardWindow`").
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window subrole if successful, otherwise `Err(Error)`.
    fn subrole(&self) -> Result<String> {
        if let Some(subrole) = self.subrole.get() {
            return Ok(subrole.clone());
        }
        let subrole = self.ax_element.subrole()?;
        if subrole != kAXUnknownSubrole {
            let _ = self.subrole.set(subrole.clone());
        }
        Ok(subrole)
    }

    /// Reads the role straight from AX, deliberately bypassing the `role`
    /// cache. `Self::role` keeps returning its stored value after the window
    /// is gone, so it always looks alive; only a fresh read fails once the
    /// AX element is torn down. Don't "simplify" this to `self.role().is_ok()`.
    /// Every window has a role, so a read AX answers with an invalid element
    /// means the element is gone; any other failure is AX not answering.
    fn is_alive(&self) -> bool {
        let name = CFString::from_static_str(kAXRoleAttribute);
        let mut attribute: *mut CFType = null_mut();
        let ax_error = unsafe {
            AXUIElementCopyAttributeValue(self.ax_element.as_ptr(), &name, &mut attribute)
        };
        if let Some(ptr) = NonNull::new(attribute) {
            drop(unsafe { CFRetained::<CFType>::from_raw(ptr) });
        }
        alive_after_role_read(ax_error)
    }

    #[instrument(level = Level::DEBUG, skip(self), fields(id = self.id), ret)]
    fn is_minimized(&self) -> bool {
        self.ax_element.minimized().is_ok_and(|minimized| minimized)
    }

    fn is_full_screen(&self) -> bool {
        self.ax_element.full_screen().unwrap_or(false)
    }

    fn is_resizable(&self) -> bool {
        resolve_resizable(
            &self.resizable,
            || {
                let mut settable = 0;
                unsafe {
                    AXUIElementIsAttributeSettable(
                        self.ax_element.as_ptr(),
                        CFString::from_static_str(kAXSizeAttribute).as_ref(),
                        &mut settable,
                    )
                }
                .to_result(function_name!())
                .map(|()| settable != 0)
            },
            || self.is_full_screen(),
        )
    }

    #[instrument(level = Level::TRACE, skip(self), fields(id = self.id))]
    fn reposition(&mut self, origin: Origin) {
        if self.is_at(origin) {
            trace!("already in position.");
            return;
        }
        let _enhanced_ui = self.mover.disable_enhanced_ui();
        self.set_ax_position(origin);
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn queue_position(&mut self, origin: Origin) -> Option<PositionWrite> {
        if self.is_at(origin) {
            trace!("already in position.");
            return None;
        }
        self.frame = IRect::from_corners(origin, origin + self.frame.size());
        self.position_request += 1;
        self.mover.prime_enhanced_ui_state();

        let request = self.position_request;
        let mover = Arc::clone(&self.mover);
        let origin = self.padded(origin);
        Some(PositionWrite::new(move || {
            let _enhanced_ui = mover.disable_enhanced_ui();
            let outcome = mover.set_position(origin);
            if outcome == WriteOutcome::Answered {
                mover.landed.fetch_max(request, Ordering::AcqRel);
            }
            outcome
        }))
    }

    #[instrument(level = Level::TRACE, skip(self), fields(id = self.id))]
    fn resize(&mut self, size: Size) {
        if self.frame.size() == size {
            trace!("already correct size.");
            return;
        }
        let previous_frame = self.frame;
        let target_origin = previous_frame.min;
        let _enhanced_ui = self.mover.disable_enhanced_ui();
        self.set_ax_size(size);

        let mut previous_observed_frame = previous_frame;
        let mut staged = false;
        for attempt in 1..=3 {
            let Ok(actual_frame) = self.update_frame() else {
                break;
            };
            if let Some(staging_origin) =
                resize_staging_origin(previous_observed_frame, actual_frame, size.x)
            {
                debug!(
                    attempt,
                    requested_width = size.x,
                    actual_width = actual_frame.width(),
                    staging_x = staging_origin.x,
                    "retrying partially constrained AX resize from an offscreen origin"
                );
                staged = true;
                previous_observed_frame = actual_frame;
                self.set_ax_position(staging_origin);
                self.set_ax_size(size);
            } else if size.y > previous_frame.height()
                && actual_frame.height() < size.y
                && (actual_frame.min.y > target_origin.y
                    || actual_frame.height() > previous_observed_frame.height())
            {
                debug!(
                    attempt,
                    requested_height = size.y,
                    actual_height = actual_frame.height(),
                    actual_y = actual_frame.min.y,
                    target_y = target_origin.y,
                    "retrying vertically constrained AX resize at target origin"
                );
                previous_observed_frame = actual_frame;
                self.set_ax_position(target_origin);
                self.set_ax_size(size);
            } else {
                break;
            }
        }

        if staged {
            if let Ok(final_frame) = self.update_frame() {
                debug!(
                    requested_width = size.x,
                    actual_width = final_frame.width(),
                    "completed staged AX resize"
                );
            }
            self.set_ax_position(target_origin);
        }
    }

    /// Updates the internal `frame` of the window by querying its current
    /// position and size from the Accessibility API (`kAXPositionAttribute` +
    /// `kAXSizeAttribute`), expanded by any configured per-window padding.
    ///
    /// # Returns
    ///
    /// `Ok(IRect)` with the updated padded frame if successful, otherwise `Err(Error)`.
    fn update_frame(&mut self) -> Result<IRect> {
        let window_ref = self.ax_element.as_ptr();
        let frame = read_ax_frame_batched(window_ref)
            .map_or_else(|| read_ax_frame_individually(window_ref), Ok)?;

        self.frame = irect_from(frame);
        self.frame.min.x -= self.horizontal_padding;
        self.frame.min.y -= self.vertical_padding;
        self.frame.max.x += self.horizontal_padding;
        self.frame.max.y += self.vertical_padding;
        self.position_is_current();

        Ok(self.frame)
    }

    /// Tells the owning application that this window lost focus, as the first
    /// half of a same-app non-raising focus switch. The ECS schedules the
    /// matching [`Self::focus_without_raise`] after a short gap so the main
    /// thread and `CGEventTap` never sleep waiting on it.
    #[instrument(level = Level::DEBUG, skip(self), fields(id = self.id))]
    fn deactivate_window(&self, psn: ProcessSerialNumber) {
        let window_id = self.id();
        debug!("{window_id}");
        post_window_focus_event(psn, window_id, WINDOW_FOCUS_DEACTIVATE);
    }

    /// Focuses the window without raising it, optionally sending the matching
    /// same-app window-gained-focus event first.
    #[instrument(level = Level::DEBUG, skip(self), fields(id = self.id))]
    fn focus_without_raise(&self, psn: ProcessSerialNumber, send_activate: bool) {
        let window_id = self.id();
        debug!("{window_id}");
        if send_activate {
            post_window_focus_event(psn, window_id, WINDOW_FOCUS_ACTIVATE);
        }
        self.front_and_key(psn);
    }

    /// Focuses the window and raises it to the front.
    ///
    /// `SkyLight` front/key activation stays synchronous on the main thread so
    /// keyboard routing switches immediately; the cross-process `kAXRaiseAction`
    /// IPC is dispatched to [`AX_RAISE_WORKER`] (latest-wins) so slow target
    /// apps cannot stall the main loop or `CGEventTap`.
    #[instrument(level = Level::DEBUG, skip(self), fields(id = self.id))]
    fn focus_with_raise(&self, psn: ProcessSerialNumber) {
        self.front_and_key(psn);
        AX_RAISE_WORKER.enqueue_focus(self.ax_element.clone());
    }

    #[instrument(level = Level::DEBUG, skip(self), fields(id = self.id))]
    fn raise_without_focus(&self) {
        AX_RAISE_WORKER.enqueue_ordered(self.ax_element.clone());
    }

    fn pid(&self) -> Result<Pid> {
        self.mover.pid()
    }

    fn set_padding(&mut self, padding: WindowPadding) {
        apply_window_padding(
            &mut self.frame,
            &mut self.horizontal_padding,
            &mut self.vertical_padding,
            padding,
        );
    }

    fn horizontal_padding(&self) -> i32 {
        self.horizontal_padding
    }

    fn vertical_padding(&self) -> i32 {
        self.vertical_padding
    }

    // Based on:
    // - https://github.com/y3owk1n/rift/blob/cca067145f0282b532e848bb63d26a38c61f3c14/src/sys/window_server.rs#L175
    // - https://github.com/FelixKratz/JankyBorders/blob/a56a76a8a6ed77325f03655b23fcf525144d120b/src/windows.c#L67
    #[allow(clippy::cast_precision_loss)]
    fn border_radius(&self) -> Option<f64> {
        type CornerRadiiFn = unsafe extern "C" fn(*const CFType) -> *mut CFArray<CFNumber>;
        static CORNER_RADII_FN: OnceLock<Option<CornerRadiiFn>> = OnceLock::new();

        *self.border_radius.get_or_init(|| {
            // Dynamically loaded once: only present on macOS 26+. Checking before
            // `SlsWindowIter::for_id` avoids a SkyLight query on older macOS.
            let get_corner_radii = (*CORNER_RADII_FN.get_or_init(|| unsafe {
                let ptr = libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"SLSWindowIteratorGetCornerRadii".as_ptr(),
                );
                (!ptr.is_null()).then(|| std::mem::transmute::<_, CornerRadiiFn>(ptr))
            }))?;

            let mut iterator = super::SlsWindowIter::for_id(self.id)?;
            if !iterator.advance() {
                return None;
            }
            let radii_ref = unsafe { get_corner_radii(iterator.as_raw()) };
            let radii: CFRetained<CFArray<CFNumber>> =
                unsafe { CFRetained::from_raw(NonNull::new(radii_ref)?) };
            if radii.is_empty() {
                return None;
            }
            // Get first corner radius (usually all corners are the same)
            radii.get(0)?.as_i64().map(|v| v as f64)
        })
    }
}

/// Reads `kAXPositionAttribute` and `kAXSizeAttribute` in a single Mach IPC.
/// Returns `None` if the app does not support batched reads or returned unexpected values.
fn read_ax_frame_batched(window_ref: AXUIElementRef) -> Option<CGRect> {
    const K_AX_COPY_MULTIPLE_STOP_ON_ERROR: u32 = 1;
    thread_local! {
        static FRAME_ATTRS: CFRetained<CFArray<CFString>> = CFArray::from_retained_objects(&[
            CFString::from_static_str(kAXPositionAttribute),
            CFString::from_static_str(kAXSizeAttribute),
        ]);
    }
    let mut values_ref: *mut CFArray<CFType> = null_mut();
    let status = FRAME_ATTRS.with(|attrs| unsafe {
        AXUIElementCopyMultipleAttributeValues(
            window_ref,
            attrs,
            K_AX_COPY_MULTIPLE_STOP_ON_ERROR,
            &mut values_ref,
        )
    });
    if status != kAXErrorSuccess {
        return None;
    }
    let values = unsafe { CFRetained::from_raw(NonNull::new(values_ref)?) };
    if values.len() != 2 {
        return None;
    }
    let pos = values.get(0)?;
    let size = values.get(1)?;
    let mut frame = CGRect::default();
    let got_pos = unsafe {
        AXValueGetValue(
            (&raw const *pos).cast_mut().cast(),
            kAXValueTypeCGPoint,
            NonNull::from(&mut frame.origin).as_ptr().cast(),
        )
    };
    let got_size = unsafe {
        AXValueGetValue(
            (&raw const *size).cast_mut().cast(),
            kAXValueTypeCGSize,
            NonNull::from(&mut frame.size).as_ptr().cast(),
        )
    };
    (got_pos && got_size).then_some(frame)
}

fn read_ax_frame_individually(window_ref: AXUIElementRef) -> Result<CGRect> {
    let position = unsafe {
        let mut position_ref: *mut CFType = null_mut();
        AXUIElementCopyAttributeValue(
            window_ref,
            CFString::from_static_str(kAXPositionAttribute).as_ref(),
            &mut position_ref,
        )
        .to_result(function_name!())?;
        AXUIWrapper::from_retained(position_ref)?
    };
    let size = unsafe {
        let mut size_ref: *mut CFType = null_mut();
        AXUIElementCopyAttributeValue(
            window_ref,
            CFString::from_static_str(kAXSizeAttribute).as_ref(),
            &mut size_ref,
        )
        .to_result(function_name!())?;
        AXUIWrapper::from_retained(size_ref)?
    };

    let mut frame = CGRect::default();
    unsafe {
        AXValueGetValue(
            position.as_ptr(),
            kAXValueTypeCGPoint,
            NonNull::from(&mut frame.origin).as_ptr().cast(),
        );
        AXValueGetValue(
            size.as_ptr(),
            kAXValueTypeCGSize,
            NonNull::from(&mut frame.size).as_ptr().cast(),
        );
    }
    Ok(frame)
}

/// Updates a window's stored padding and shifts its cached logical frame by the
/// delta so `frame` stays aligned with the unmoved OS window (expanded by
/// padding, matching [`WindowOS::update_frame`]) and no-op guards in
/// `reposition`/`resize` see the mismatch immediately.
fn apply_window_padding(
    frame: &mut IRect,
    horizontal: &mut i32,
    vertical: &mut i32,
    padding: WindowPadding,
) {
    match padding {
        WindowPadding::Horizontal(next) => {
            let delta = next - *horizontal;
            *horizontal = next;
            frame.min.x -= delta;
            frame.max.x += delta;
        }
        WindowPadding::Vertical(next) => {
            let delta = next - *vertical;
            *vertical = next;
            frame.min.y -= delta;
            frame.max.y += delta;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;
    use crate::platform::ProcessSerialNumber;
    use crate::tests::TestHarness;
    use std::sync::{atomic::AtomicUsize, mpsc};

    use EnhancedUiFlag::{Disabled, Enabled, Unsupported};

    /// A restoration factory that flips `enabled` back on and counts itself.
    fn restorer<'a>(
        enabled: &'a Arc<AtomicBool>,
        count: &'a Arc<AtomicUsize>,
    ) -> impl FnOnce() -> RestoreFn + 'a {
        move || {
            let (enabled, count) = (enabled.clone(), count.clone());
            Box::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
                enabled.store(true, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    fn never_restore() -> RestoreFn {
        panic!("must not construct a restore closure for a flag we did not disable")
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "matches the AX callback signature it stands in for"
    )]
    fn read(enabled: &AtomicBool) -> Result<EnhancedUiFlag> {
        Ok(if enabled.load(Ordering::Relaxed) {
            Enabled
        } else {
            Disabled
        })
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "matches the AX callback signature it stands in for"
    )]
    fn disable(enabled: &AtomicBool) -> Result<()> {
        enabled.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Runs the owed restoration as if its delay had passed.
    fn flush(state: &Arc<Mutex<EnhancedUiState>>) -> Result<()> {
        state.lock().unwrap().flush(Instant::now(), true)
    }

    #[test]
    fn enhanced_ui_restoration_waits_for_the_delay() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let restorations = Arc::new(AtomicUsize::new(0));
        let (acquired, guard) = acquire_enhanced_ui(
            state.clone(),
            1,
            || read(&enabled),
            || disable(&enabled),
            restorer(&enabled, &restorations),
        )
        .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Held);
        drop(guard);
        // The last guard dropping does not restore the flag by itself.
        assert!(!enabled.load(Ordering::Relaxed));

        let mut locked = state.lock().unwrap();
        let result = locked.flush(Instant::now(), false);
        assert!(result.is_ok());
        assert!(
            locked.deferred_restore.is_some(),
            "the restoration is not due yet"
        );
        assert_eq!(restorations.load(Ordering::Relaxed), 0);

        let later = Instant::now() + ENHANCED_UI_RESTORE_DELAY;
        let result = locked.flush(later, false);
        assert!(result.is_ok());
        assert!(locked.deferred_restore.is_none());
        assert!(enabled.load(Ordering::Relaxed));
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        assert!(!locked.restore_pending);
    }

    #[test]
    fn enhanced_ui_animation_frames_toggle_the_flag_once() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let restorations = Arc::new(AtomicUsize::new(0));
        let disables = AtomicUsize::new(0);
        for _ in 0..60 {
            let (acquired, guard) = acquire_enhanced_ui(
                state.clone(),
                1,
                || read(&enabled),
                || {
                    disables.fetch_add(1, Ordering::Relaxed);
                    disable(&enabled)
                },
                restorer(&enabled, &restorations),
            )
            .unwrap();
            assert_eq!(acquired, EnhancedUiAcquired::Held);
            drop(guard);
            assert!(!enabled.load(Ordering::Relaxed));
        }
        assert_eq!(disables.load(Ordering::Relaxed), 1);
        assert_eq!(restorations.load(Ordering::Relaxed), 0);
        flush(&state).unwrap();
        assert!(enabled.load(Ordering::Relaxed));
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn enhanced_ui_termination_discards_failed_restoration_before_pid_reuse() {
        let pid: Pid = 175_003;
        let psn = ProcessSerialNumber {
            high: 0,
            low: pid.cast_unsigned(),
        };
        let state = enhanced_ui_state(pid);
        let (_, guard) = acquire_enhanced_ui(
            state.clone(),
            pid,
            || Ok(Enabled),
            || Ok(()),
            || Box::new(|| Err(Error::Generic("process exited before restoration".into()))),
        )
        .unwrap();
        drop(guard.unwrap());
        assert!(flush(&state).is_err());

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |world, _| {
                assert!(
                    world
                        .query::<&crate::ecs::BProcess>()
                        .iter(world)
                        .all(|process| process.psn() != psn)
                );
                let enabled = AtomicBool::new(false);
                let reads = AtomicUsize::new(0);
                let (acquired, replacement) = acquire_enhanced_ui(
                    enhanced_ui_state(pid),
                    pid,
                    || {
                        reads.fetch_add(1, Ordering::Relaxed);
                        read(&enabled)
                    },
                    || disable(&enabled),
                    never_restore,
                )
                .unwrap();
                assert_eq!(acquired, EnhancedUiAcquired::Off);
                assert!(replacement.is_none());
                assert_eq!(reads.load(Ordering::Relaxed), 1);
            })
            .run(vec![Event::ApplicationTerminated { psn }]);
    }

    #[test]
    fn enhanced_ui_termination_discards_cached_false_before_pid_reuse() {
        let pid: Pid = 175_004;
        let (acquired, guard) = acquire_enhanced_ui(
            enhanced_ui_state(pid),
            pid,
            || Ok(Disabled),
            || panic!("an initially false flag must not be disabled"),
            never_restore,
        )
        .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Off);
        assert!(guard.is_none());

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |_, _| {
                let state = enhanced_ui_state(pid);
                let enabled = Arc::new(AtomicBool::new(true));
                let restorations = Arc::new(AtomicUsize::new(0));
                let (acquired, replacement) = acquire_enhanced_ui(
                    state.clone(),
                    pid,
                    || read(&enabled),
                    || disable(&enabled),
                    restorer(&enabled, &restorations),
                )
                .unwrap();
                assert_eq!(acquired, EnhancedUiAcquired::Held);
                assert!(!enabled.load(Ordering::Relaxed));
                drop(replacement);
                flush(&state).unwrap();
                assert!(enabled.load(Ordering::Relaxed));
            })
            .run(vec![Event::ApplicationTerminated {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
            }]);
    }

    #[test]
    fn enhanced_ui_termination_preserves_outstanding_guards_without_sharing_with_reused_pid() {
        let pid: Pid = 175_005;
        let old_state = enhanced_ui_state(pid);
        let old_enabled = Arc::new(AtomicBool::new(true));
        let old_restorations = Arc::new(AtomicUsize::new(0));
        let (_, old_guard) = acquire_enhanced_ui(
            old_state.clone(),
            pid,
            || Ok(Enabled),
            || Ok(()),
            restorer(&old_enabled, &old_restorations),
        )
        .unwrap();
        let mut old_guard = old_guard;

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |_, _| {
                let state = enhanced_ui_state(pid);
                assert!(!Arc::ptr_eq(&state, &old_state));
                let enabled = Arc::new(AtomicBool::new(true));
                let restorations = Arc::new(AtomicUsize::new(0));
                let (_, replacement) = acquire_enhanced_ui(
                    state.clone(),
                    pid,
                    || read(&enabled),
                    || disable(&enabled),
                    restorer(&enabled, &restorations),
                )
                .unwrap();
                assert!(!enabled.load(Ordering::Relaxed));
                drop(old_guard.take());
                flush(&old_state).unwrap();
                assert_eq!(old_restorations.load(Ordering::Relaxed), 1);
                assert_eq!(restorations.load(Ordering::Relaxed), 0);
                assert!(!enabled.load(Ordering::Relaxed));
                drop(replacement);
                flush(&state).unwrap();
                assert_eq!(restorations.load(Ordering::Relaxed), 1);
                assert!(enabled.load(Ordering::Relaxed));
            })
            .run(vec![Event::ApplicationTerminated {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
            }]);
    }

    #[test]
    fn enhanced_ui_overlapping_operations_restore_only_after_last_guard() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let restorations = Arc::new(AtomicUsize::new(0));
        let (_, first) = acquire_enhanced_ui(
            state.clone(),
            1,
            || read(&enabled),
            || disable(&enabled),
            restorer(&enabled, &restorations),
        )
        .unwrap();
        assert!(
            state.try_lock().is_ok(),
            "window operations must not hold the lock"
        );

        thread::scope(|scope| {
            let (_, second) = scope
                .spawn(|| {
                    acquire_enhanced_ui(
                        state.clone(),
                        1,
                        || panic!("must not read another operation's temporary false"),
                        || panic!("the app is already disabled"),
                        restorer(&enabled, &restorations),
                    )
                    .unwrap()
                })
                .join()
                .unwrap();
            assert_eq!(state.lock().unwrap().active_operations, 2);
            drop(first);
            assert!(state.lock().unwrap().deferred_restore.is_none());
            drop(second);
            assert!(state.lock().unwrap().deferred_restore.is_some());
        });

        flush(&state).unwrap();
        assert!(enabled.load(Ordering::Relaxed));
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        let state = state.lock().unwrap();
        assert_eq!(state.active_operations, 0);
        assert!(state.off_until.is_none());
        assert!(!state.restore_pending);
    }

    #[test]
    fn enhanced_ui_flag_transitions_hold_pid_lock() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let restore_state = state.clone();
        let restore_enabled = enabled.clone();
        let (_, guard) = acquire_enhanced_ui(
            state.clone(),
            1,
            || {
                assert!(state.try_lock().is_err());
                read(&enabled)
            },
            || {
                enabled.store(false, Ordering::Relaxed);
                // Another window must not read false before the count is published.
                assert!(state.try_lock().is_err());
                Ok(())
            },
            || {
                Box::new(move || {
                    // Nor after the count reaches zero but before true is restored.
                    assert!(restore_state.try_lock().is_err());
                    restore_enabled.store(true, Ordering::Relaxed);
                    Ok(())
                })
            },
        )
        .unwrap();
        drop(guard);
        flush(&state).unwrap();
        assert!(enabled.load(Ordering::Relaxed));
    }

    #[test]
    fn enhanced_ui_periodic_restore_does_not_wait_for_a_busy_app() {
        let state = enhanced_ui_state(175_011);
        let busy = state.lock().unwrap();

        let (done, finished) = std::sync::mpsc::channel();
        let restore = std::thread::spawn(move || {
            restore_deferred_enhanced_ui(false);
            done.send(()).unwrap();
        });
        let returned = finished.recv_timeout(Duration::from_secs(5));
        drop(busy);
        restore.join().unwrap();
        forget_enhanced_ui_state(175_011);

        assert!(returned.is_ok(), "waited for the app's lock");
    }

    #[test]
    fn enhanced_ui_different_pids_can_transition_independently() {
        let first_state = enhanced_ui_state(-175_001);
        assert!(Arc::ptr_eq(&first_state, &enhanced_ui_state(-175_001)));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        thread::scope(|scope| {
            let first = scope.spawn(move || {
                let (_, guard) = acquire_enhanced_ui(
                    first_state,
                    -175_001,
                    || Ok(Enabled),
                    || {
                        entered_tx.send(()).unwrap();
                        resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        Ok(())
                    },
                    || Box::new(|| Ok(())),
                )
                .unwrap();
                drop(guard.unwrap());
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (_, second) = acquire_enhanced_ui(
                enhanced_ui_state(-175_002),
                -175_002,
                || Ok(Enabled),
                || Ok(()),
                || Box::new(|| Ok(())),
            )
            .unwrap();
            drop(second.unwrap());
            resume_tx.send(()).unwrap();
            first.join().unwrap();
        });
    }

    #[test]
    fn enhanced_ui_confirmed_false_is_trusted_until_recheck() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let now = Instant::now();
        let mut locked = state.lock().unwrap();
        let acquired = locked
            .acquire(
                now,
                || Ok(Disabled),
                || panic!("must not disable an already false flag"),
            )
            .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Off);
        let acquired = locked
            .acquire(
                now + ENHANCED_UI_RECHECK_INTERVAL / 2,
                || panic!("another operation soon after must use the cached false"),
                || panic!("cached false must not be disabled"),
            )
            .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Off);
        assert_eq!(locked.active_operations, 0);

        // An assistive client turned the flag on since: it is noticed.
        let disabled = AtomicBool::new(false);
        let acquired = locked
            .acquire(
                now + ENHANCED_UI_RECHECK_INTERVAL,
                || Ok(Enabled),
                || disabled.store(true, Ordering::Relaxed),
            )
            .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Held);
        assert!(disabled.load(Ordering::Relaxed));
        assert!(locked.off_until.is_none());
    }

    #[test]
    fn enhanced_ui_unsupported_reads_are_cached_permanently() {
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorSuccess, Some(false)).unwrap(),
            Disabled
        );
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorSuccess, Some(true)).unwrap(),
            Enabled
        );
        assert!(decode_enhanced_ui_read(kAXErrorSuccess, None).is_err());
        assert!(decode_enhanced_ui_read(accessibility_sys::kAXErrorCannotComplete, None).is_err());
        // Unset is not unsupported: the app may still set it later.
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorNoValue, None).unwrap(),
            Disabled
        );
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorAttributeUnsupported, None).unwrap(),
            Unsupported
        );

        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let mut locked = state.lock().unwrap();
        let now = Instant::now();
        let acquired = locked
            .acquire(
                now,
                || Ok(Unsupported),
                || panic!("unsupported attribute must not be disabled"),
            )
            .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Unsupported);
        let acquired = locked
            .acquire(
                now + ENHANCED_UI_RECHECK_INTERVAL * 10,
                || panic!("unsupported attribute must not be read again"),
                || panic!("unsupported attribute must not be disabled"),
            )
            .unwrap();
        assert_eq!(acquired, EnhancedUiAcquired::Unsupported);
    }

    #[test]
    fn only_an_invalid_element_is_a_closed_window() {
        assert!(!alive_after_role_read(kAXErrorInvalidUIElement));
        assert!(alive_after_role_read(kAXErrorSuccess));
        assert!(alive_after_role_read(
            accessibility_sys::kAXErrorCannotComplete
        ));
        assert!(alive_after_role_read(
            accessibility_sys::kAXErrorAPIDisabled
        ));
    }

    #[test]
    fn resizable_skips_errors_and_fullscreen_then_caches_definitive_reads() {
        let cache = OnceLock::new();

        // Transient AX failure fails open without caching.
        assert!(resolve_resizable(
            &cache,
            || Err(Error::Generic("busy".into())),
            || panic!("is_full_screen must not be queried on AX error"),
        ));
        assert!(cache.get().is_none());

        // Native fullscreen temporarily marks AXSize non-settable; must not
        // float or poison the cache.
        assert!(resolve_resizable(&cache, || Ok(false), || true));
        assert!(cache.get().is_none());

        // Non-fullscreen fixed-size window caches `false` and skips re-probing.
        assert!(!resolve_resizable(&cache, || Ok(false), || false));
        assert_eq!(cache.get(), Some(&false));
        assert!(!resolve_resizable(
            &cache,
            || panic!("cached resizable state must not re-probe AX"),
            || panic!("cached resizable state must not re-check fullscreen"),
        ));

        // Normal resizable window caches `true` without checking fullscreen.
        let resizable_cache = OnceLock::new();
        assert!(resolve_resizable(
            &resizable_cache,
            || Ok(true),
            || panic!("is_full_screen must not be queried when AXSize is settable"),
        ));
        assert_eq!(resizable_cache.get(), Some(&true));
        assert!(resolve_resizable(
            &resizable_cache,
            || panic!("cached resizable state must not re-probe AX"),
            || panic!("cached resizable state must not re-check fullscreen"),
        ));
    }

    #[test]
    fn enhanced_ui_read_errors_are_retried_without_acquiring() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let read_error = acquire_enhanced_ui(
            state.clone(),
            1,
            || Err(Error::Generic("transient AX read failure".into())),
            || panic!("a failed read must not disable the flag"),
            never_restore,
        );
        assert!(read_error.is_err());
        {
            let state = state.lock().unwrap();
            assert!(!state.unsupported);
            assert!(state.off_until.is_none());
            assert!(!state.restore_pending);
            assert_eq!(state.active_operations, 0);
        }
        let enabled = Arc::new(AtomicBool::new(true));
        let restorations = Arc::new(AtomicUsize::new(0));
        let (_, guard) = acquire_enhanced_ui(
            state.clone(),
            1,
            || Ok(Enabled),
            || Ok(()),
            restorer(&enabled, &restorations),
        )
        .unwrap();
        drop(guard.unwrap());
        flush(&state).unwrap();
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    #[test]
    fn enhanced_ui_failed_disable_still_restores_possible_side_effects() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let restorations = Arc::new(AtomicUsize::new(0));
        let (_, guard) = acquire_enhanced_ui(
            state.clone(),
            1,
            || read(&enabled),
            || {
                enabled.store(false, Ordering::Relaxed);
                Err(Error::Generic(
                    "setter changed state but returned -25208".into(),
                ))
            },
            restorer(&enabled, &restorations),
        )
        .unwrap();
        assert!(!enabled.load(Ordering::Relaxed));
        assert_eq!(state.lock().unwrap().active_operations, 1);
        drop(guard.unwrap());
        flush(&state).unwrap();
        assert!(enabled.load(Ordering::Relaxed));
        let state = state.lock().unwrap();
        assert_eq!(state.active_operations, 0);
        assert!(!state.restore_pending);
    }

    #[test]
    fn enhanced_ui_write_errors_use_readback_to_verify_actual_state() {
        for requested in [false, true] {
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("setter returned -25208".into())),
                    || Ok(requested),
                )
                .is_ok()
            );
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("write rejected".into())),
                    || Ok(!requested),
                )
                .is_err()
            );
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("write failed".into())),
                    || Err(Error::Generic("read also failed".into())),
                )
                .is_err()
            );
            assert!(
                verify_enhanced_ui_write(requested, Ok(()), || {
                    panic!("successful writes must not incur a readback round-trip")
                })
                .is_ok()
            );
        }
    }

    #[test]
    fn enhanced_ui_failed_restore_is_retried_without_caching_our_false() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = Arc::new(AtomicBool::new(true));
        let (_, first) = acquire_enhanced_ui(
            state.clone(),
            1,
            || Ok(Enabled),
            || disable(&enabled),
            || Box::new(|| Err(Error::Generic("transient AX restore failure".into()))),
        )
        .unwrap();
        drop(first.unwrap());
        assert!(flush(&state).is_err());
        {
            let state = state.lock().unwrap();
            assert_eq!(state.active_operations, 0);
            assert!(state.restore_pending);
            assert!(state.deferred_restore.is_none());
        }
        let restorations = Arc::new(AtomicUsize::new(0));
        let (_, retry) = acquire_enhanced_ui(
            state.clone(),
            1,
            || panic!("our own unrestored false must not be read or cached"),
            || Ok(()),
            restorer(&enabled, &restorations),
        )
        .unwrap();
        drop(retry.unwrap());
        flush(&state).unwrap();
        assert!(enabled.load(Ordering::Relaxed));
        let state = state.lock().unwrap();
        assert!(state.off_until.is_none());
        assert!(!state.restore_pending);
        assert_eq!(state.active_operations, 0);
    }

    #[test]
    fn stages_partially_applied_width_growth() {
        let previous = IRect::new(-400, 40, 400, 640);
        let actual = IRect::new(-400, 40, 2416, 640);

        assert_eq!(
            resize_staging_origin(previous, actual, 4112),
            Some(Origin::new(-1696, 40))
        );

        let nearly_complete = IRect::new(-2056, 40, 2016, 640);
        assert_eq!(
            resize_staging_origin(actual, nearly_complete, 4112),
            Some(Origin::new(-2096, 40))
        );
    }

    #[test]
    fn does_not_stage_fixed_size_or_completed_resizes() {
        let fixed = IRect::new(0, 40, 230, 448);
        assert_eq!(resize_staging_origin(fixed, fixed, 4112), None);

        let previous = IRect::new(0, 40, 800, 640);
        let completed = IRect::new(0, 40, 4112, 640);
        assert_eq!(resize_staging_origin(previous, completed, 4112), None);
    }

    #[test]
    fn raise_queue_focus_supersedes_earlier_focus_and_preserves_ordered_z_order() {
        let mut queue = RaiseQueue::default();

        // Rapid focus raises coalesce to the latest target.
        queue.push_focus(10);
        queue.push_focus(20);
        queue.push_focus(30);
        assert_eq!(queue.pop(), Some(30));
        assert_eq!(queue.pop(), None);

        // Ordered raises stay FIFO, and a trailing focus raise finishes on top
        // while superseding any earlier queued focus raise.
        queue.push_ordered(1);
        queue.push_focus(10);
        queue.push_ordered(2);
        queue.push_focus(20);
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(20));
        assert_eq!(queue.pop(), None);

        // Saturated ordered raises drop oldest ordered entries without dropping
        // the pending focus raise.
        queue.push_focus(999);
        for id in 0..(MAX_ORDERED_RAISES + 5) {
            queue.push_ordered(id);
        }
        let mut drained = Vec::new();
        while let Some(item) = queue.pop() {
            drained.push(item);
        }
        assert_eq!(drained.len(), MAX_ORDERED_RAISES + 1);
        assert_eq!(drained[0], 999);
        assert_eq!(drained[1], 5);
        assert_eq!(*drained.last().unwrap(), MAX_ORDERED_RAISES + 4);
    }

    #[test]
    fn set_padding_shifts_cached_frame_by_padding_delta() {
        let os_rect = IRect::new(100, 50, 900, 650);
        let mut frame = os_rect;
        let (mut h, mut v) = (0, 0);

        apply_window_padding(&mut frame, &mut h, &mut v, WindowPadding::Horizontal(10));
        apply_window_padding(&mut frame, &mut h, &mut v, WindowPadding::Vertical(6));
        assert_eq!(frame, IRect::new(90, 44, 910, 656));
        assert_eq!((h, v), (10, 6));

        // Changing padding again preserves the underlying OS rect invariant.
        apply_window_padding(&mut frame, &mut h, &mut v, WindowPadding::Horizontal(4));
        apply_window_padding(&mut frame, &mut h, &mut v, WindowPadding::Vertical(0));
        assert_eq!(frame, IRect::new(96, 50, 904, 650));

        // Removing padding restores the exact OS rect.
        apply_window_padding(&mut frame, &mut h, &mut v, WindowPadding::Horizontal(0));
        assert_eq!(frame, os_rect);
    }

    #[test]
    fn enhanced_ui_periodic_restore_dispatches_off_caller_thread() {
        let pid: Pid = 175_012;
        let state = enhanced_ui_state(pid);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let caller_thread = thread::current().id();
        let ran_on_different_thread = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran_on_different_thread);
        {
            let mut locked = state.lock().unwrap();
            locked.restore_pending = true;
            locked.deferred_restore = Some((
                Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
                Box::new(move || {
                    flag.store(thread::current().id() != caller_thread, Ordering::Relaxed);
                    let _ = entered_tx.send(());
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    Ok(())
                }),
            ));
        }

        // Must return immediately without blocking on the slow restore callback.
        restore_deferred_enhanced_ui(false);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background task started restore");
        assert!(
            try_lock_recover(&state).is_none(),
            "background task must hold the PID lock across restoration"
        );
        // Calling again while in-flight must not spawn a duplicate or block.
        restore_deferred_enhanced_ui(false);

        let _ = release_tx.send(());
        // Wait for the background task to finish and clear `restore_in_flight`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(locked) = state.try_lock()
                && !locked.restore_in_flight
                && locked.deferred_restore.is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        {
            let locked = state.lock().unwrap();
            assert!(!locked.restore_in_flight);
            assert!(!locked.restore_pending);
            assert!(locked.deferred_restore.is_none());
        }
        assert!(ran_on_different_thread.load(Ordering::Relaxed));
        forget_enhanced_ui_state(pid);
    }
}

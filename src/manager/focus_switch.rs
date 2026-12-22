//! Hands focus from one window of an app to another without holding the main
//! thread.
//!
//! Focusing another window of the focused app without raising it takes two
//! `SkyLight` events: the first tells the app its focused window lost focus,
//! the second that the new window gained it. Some apps get confused when both
//! arrive at once, so the second waits [`SAME_APP_DELAY`]. Sleeping through
//! that wait on the main thread also held the `CGEventTap` and every system,
//! once per focus change. A worker thread now sends the second event, and any
//! newer focus request from Paneru drops one still waiting, so a late
//! activation cannot undo it.

use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use super::skylight::{_SLPSSetFrontProcessWithOptions, SLPSPostEventRecordTo};
use crate::platform::{ProcessSerialNumber, WinID, macos_major_version};

/// How long an app gets between losing its focused window and gaining the
/// next one.
const SAME_APP_DELAY: Duration = Duration::from_millis(20);

// const CPS_ALL_WINDOWS: u32 = 0x100;
const CPS_USER_GENERATED: u32 = 0x200;
// const CPS_NO_WINDOWS: u32 = 0x400;

const ACTIVATE: u8 = 0x01;
const DEACTIVATE: u8 = 0x02;

static FOCUS_SWITCHER: LazyLock<FocusSwitcher<SkyLight>> =
    LazyLock::new(|| FocusSwitcher::spawn(SkyLight, SAME_APP_DELAY));

/// Fronts `psn` with `window_id` as its key window at once, dropping a
/// same-app activation that is still waiting.
pub(super) fn focus(psn: ProcessSerialNumber, window_id: WinID) {
    FOCUS_SWITCHER.focus(psn, window_id);
}

/// Moves focus from `from` to `to`, two windows of `psn`, without raising
/// `to`. Returns before `to` is activated.
pub(super) fn focus_within_app(psn: ProcessSerialNumber, from: WinID, to: WinID) {
    FOCUS_SWITCHER.focus_within_app(psn, from, to);
}

/// The `SkyLight` calls, kept apart so tests can record them.
trait FocusSink: Send + Sync + 'static {
    fn post(&self, psn: ProcessSerialNumber, event: &[u8; 0xf8]);
    /// Fronts the process with `window_id` as its key window.
    fn front(&self, psn: ProcessSerialNumber, window_id: WinID);
}

struct SkyLight;

impl FocusSink for SkyLight {
    fn post(&self, psn: ProcessSerialNumber, event: &[u8; 0xf8]) {
        unsafe { SLPSPostEventRecordTo(&psn, event.as_ptr().cast()) };
    }

    fn front(&self, psn: ProcessSerialNumber, window_id: WinID) {
        unsafe { _SLPSSetFrontProcessWithOptions(&psn, window_id, CPS_USER_GENERATED) };
        make_key_window(self, psn, window_id);
    }
}

/// Makes `window_id` the key window of its app by sending synthesized events.
fn make_key_window(sink: &impl FocusSink, psn: ProcessSerialNumber, window_id: WinID) {
    // Reason: On macOS 14 (Sonoma), CGSEncodeEventRecord serializes the raw event
    // buffer via NSKeyedArchiver, misinterpreting 0xFF fill as an ObjC class pointer,
    // causing SIGABRT. See https://github.com/karinushka/paneru/issues/123
    if macos_major_version() == 14 {
        debug!("make_key_window: skipped on macOS 14 (Sonoma) to prevent crash");
        return;
    }
    let mut event_bytes = [0u8; 0xf8];
    event_bytes[0x04] = 0xf8;
    event_bytes[0x3a] = 0x10;
    event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
    event_bytes[0x20..0x30].fill(0xff);

    event_bytes[0x08] = 0x01;
    sink.post(psn, &event_bytes);

    event_bytes[0x08] = 0x02;
    sink.post(psn, &event_bytes);
}

/// The event that tells an app `window_id` lost or gained focus.
fn window_focus_event(window_id: WinID, action: u8) -> [u8; 0xf8] {
    let mut event_bytes = [0u8; 0xf8];
    event_bytes[0x04] = 0xf8;
    event_bytes[0x08] = 0x0d;
    event_bytes[0x8a] = action;
    event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
    event_bytes
}

#[derive(Clone, Copy)]
struct Activation {
    psn: ProcessSerialNumber,
    window_id: WinID,
    due: Instant,
}

#[derive(Default)]
struct State {
    waiting: Option<Activation>,
    closed: bool,
}

/// Every `SkyLight` focus call is made while holding `state`, so the worker
/// cannot activate a window after a newer request has been sent.
struct Shared<S> {
    state: Mutex<State>,
    wake: Condvar,
    sink: S,
    delay: Duration,
}

impl<S: FocusSink> Shared<S> {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn activate(&self, psn: ProcessSerialNumber, window_id: WinID) {
        self.sink
            .post(psn, &window_focus_event(window_id, ACTIVATE));
        self.sink.front(psn, window_id);
    }

    fn run(&self) {
        let mut state = self.lock();
        while !state.closed {
            let Some(activation) = state.waiting else {
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let left = activation.due.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.waiting = None;
                self.activate(activation.psn, activation.window_id);
            } else {
                state = self
                    .wake
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

struct FocusSwitcher<S: FocusSink> {
    shared: Arc<Shared<S>>,
    /// False when the worker could not start, so the wait happens inline.
    threaded: bool,
}

impl<S: FocusSink> FocusSwitcher<S> {
    fn spawn(sink: S, delay: Duration) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Condvar::new(),
            sink,
            delay,
        });
        let worker = Arc::clone(&shared);
        let threaded = thread::Builder::new()
            .name("paneru-focus".to_string())
            .spawn(move || worker.run())
            .inspect_err(|err| {
                warn!("failed to spawn paneru-focus worker; switching focus inline: {err}");
            })
            .is_ok();
        Self { shared, threaded }
    }

    fn focus(&self, psn: ProcessSerialNumber, window_id: WinID) {
        let mut state = self.shared.lock();
        if state.waiting.take().is_some() {
            debug!("dropping a same-app activation for a newer focus");
        }
        self.shared.sink.front(psn, window_id);
    }

    fn focus_within_app(&self, psn: ProcessSerialNumber, from: WinID, to: WinID) {
        let mut state = self.shared.lock();
        self.shared
            .sink
            .post(psn, &window_focus_event(from, DEACTIVATE));
        if self.threaded {
            state.waiting = Some(Activation {
                psn,
                window_id: to,
                due: Instant::now() + self.shared.delay,
            });
            self.shared.wake.notify_one();
        } else {
            thread::sleep(self.shared.delay);
            self.shared.activate(psn, to);
        }
    }
}

impl<S: FocusSink> Drop for FocusSwitcher<S> {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Deactivate(WinID),
        Activate(WinID),
        Front(WinID),
    }

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Call>>>);

    impl Recorder {
        fn calls(&self) -> Vec<Call> {
            self.0.lock().unwrap().clone()
        }

        /// Waits up to five seconds for `count` calls.
        fn wait_for(&self, count: usize) -> Vec<Call> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.calls().len() < count && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            self.calls()
        }
    }

    impl FocusSink for Recorder {
        fn post(&self, _: ProcessSerialNumber, event: &[u8; 0xf8]) {
            let window_id = WinID::from_ne_bytes(event[0x3c..0x40].try_into().unwrap());
            let call = match event[0x8a] {
                ACTIVATE => Call::Activate(window_id),
                DEACTIVATE => Call::Deactivate(window_id),
                _ => return,
            };
            self.0.lock().unwrap().push(call);
        }

        fn front(&self, _: ProcessSerialNumber, window_id: WinID) {
            self.0.lock().unwrap().push(Call::Front(window_id));
        }
    }

    const PSN: ProcessSerialNumber = ProcessSerialNumber { high: 0, low: 1 };

    #[test]
    fn same_app_focus_returns_before_the_delay() {
        let recorder = Recorder::default();
        let switcher = FocusSwitcher::spawn(recorder.clone(), Duration::from_secs(10));
        let started = Instant::now();
        switcher.focus_within_app(PSN, 1, 2);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(recorder.calls(), [Call::Deactivate(1)]);
    }

    #[test]
    fn same_app_activation_follows_after_the_delay() {
        let recorder = Recorder::default();
        let delay = Duration::from_millis(20);
        let switcher = FocusSwitcher::spawn(recorder.clone(), delay);
        let started = Instant::now();
        switcher.focus_within_app(PSN, 1, 2);
        assert_eq!(
            recorder.wait_for(3),
            [Call::Deactivate(1), Call::Activate(2), Call::Front(2)]
        );
        assert!(started.elapsed() >= delay);
    }

    #[test]
    fn newer_focus_drops_a_waiting_activation() {
        let recorder = Recorder::default();
        let switcher = FocusSwitcher::spawn(recorder.clone(), Duration::from_millis(50));
        switcher.focus_within_app(PSN, 1, 2);
        switcher.focus(PSN, 3);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(recorder.calls(), [Call::Deactivate(1), Call::Front(3)]);
    }

    #[test]
    fn newer_same_app_switch_replaces_a_waiting_activation() {
        let recorder = Recorder::default();
        let switcher = FocusSwitcher::spawn(recorder.clone(), Duration::from_millis(50));
        switcher.focus_within_app(PSN, 1, 2);
        switcher.focus_within_app(PSN, 1, 3);
        assert_eq!(
            recorder.wait_for(4),
            [
                Call::Deactivate(1),
                Call::Deactivate(1),
                Call::Activate(3),
                Call::Front(3)
            ]
        );
        thread::sleep(Duration::from_millis(150));
        assert_eq!(recorder.calls().len(), 4);
    }
}

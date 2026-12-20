//! Carries window moves to their apps.
//!
//! An accessibility write waits for the app's main thread, so a frame that
//! writes every moved window waits for the slowest app. Systems instead hand
//! each move to the [`PositionWriter`] and go on.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use bevy::ecs::resource::Resource;
use derive_more::with_trait::Deref;
use tracing::{debug, warn};

use crate::platform::{EventLoopWaker, Pid, WinID};

/// What came of asking an app to move a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The app answered, even if it refused.
    Answered,
    /// The app did not answer in time, and may never apply the move.
    TimedOut,
}

/// One move of one window, ready to run on any thread.
pub struct PositionWrite(Box<dyn Fn() -> WriteOutcome + Send>);

impl PositionWrite {
    pub fn new(write: impl Fn() -> WriteOutcome + Send + 'static) -> Self {
        Self(Box::new(write))
    }

    pub fn run(&self) -> WriteOutcome {
        objc2::rc::autoreleasepool(|_| (self.0)())
    }
}

pub trait PositionWriterApi: Send + Sync {
    /// Takes a move for `window_id`, replacing one that has not started yet.
    fn queue(&self, pid: Pid, window_id: WinID, write: PositionWrite);
    /// Whether a move of the window is waiting or being written.
    fn is_pending(&self, pid: Pid, window_id: WinID) -> bool;
    /// Drops the moves that have not started, takes no more, and waits up to
    /// `wait` for the ones being written.
    fn close(&self, wait: Duration);
}

#[derive(Deref, Resource)]
pub struct PositionWriter(pub Box<dyn PositionWriterApi>);

/// Writes each move before `queue` returns, which keeps tests deterministic.
#[cfg(test)]
pub struct InlineWriter;

#[cfg(test)]
impl PositionWriterApi for InlineWriter {
    fn queue(&self, _: Pid, _: WinID, write: PositionWrite) {
        write.run();
    }

    fn is_pending(&self, _: Pid, _: WinID) -> bool {
        false
    }

    fn close(&self, _: Duration) {}
}

/// How long an app's thread waits for another move before it exits. Outlasts
/// the pauses within one animation or scroll.
const WORKER_LINGER: Duration = Duration::from_secs(1);

/// Writes each app's moves on a thread of its own, so a slow app holds up
/// nothing but its own windows. The thread starts with the app's first move
/// and exits when no more come.
pub struct ThreadedWriter {
    shared: Arc<Shared>,
    linger: Duration,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Signalled whenever a write finishes, for [`ThreadedWriter::close`].
    finished: Condvar,
    /// Wakes the main event loop once a window has no pending writes left,
    /// so `settle_position_writes` runs without spinning `CVDisplayLink`.
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct State {
    /// The apps with a running thread. An entry is added and removed under
    /// the lock that guards its queue, so a move can not be left behind with
    /// a thread that has decided to exit.
    apps: HashMap<Pid, AppQueue>,
    closed: bool,
}

#[derive(Default)]
struct AppQueue {
    /// At most one move per window, in the order the windows first asked.
    waiting: VecDeque<QueuedWrite>,
    writing: Option<WinID>,
    wake: Arc<Condvar>,
}

struct QueuedWrite {
    window_id: WinID,
    write: PositionWrite,
    is_retry: bool,
}

impl AppQueue {
    fn push(&mut self, window_id: WinID, write: PositionWrite) {
        let queued = QueuedWrite {
            window_id,
            write,
            is_retry: false,
        };
        match self.waiting_for(window_id) {
            Some(index) => self.waiting[index] = queued,
            None => self.waiting.push_back(queued),
        }
        self.wake.notify_one();
    }

    fn waiting_for(&self, window_id: WinID) -> Option<usize> {
        self.waiting
            .iter()
            .position(|queued| queued.window_id == window_id)
    }
}

impl Default for ThreadedWriter {
    fn default() -> Self {
        Self {
            shared: Arc::default(),
            linger: WORKER_LINGER,
        }
    }
}

impl ThreadedWriter {
    #[cfg(test)]
    fn new(linger: Duration) -> Self {
        Self {
            shared: Arc::default(),
            linger,
        }
    }

    /// Creates a writer that wakes `waker` whenever a window's pending writes
    /// finish, so the main loop can sleep instead of polling while slow apps
    /// drain their queues.
    pub fn with_waker(waker: Arc<EventLoopWaker>) -> Self {
        Self::with_wake(WORKER_LINGER, move || waker.wake())
    }

    fn with_wake(linger: Duration, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                finished: Condvar::new(),
                wake: Some(Arc::new(wake)),
            }),
            linger,
        }
    }
}

impl Drop for ThreadedWriter {
    fn drop(&mut self) {
        self.close(Duration::ZERO);
    }
}

impl PositionWriterApi for ThreadedWriter {
    fn queue(&self, pid: Pid, window_id: WinID, write: PositionWrite) {
        let mut state = self.shared.lock();
        if state.closed {
            return;
        }
        if let Some(app) = state.apps.get_mut(&pid) {
            app.push(window_id, write);
            return;
        }

        // Register the app queue before releasing the lock so concurrent
        // `queue`/`is_pending`/`close` calls see it while the OS spawns the
        // worker thread without holding the global mutex across pthread creation.
        let mut queue = AppQueue::default();
        queue.push(window_id, write);
        state.apps.insert(pid, queue);
        drop(state);

        let shared = Arc::clone(&self.shared);
        let linger = self.linger;
        let spawned = thread::Builder::new()
            .name(format!("paneru-ax-move-{pid}"))
            .spawn(move || shared.drain(pid, linger));
        if let Err(err) = spawned {
            warn!(
                pid,
                "no thread for the app's moves, writing in place: {err}"
            );
            let pending = self
                .shared
                .lock()
                .apps
                .remove(&pid)
                .map(|app| app.waiting)
                .unwrap_or_default();
            for queued in pending {
                queued.write.run();
            }
        }
    }

    fn is_pending(&self, pid: Pid, window_id: WinID) -> bool {
        self.shared.lock().apps.get(&pid).is_some_and(|app| {
            app.writing == Some(window_id) || app.waiting_for(window_id).is_some()
        })
    }

    fn close(&self, wait: Duration) {
        let mut state = self.shared.lock();
        state.closed = true;
        for app in state.apps.values_mut() {
            app.waiting.clear();
            app.wake.notify_one();
        }
        let is_writing = |state: &mut State| state.apps.values().any(|app| app.writing.is_some());
        let (state, _) = self
            .shared
            .finished
            .wait_timeout_while(state, wait, is_writing)
            .unwrap_or_else(PoisonError::into_inner);
        for (pid, app) in &state.apps {
            if let Some(window_id) = app.writing {
                warn!(
                    pid,
                    window_id, "gave up waiting for the app to move a window"
                );
            }
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the moves of one app until none have come for `linger`.
    fn drain(&self, pid: Pid, linger: Duration) {
        let mut state = self.lock();
        while let Some(app) = state.apps.get_mut(&pid) {
            let Some(queued) = app.waiting.pop_front() else {
                let wake = Arc::clone(&app.wake);
                let is_idle = |state: &mut State| {
                    !state.closed
                        && state
                            .apps
                            .get(&pid)
                            .is_some_and(|app| app.waiting.is_empty())
                };
                state = wake
                    .wait_timeout_while(state, linger, is_idle)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                if state.closed || is_idle(&mut state) {
                    state.apps.remove(&pid);
                }
                continue;
            };
            app.writing = Some(queued.window_id);
            drop(state);

            let outcome = queued.write.run();

            state = self.lock();
            let closed = state.closed;
            let mut window_settled = false;
            if let Some(app) = state.apps.get_mut(&pid) {
                app.writing = None;
                if outcome == WriteOutcome::TimedOut {
                    debug!(
                        pid,
                        window_id = queued.window_id,
                        is_retry = queued.is_retry,
                        "the app did not answer a move in time"
                    );
                    // Behind its other windows, and only if nothing newer
                    // has been asked for.
                    if !queued.is_retry && !closed && app.waiting_for(queued.window_id).is_none() {
                        app.waiting.push_back(QueuedWrite {
                            is_retry: true,
                            ..queued
                        });
                    }
                }
                window_settled = !closed && app.waiting_for(queued.window_id).is_none();
            }
            self.finished.notify_all();
            if window_settled && let Some(wake) = &self.wake {
                drop(state);
                wake();
                state = self.lock();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use super::*;

    const BUSY: Pid = 1;
    const OTHER: Pid = 2;
    /// Only ever waited out by a failing test.
    const TOO_LONG: Duration = Duration::from_secs(10);

    /// An app that stays in each write until the test answers it.
    struct App {
        started: (Sender<i32>, Receiver<i32>),
        answers: Sender<WriteOutcome>,
        answer: Arc<Mutex<Receiver<WriteOutcome>>>,
    }

    impl App {
        fn new() -> Self {
            let (answers, answer) = channel();
            Self {
                started: channel(),
                answers,
                answer: Arc::new(Mutex::new(answer)),
            }
        }

        /// A write to `x`.
        fn write(&self, x: i32) -> PositionWrite {
            let started = self.started.0.clone();
            let answer = Arc::clone(&self.answer);
            PositionWrite::new(move || {
                started.send(x).unwrap();
                // The sender is gone once the test is over.
                answer
                    .lock()
                    .unwrap()
                    .recv()
                    .unwrap_or(WriteOutcome::Answered)
            })
        }

        /// Waits for the next write to start, and tells where it goes.
        fn started(&self) -> i32 {
            self.started.1.recv_timeout(TOO_LONG).expect("a write")
        }

        fn answer(&self, outcome: WriteOutcome) {
            self.answers.send(outcome).unwrap();
        }
    }

    impl ThreadedWriter {
        /// Waits until the threads of every app have exited.
        fn wait_for_exit(&self) {
            while !self.shared.lock().apps.is_empty() {
                thread::yield_now();
            }
        }

        /// Waits until no write of `pid` is running or waiting.
        fn wait_for_rest(&self, pid: Pid) {
            let resting = |state: &mut State| {
                state
                    .apps
                    .get(&pid)
                    .is_some_and(|app| app.writing.is_some() || !app.waiting.is_empty())
            };
            let state = self.shared.lock();
            let (_state, timeout) = self
                .shared
                .finished
                .wait_timeout_while(state, TOO_LONG, resting)
                .unwrap();
            assert!(!timeout.timed_out());
        }
    }

    #[test]
    fn only_the_newest_waiting_move_of_a_window_is_written() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, app.write(1));
        assert_eq!(app.started(), 1);

        writer.queue(BUSY, 10, app.write(2));
        writer.queue(BUSY, 11, app.write(100));
        writer.queue(BUSY, 10, app.write(3));
        writer.queue(BUSY, 10, app.write(4));
        for _ in 0..3 {
            app.answer(WriteOutcome::Answered);
        }

        assert_eq!(app.started(), 4, "a replaced move keeps its turn");
        assert_eq!(app.started(), 100);
        writer.wait_for_rest(BUSY);
        assert!(app.started.1.try_recv().is_err());
    }

    #[test]
    fn a_busy_app_does_not_hold_up_another() {
        let busy = App::new();
        let other = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, busy.write(1));
        assert_eq!(busy.started(), 1);

        other.answer(WriteOutcome::Answered);
        writer.queue(OTHER, 20, other.write(2));
        assert_eq!(other.started(), 2);
        writer.wait_for_rest(OTHER);

        assert!(writer.is_pending(BUSY, 10));
        assert!(!writer.is_pending(OTHER, 20));
    }

    #[test]
    fn a_window_is_pending_while_its_move_waits_or_runs() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, app.write(1));
        writer.queue(BUSY, 11, app.write(2));
        app.started();
        assert!(writer.is_pending(BUSY, 10));
        assert!(writer.is_pending(BUSY, 11));

        app.answer(WriteOutcome::Answered);
        app.started();
        assert!(!writer.is_pending(BUSY, 10));
        assert!(writer.is_pending(BUSY, 11));

        app.answer(WriteOutcome::Answered);
        writer.wait_for_rest(BUSY);
        assert!(!writer.is_pending(BUSY, 11));
    }

    #[test]
    fn a_move_that_times_out_is_retried_once_after_the_other_windows() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, app.write(1));
        assert_eq!(app.started(), 1);
        writer.queue(BUSY, 11, app.write(2));

        app.answer(WriteOutcome::TimedOut);
        assert_eq!(app.started(), 2);
        assert!(writer.is_pending(BUSY, 10), "the retry is still to come");
        app.answer(WriteOutcome::Answered);
        assert_eq!(app.started(), 1);
        app.answer(WriteOutcome::TimedOut);

        writer.wait_for_rest(BUSY);
        assert!(app.started.1.try_recv().is_err());
        assert!(!writer.is_pending(BUSY, 10));
    }

    #[test]
    fn a_move_that_times_out_gives_way_to_a_newer_one() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, app.write(1));
        app.started();
        writer.queue(BUSY, 10, app.write(2));
        app.answer(WriteOutcome::TimedOut);
        assert_eq!(app.started(), 2);
        app.answer(WriteOutcome::Answered);

        writer.wait_for_rest(BUSY);
        assert!(app.started.1.try_recv().is_err());
    }

    #[test]
    fn an_idle_thread_exits_and_the_next_move_starts_another() {
        let app = App::new();
        let writer = ThreadedWriter::new(Duration::ZERO);
        for x in 1..=3 {
            app.answer(WriteOutcome::Answered);
            writer.queue(BUSY, 10, app.write(x));
            assert_eq!(app.started(), x);
            writer.wait_for_exit();
        }
    }

    #[test]
    fn closing_lets_a_running_move_finish_and_drops_the_rest() {
        let app = App::new();
        let writer = Arc::new(ThreadedWriter::default());
        writer.queue(BUSY, 10, app.write(1));
        writer.queue(BUSY, 11, app.write(2));
        app.started();

        let closing = {
            let writer = Arc::clone(&writer);
            thread::spawn(move || writer.close(TOO_LONG))
        };
        while !writer.shared.lock().closed {
            thread::yield_now();
        }
        // A timeout now must not bring the move back.
        app.answer(WriteOutcome::TimedOut);
        closing.join().unwrap();

        writer.queue(BUSY, 10, app.write(3));
        assert!(!writer.is_pending(BUSY, 10));
        assert!(!writer.is_pending(BUSY, 11));
        writer.wait_for_exit();
        assert!(app.started.1.try_recv().is_err());
    }

    #[test]
    fn closing_gives_up_on_an_app_that_never_answers() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        writer.queue(BUSY, 10, app.write(1));
        app.started();

        writer.close(Duration::from_millis(1));

        assert!(writer.is_pending(BUSY, 10), "the move never finished");
    }

    #[test]
    fn waker_fires_only_when_a_window_has_no_more_pending_writes() {
        let app = App::new();
        let (woke_tx, woke_rx) = channel();
        let writer = ThreadedWriter::with_wake(WORKER_LINGER, move || {
            let _ = woke_tx.send(());
        });

        writer.queue(BUSY, 10, app.write(1));
        assert_eq!(app.started(), 1);
        writer.queue(BUSY, 10, app.write(2));

        // Write 1 finishes, but write 2 is still waiting for window 10: no wake yet.
        app.answer(WriteOutcome::Answered);
        assert_eq!(app.started(), 2);
        assert!(woke_rx.try_recv().is_err());

        // Write 2 times out and schedules a retry for window 10: still no wake.
        app.answer(WriteOutcome::TimedOut);
        assert_eq!(app.started(), 2);
        assert!(woke_rx.try_recv().is_err());

        // Retry completes and window 10 settles: waker fires once.
        app.answer(WriteOutcome::Answered);
        woke_rx
            .recv_timeout(TOO_LONG)
            .expect("waker fires once window settles");
        writer.wait_for_rest(BUSY);
        assert!(woke_rx.try_recv().is_err());
    }

    #[test]
    fn dropping_writer_closes_idle_worker_threads() {
        let app = App::new();
        let writer = ThreadedWriter::default();
        let shared = Arc::clone(&writer.shared);
        app.answer(WriteOutcome::Answered);
        writer.queue(BUSY, 10, app.write(1));
        assert_eq!(app.started(), 1);
        writer.wait_for_rest(BUSY);

        drop(writer);
        let deadline = std::time::Instant::now() + TOO_LONG;
        while !shared.lock().apps.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker thread lingered after drop"
            );
            thread::yield_now();
        }
    }
}

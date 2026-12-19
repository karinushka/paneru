//! Carries window moves to their apps.
//!
//! An accessibility write waits for the app's main thread, so a frame that
//! writes every moved window waits for the slowest app. Systems instead hand
//! each move to the [`PositionWriter`] and go on.

use bevy::ecs::resource::Resource;
use derive_more::with_trait::Deref;

use crate::platform::{Pid, WinID};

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
}

#[derive(Deref, Resource)]
pub struct PositionWriter(pub Box<dyn PositionWriterApi>);

/// Writes each move before `queue` returns.
pub struct InlineWriter;

impl PositionWriterApi for InlineWriter {
    fn queue(&self, _: Pid, _: WinID, write: PositionWrite) {
        write.run();
    }

    fn is_pending(&self, _: Pid, _: WinID) -> bool {
        false
    }
}

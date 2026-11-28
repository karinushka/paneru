//! What the daemon and its clients say to each other.
//!
//! Every request is a [`Request`] and every answer a [`Response`]; these two
//! enums are the whole protocol and the wire encoding is generated from them.
//!
//! Values travel as `MessagePack` with named struct fields. JSON is still what
//! `paneru query` prints to a terminal, but it is not what the two processes
//! speak to each other.

use async_mach_ports::Result;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use async_mach_ports::{Codec, Error, RecvPort, SendPort};

/// The Mach service name the daemon publishes and clients look up.
///
/// Matches the launchd job's `Label` and its `MachServices` key, which is what
/// lets a service-started daemon check in with a port launchd already holds
/// rather than registering one of its own.
pub const SERVICE_NAME: &str = "com.github.karinushka.paneru";

/// The environment variable that overrides [`SERVICE_NAME`], so a development
/// build can run beside an installed one.
pub const SERVICE_ENV: &str = "PANERU_MACH_SERVICE";

/// The service name to use, honouring [`SERVICE_ENV`].
#[must_use]
pub fn service_name() -> String {
    std::env::var(SERVICE_ENV).unwrap_or_else(|_| SERVICE_NAME.to_string())
}

/// The wire format: `MessagePack`, with struct fields written as names.
///
/// `rmp_serde::to_vec` would write a struct as a bare positional array, which
/// gives up everything this choice is for. `to_vec_named` is the whole point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessagePack;

impl async_mach_ports::Codec for MessagePack {
    fn encode<T: Serialize + ?Sized>(&self, value: &T) -> Result<Vec<u8>> {
        rmp_serde::to_vec_named(value).map_err(|_| Error::Encode)
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T> {
        rmp_serde::from_slice(bytes).map_err(|_| Error::Decode)
    }
}

/// The client end of the daemon's service.
pub type Sender<T> = async_mach_ports::Sender<T, MessagePack>;
/// The daemon end of its service, and the client end of an event subscription.
pub type Receiver<T> = async_mach_ports::Receiver<T, MessagePack>;
/// One value off the wire, with whatever channels the sender attached.
pub type Delivery<T> = async_mach_ports::Delivery<T, MessagePack>;
/// The one-shot answer to a request.
pub type Reply = async_mach_ports::Reply<MessagePack>;
/// A lasting channel to a client that asked for events.
pub type Subscriber = async_mach_ports::Subscriber<MessagePack>;

/// Connects to a service as a client.
///
/// # Errors
///
/// Returns [`Error::NotRunning`] when no daemon holds the name.
pub fn connect<T: Serialize>(service: &str) -> Result<Sender<T>> {
    async_mach_ports::Sender::connect(service, MessagePack)
}

/// Claims a service name as its server.
///
/// # Errors
///
/// Returns an error when the name is already held.
pub fn bind<T: DeserializeOwned>(service: &str) -> Result<Receiver<T>> {
    async_mach_ports::Receiver::bind(service, MessagePack)
}

use crate::types::commands::Command;
pub use crate::types::script_state::WriteOutcome;

use crate::types::script_state::ScriptStateWrite;
use crate::types::script_value::ScriptValue;
use crate::types::state::{
    ActiveState, DesktopState, QueryState, StateQueryKind, VirtualWorkspaceState, WindowState,
};
use crate::types::windowset::{LayoutOp, WindowSet};

/// Something a client asks the daemon to do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// Run a command — the same one a hotkey binds to. Fire-and-forget: the
    /// daemon applies it best-effort against the live world and a client that
    /// wants the result queries for it.
    Command(Command),
    /// Read part of the state document.
    Query(StateQueryKind),
    /// Read the window set — the same layout tree a `paneru.windows` handler is
    /// given inside the daemon, so a client script transforms an identical tree.
    WindowSet,
    /// Replay a transform's recorded operations against the live world.
    /// Fire-and-forget, for the same reason [`Request::Command`] is.
    WindowSetApply(Vec<LayoutOp>),
    /// Apply operations and answer with one [`OpOutcome`] per operation, in
    /// order, after processing the batch.
    Apply(Vec<LayoutOp>),
    /// Wait for the current layout motion to settle, up to two seconds.
    AwaitLayout,
    /// Read or write the script-state store.
    ScriptState(ScriptStateRequest),
    /// Ask for state events to be pushed as they happen.
    Subscribe,
    /// Let key presses that match a binding through to the frontmost app, for
    /// this many milliseconds from now; 0 ends it. For a client that takes the
    /// keys itself while it is up, as a switcher does: renewed while it lasts,
    /// it runs out by itself should the client die. Fire-and-forget.
    HoldKeys(u32),
    /// Move and resize windows at once rather than animating them, for this
    /// many milliseconds from now; 0 ends it. For a client that shows the
    /// layout itself over the windows, as an overview does: renewed while it
    /// lasts, it runs out by itself should the client die. Fire-and-forget.
    InstantMoves(u32),
    /// A sideways swipe that a client reads off the trackpad itself, keeping
    /// its frames from Paneru's own: each frame's step, summed over the
    /// fingers as Paneru's own tap sums it, and the fingers the swipe began
    /// with, which take the place of the configured ones whatever lands or
    /// lifts meanwhile; `fresh` on its first frame, as fingers landing are.
    /// The strip scrolls as under Paneru's own swipe, and glides on once the
    /// frames stop. Fire-and-forget, a frame at a time.
    ///
    /// With `velocity`, the client shapes the swipe itself: each step moves the
    /// strip by its `delta` alone, and the strip goes on at `velocity`, in
    /// steps a second, rather than at a speed Paneru makes of the steps; 0
    /// while the fingers rest. With `decay` too, the fingers have lifted: the
    /// strip glides on from `velocity` at once, slowing by `decay` a second
    /// rather than by the configured deceleration, and comes to rest as a
    /// swipe does.
    Swipe {
        delta: f64,
        fingers: u8,
        fresh: bool,
        #[serde(default)]
        velocity: Option<f64>,
        #[serde(default)]
        decay: Option<f64>,
    },
}

/// What a client wants of the script-state store.
///
/// Lives here rather than in `script_state` because it is a *protocol* shape —
/// the store itself has no notion of a request, only of a write.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScriptStateRequest {
    Get { key: String },
    Write(ScriptStateWrite),
}

/// What the daemon says back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Query(QueryPayload),
    WindowSet(Box<WindowSet>),
    ScriptState(ScriptStateResponse),
    /// The answer to [`Request::Apply`]: one outcome per operation.
    Applied(Vec<OpOutcome>),
    LayoutWaitComplete,
    /// The request could not be answered. Carries the message a client should
    /// show.
    Error(String),
}

/// The result of processing one operation in a layout batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpOutcome {
    Applied,
    /// Not applied; carries the reason a client may show.
    Refused(String),
}

/// The answer to a [`Request::Query`], one variant per [`StateQueryKind`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum QueryPayload {
    State(Box<QueryState>),
    VirtualWorkspaces(Vec<VirtualWorkspaceState>),
    Desktops(Vec<DesktopState>),
    Active(Box<ActiveState>),
    OnScreen(Vec<WindowState>),
}

impl QueryPayload {
    /// Renders as JSON, for the CLI and for a Lua client that wants a table.
    ///
    /// # Errors
    ///
    /// If serialization fails, which should not happen barring a bug in one of
    /// these types' `Serialize` impls.
    pub fn to_json(&self) -> serde_json::Result<serde_json::Value> {
        match self {
            Self::State(state) => serde_json::to_value(state),
            Self::VirtualWorkspaces(rows) => serde_json::to_value(rows),
            Self::Desktops(desktops) => serde_json::to_value(desktops),
            Self::Active(active) => serde_json::to_value(active),
            Self::OnScreen(windows) => serde_json::to_value(windows),
        }
    }
}

/// The answer to a [`ScriptStateRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScriptStateResponse {
    /// What the key holds, `None` when it holds nothing.
    Value(Option<ScriptValue>),
    /// What became of a write.
    Write(WriteOutcome),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::commands::{Command, Direction, Operation};
    use crate::types::state::Frame;
    use std::sync::Arc;

    fn round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let bytes = MessagePack.encode(value).expect("encodes");
        let decoded: T = MessagePack.decode(&bytes).expect("decodes");
        assert_eq!(&decoded, value);
    }

    #[test]
    fn every_request_survives_the_wire() {
        round_trip(&Request::Command(Command::Window(Operation::Focus(
            Direction::East,
        ))));
        round_trip(&Request::Apply(vec![LayoutOp::Focus(7)]));
        round_trip(&Request::AwaitLayout);
        round_trip(&Response::LayoutWaitComplete);
        round_trip(&Request::Query(StateQueryKind::Active));
        round_trip(&Request::Query(StateQueryKind::Desktops));
        round_trip(&Request::WindowSet);
        round_trip(&Request::WindowSetApply(vec![LayoutOp::Focus(7)]));
        round_trip(&Request::Apply(Vec::new()));
        round_trip(&Request::Apply(vec![LayoutOp::Focus(7)]));
        round_trip(&Request::WindowSetApply(vec![LayoutOp::Place {
            window: 7,
            space: 123,
            workspace: 2,
            index: Some(0),
            onto: None,
        }]));
        round_trip(&Request::Subscribe);
        round_trip(&Request::HoldKeys(600));
        round_trip(&Request::InstantMoves(600));
        round_trip(&Request::Swipe {
            delta: -0.0125,
            fingers: 3,
            fresh: true,
            velocity: None,
            decay: None,
        });
        round_trip(&Request::Swipe {
            delta: 0.0,
            fingers: 3,
            fresh: false,
            velocity: Some(-1.5),
            decay: Some(2.5),
        });
        round_trip(&Request::ScriptState(ScriptStateRequest::Get {
            key: "pads.term".to_string(),
        }));
        round_trip(&Request::ScriptState(ScriptStateRequest::Write(
            ScriptStateWrite::set("count".to_string(), ScriptValue::Int(7)),
        )));
    }

    #[test]
    fn every_response_survives_the_wire() {
        round_trip(&Response::Query(QueryPayload::Active(Box::default())));
        round_trip(&Response::Query(
            QueryPayload::VirtualWorkspaces(Vec::new()),
        ));
        round_trip(&Response::Query(QueryPayload::Desktops(Vec::new())));
        round_trip(&Response::Query(QueryPayload::OnScreen(Vec::new())));
        round_trip(&Response::ScriptState(ScriptStateResponse::Value(Some(
            ScriptValue::Str("hello".to_string()),
        ))));
        round_trip(&Response::ScriptState(ScriptStateResponse::Write(
            WriteOutcome::Applied { changed: true },
        )));
        round_trip(&Response::Applied(Vec::new()));
        round_trip(&Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window is gone".to_string()),
        ]));
        round_trip(&Response::Error("no such window".to_string()));
        round_trip(&Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window 7 is gone".to_string()),
        ]));
    }

    /// The layout tree is the largest thing that crosses the wire, and the one
    /// a client actually transforms, so it gets its own round trip.
    #[test]
    fn the_window_set_survives_the_wire() {
        use crate::types::windowset::{ColumnSet, DisplaySet, WindowRec, WorkspaceSet};

        let window = |id| WindowRec {
            id,
            app_name: "Test App".to_string(),
            bundle_id: "com.example.test".to_string(),
            title: format!("Window {id}"),
            role: Some("AXWindow".to_string()),
            subrole: Some("AXStandardWindow".to_string()),
            frame: Some(Frame {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            }),
            floating: false,
            managed: true,
            visible: true,
            focused: id == 1,
        };
        let set = WindowSet::new(
            vec![DisplaySet {
                id: 1,
                frame: Frame {
                    x: 0,
                    y: 0,
                    width: 1024,
                    height: 768,
                },
                active: true,
                workspaces: Arc::new(vec![WorkspaceSet {
                    number: 1,
                    native_id: 10,
                    active: true,
                    columns: Arc::new(vec![
                        ColumnSet::single(window(1), 0.5),
                        ColumnSet::single(window(2), 0.5),
                    ]),
                    floating: Arc::new(Vec::new()),
                }]),
            }],
            Some(1),
        );

        let bytes = MessagePack
            .encode(&Response::WindowSet(Box::new(set)))
            .expect("encodes");
        let Response::WindowSet(decoded) = MessagePack.decode(&bytes).expect("decodes") else {
            panic!("expected a window set");
        };

        assert_eq!(decoded.focused(), Some(1));
        assert_eq!(decoded.east(1), Some(2));
        // Ops are deliberately not carried: a set off the wire is one nothing
        // has been asked of yet.
        assert_eq!(decoded.ops(), []);
    }

    #[test]
    fn a_request_is_small() {
        let bytes = MessagePack
            .encode(&Request::Query(StateQueryKind::Active))
            .expect("encodes");
        assert!(
            bytes.len() <= 32,
            "a query request took {} bytes",
            bytes.len()
        );
    }
}

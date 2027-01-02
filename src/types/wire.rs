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

/// `BOOTSTRAP_NOT_PRIVILEGED` from `<servers/bootstrap.h>`.
///
/// `async_mach_ports` does not name this status, so it surfaces as
/// `Error::Mach(1100)` (`0x0000044c`).
pub const BOOTSTRAP_NOT_PRIVILEGED: i32 = 1100;

/// Formats a client connection error into an actionable message.
#[must_use]
pub fn connect_error_message(err: &Error) -> String {
    match err {
        Error::NotRunning => "paneru is not running".to_string(),
        Error::Mach(BOOTSTRAP_NOT_PRIVILEGED) => format!(
            "Mach service lookup denied ({err}: BOOTSTRAP_NOT_PRIVILEGED). \
             The calling process may be sandboxed or in a different launchd session, \
             or the launch agent plist may be outdated (try `paneru reinstall`)."
        ),
        other => other.to_string(),
    }
}

/// Formats a daemon bind error into an actionable message.
#[must_use]
pub fn bind_error_message(err: &Error) -> String {
    match err {
        Error::AlreadyRunning => {
            "another Paneru instance already owns the Mach service".to_string()
        }
        Error::Mach(BOOTSTRAP_NOT_PRIVILEGED) => format!(
            "Mach service registration denied ({err}: BOOTSTRAP_NOT_PRIVILEGED). \
             Another Paneru instance may already own the service, or the launch agent \
             plist may be missing MachServices (try `paneru reinstall`)."
        ),
        other => other.to_string(),
    }
}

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
    /// Replay operations and report an outcome for each, in request order.
    Apply(Vec<LayoutOp>),
    /// Wait for the current layout motion to settle, up to two seconds.
    AwaitLayout,
    /// Read or write the script-state store.
    ScriptState(ScriptStateRequest),
    /// Ask for state events to be pushed as they happen.
    Subscribe,
    /// Let key presses that match a binding, and scrolls with the
    /// `[swipe.scroll]` modifier held, through to the frontmost app for this
    /// many milliseconds from now; 0 ends it. For a client that takes input
    /// itself while it is up, as a switcher does: renewed while it lasts, it
    /// runs out by itself should the client die, and after ten seconds however
    /// long was asked for. There is one hold for all clients, and the last
    /// request sets it: it is meant for one overlay at a time.
    /// Fire-and-forget.
    HoldKeys(u32),
    /// Move and resize windows at once rather than animating them, for this
    /// many milliseconds from now; 0 ends it. For a client that shows the
    /// layout itself over the windows, as an overview does: renewed while it
    /// lasts, it runs out by itself should the client die, and after ten
    /// seconds however long was asked for. As with [`Request::HoldKeys`], there
    /// is one for all clients, and the last request sets it. Fire-and-forget.
    InstantMoves(u32),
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
    Applied(Vec<OpOutcome>),
    /// The answer to [`Request::AwaitLayout`], sent when motion settles or the
    /// two-second wait expires.
    LayoutWaitComplete,
    /// The request could not be answered. Carries the message a client should
    /// show.
    Error(String),
}

/// The result of processing one operation in a layout batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpOutcome {
    /// Accepted by the layout handler. Window motion may still be in progress.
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
        round_trip(&Request::Command(Command::Layout(vec![LayoutOp::Focus(7)])));
        round_trip(&Request::Apply(vec![LayoutOp::Focus(7)]));
        round_trip(&Request::Apply(vec![LayoutOp::FocusInPlace(7)]));
        round_trip(&Request::AwaitLayout);
        round_trip(&Response::LayoutWaitComplete);
        round_trip(&Request::Query(StateQueryKind::Active));
        round_trip(&Request::Query(StateQueryKind::Desktops));
        round_trip(&Request::WindowSet);
        round_trip(&Request::WindowSetApply(vec![LayoutOp::Focus(7)]));
        round_trip(&Request::Apply(Vec::new()));
        round_trip(&Request::WindowSetApply(vec![
            LayoutOp::Place {
                window: 7,
                space: 123,
                workspace: 2,
                index: Some(0),
                onto: None,
            },
            LayoutOp::Place {
                window: 8,
                space: 123,
                workspace: 2,
                index: None,
                onto: Some(7),
            },
            LayoutOp::View {
                workspace: 2,
                snap: true,
                space: Some(123),
            },
            LayoutOp::MoveWorkspace {
                space: 123,
                workspace: 2,
                to_space: 456,
                to_workspace: 1,
            },
        ]));
        round_trip(&Request::Subscribe);
        round_trip(&Request::HoldKeys(600));
        round_trip(&Request::InstantMoves(600));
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
        )
        .renumbering(true);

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
        // `renumbering` survives the wire so local snapshot moves close up gaps.
        assert_eq!(
            decoded
                .move_workspace(10, 1, 10, 3)
                .workspace(1)
                .expect("renumbered back to 1")
                .number,
            1
        );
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

    #[test]
    fn bootstrap_not_privileged_messages_explain_the_error() {
        let err = Error::Mach(BOOTSTRAP_NOT_PRIVILEGED);

        let client = connect_error_message(&err);
        assert!(client.contains("0x0000044c"), "{client}");
        assert!(client.contains("BOOTSTRAP_NOT_PRIVILEGED"), "{client}");
        assert!(client.contains("paneru reinstall"), "{client}");

        let daemon = bind_error_message(&err);
        assert!(daemon.contains("0x0000044c"), "{daemon}");
        assert!(daemon.contains("BOOTSTRAP_NOT_PRIVILEGED"), "{daemon}");
        assert!(daemon.contains("MachServices"), "{daemon}");

        assert_eq!(
            connect_error_message(&Error::NotRunning),
            "paneru is not running"
        );
        assert!(bind_error_message(&Error::AlreadyRunning).contains("already owns"));
    }
}

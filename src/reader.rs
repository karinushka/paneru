//! Where requests from other processes come in.
//!
//! Paneru publishes a Mach service under a well-known name; the CLI, the
//! loadable Lua module and anything else that wants to drive the window manager
//! connect to that name and send it a [`Request`]. Each one is turned into an
//! [`Event`] for the world, and the ones that expect an answer carry a reply
//! channel the answering system fills in.

use crate::types::wire::{self, Delivery, Reply as MachReply, Request, service_name};
use bevy::tasks::{IoTaskPool, TaskPool};
use futures_lite::StreamExt;
use std::sync::Arc;
use std::thread;
use tracing::{error, warn};

use crate::errors::Result;
use crate::events::{Event, EventSender, Reply};

/// `CommandReader` owns the service port and feeds what arrives on it into the
/// world.
pub struct CommandReader {
    events: EventSender,
}

impl CommandReader {
    /// Creates a new `CommandReader`.
    ///
    /// # Arguments
    ///
    /// * `events` - An `EventSender` to dispatch received requests on.
    #[must_use]
    pub fn new(events: EventSender) -> Self {
        CommandReader { events }
    }

    /// Claims the service name and starts serving it on a thread of its own.
    ///
    /// # Errors
    ///
    /// Returns an error if another Paneru daemon already owns the name.
    pub fn start(self) -> Result<()> {
        let receiver = wire::bind::<Request>(&service_name()).inspect_err(|_| {
            error!(
                "can not register a Mach port - maybe another Paneru instance is already running?"
            );
        })?;

        thread::spawn(move || {
            // Parks this one thread for the process lifetime; each request is
            // handed to the IO pool rather than served inline.
            futures_lite::future::block_on(async move {
                let mut requests = std::pin::pin!(receiver);
                while let Some(delivery) = requests.next().await {
                    match delivery {
                        Ok(delivery) => self.dispatch(delivery),
                        // A request that fails to decode is a bad client, not a
                        // reason to stop serving.
                        Err(err) => warn!("reading request: {err}"),
                    }
                }
            });
        });

        Ok(())
    }

    /// Turns one request into an event, and arranges for its answer.
    #[allow(clippy::too_many_lines)]
    fn dispatch(&self, delivery: Delivery<Request>) {
        let events = self.events.clone();
        let Delivery {
            value,
            reply,
            subscriber,
        } = delivery;

        match value {
            // Fire-and-forget: no reply is sent for this request.
            Request::Command(command) => {
                send(&events, Event::Command { command });
            }
            Request::WindowSetApply(ops) => {
                send(
                    &events,
                    Event::Command {
                        command: crate::commands::Command::Layout(ops),
                    },
                );
            }

            Request::Apply(ops) => {
                answer(events, reply, "apply request", move |respond_to| {
                    Event::Apply { ops, respond_to }
                });
            }

            Request::AwaitLayout => {
                answer(events, reply, "layout wait", |respond_to| {
                    Event::AwaitLayout { respond_to }
                });
            }

            Request::Query(kind) => {
                answer(events, reply, "state query", move |respond_to| {
                    Event::StateQuery { kind, respond_to }
                });
            }
            Request::WindowSet => {
                answer(events, reply, "window set query", |respond_to| {
                    Event::WindowSetQuery { respond_to }
                });
            }
            Request::ScriptState(request) => {
                answer(events, reply, "script state request", move |respond_to| {
                    Event::ScriptState {
                        request,
                        respond_to,
                    }
                });
            }

            Request::HoldKeys(millis) => {
                crate::platform::input::hold_keys(std::time::Duration::from_millis(millis.into()));
            }

            Request::Swipe {
                delta,
                fingers,
                fresh,
                velocity,
                decay,
            } => {
                // A step that isn't a number would leave the strip nowhere.
                if !delta.is_finite()
                    || velocity.is_some_and(|v| !v.is_finite())
                    || decay.is_some_and(|d| !(d.is_finite() && d > 0.0))
                {
                    warn!(
                        "a client's swipe step {delta}, velocity {velocity:?} or decay {decay:?} isn't a number: dropped"
                    );
                    return;
                }
                if fresh {
                    send(&events, Event::TouchpadDown);
                }
                let fingers = fingers.into();
                send(
                    &events,
                    match velocity {
                        Some(velocity) => Event::SwipeWithVelocity {
                            delta,
                            fingers,
                            velocity,
                            decay,
                        },
                        // Only paging reads the travel, which a client's step doesn't carry.
                        None => Event::Swipe {
                            elapsed_secs: None,
                            delta,
                            fingers,
                            distance_cm: 0.0,
                        },
                    },
                );
            }

            Request::InstantMoves(millis) => {
                send(
                    &events,
                    Event::InstantMoves(std::time::Duration::from_millis(millis.into())),
                );
            }

            Request::Subscribe => {
                if let Some(subscriber) = subscriber {
                    send(
                        &events,
                        Event::StateSubscribe {
                            subscriber: Arc::new(subscriber),
                        },
                    );
                } else {
                    // No channel to push events to; the sender built the
                    // request by hand and got it wrong.
                    warn!("subscribe request carried no event channel");
                }
            }
        }
    }
}

/// Sends an event that expects no answer.
fn send(events: &EventSender, event: Event) {
    _ = events
        .send(event)
        .inspect_err(|err| error!("sending event: {err}"));
}

/// Sends a request-carrying event to the world and answers the client with
/// whatever comes back. `what` only names the request in the log.
///
/// The wait runs on the IO pool, not the receive loop, so a slow client blocks
/// only itself. There is no timeout: the reply sender travels inside the
/// event, so if the world never answers, the event is dropped, the channel
/// closes, and `recv` resolves anyway.
fn answer(
    events: EventSender,
    reply: Option<MachReply>,
    what: &'static str,
    request: impl FnOnce(Reply) -> Event + Send + 'static,
) {
    let Some(reply) = reply else {
        warn!("{what} arrived without a reply channel");
        return;
    };

    let (tx, rx) = async_channel::bounded(1);
    if events
        .send(request(tx))
        .inspect_err(|err| error!("sending {what}: {err}"))
        .is_err()
    {
        return;
    }

    // `get_or_init`, not `get`: the reader starts before the Bevy app is built,
    // so an early client would otherwise find no pool at all and panic.
    IoTaskPool::get_or_init(TaskPool::default)
        .spawn(async move {
            match rx.recv().await {
                Ok(response) => {
                    if let Err(err) = reply.send(&response) {
                        // A client that stopped waiting is normal — an
                        // interrupted `paneru query` does exactly this.
                        warn!("answering {what}: {err}");
                    }
                }
                Err(err) => error!("waiting for {what} response: {err}"),
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_mach_ports::SendPort;
    use bevy::ecs::system::SystemState;
    use futures_lite::future::{block_on, poll_once};
    use std::pin::pin;
    use std::time::{Duration, Instant};

    use crate::commands::Command;
    use crate::config::Config;
    use crate::ecs::state::{PaneruQueryState, QueryStateParams, StateEvent};
    use crate::tests::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    fn check_hidden_layout_notification(answered: bool) {
        let config = Config::try_from("default_workspaces = 2\n").unwrap();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.advance(Duration::from_millis(500));
        harness.world().write_message(Event::Command {
            command: Command::Layout(
                [1, 2]
                    .into_iter()
                    .map(|window| LayoutOp::MoveToWorkspace {
                        window,
                        workspace: 2,
                        follow: false,
                    })
                    .collect(),
            ),
        });
        harness.advance(Duration::from_millis(1100));

        let mut query = SystemState::<QueryStateParams>::new(harness.world());
        let hidden_order = |state: &PaneruQueryState| {
            state
                .virtual_workspaces
                .iter()
                .find(|row| row.number == 2 && !row.shown)
                .expect("hidden workspace")
                .windows
                .iter()
                .map(|window| window.window_id)
                .collect::<Vec<_>>()
        };
        let before = hidden_order(&query.get(harness.world()).unwrap().extract().unwrap());
        assert_eq!(before.len(), 2);

        // Bind only a unique test name. The real Paneru service and live layout
        // are left alone. Feed received deliveries to the regular IPC reader.
        let service = format!(
            "com.github.karinushka.paneru.test.layout-notifications.{}.{}",
            std::process::id(),
            u8::from(answered)
        );
        let receiver = wire::bind::<Request>(&service).unwrap();
        let sender = wire::connect::<Request>(&service).unwrap();
        let subscriber = sender
            .subscribe_blocking::<StateEvent>(&Request::Subscribe)
            .unwrap();
        let (events, pending) = EventSender::new();
        let reader = CommandReader::new(events);
        let dispatch = |harness: &mut TestHarness| {
            reader.dispatch(receiver.try_recv().unwrap());
            for event in pending.try_iter() {
                harness.world().write_message(event);
            }
        };
        dispatch(&mut harness);
        harness.app.update();
        while subscriber.try_recv().is_ok() {}

        let ops = vec![LayoutOp::Swap(1, 2)];
        let request = if answered {
            Request::Apply(ops)
        } else {
            Request::WindowSetApply(ops)
        };
        let mut response = pin!(sender.call::<Response>(&request));
        if answered {
            assert!(block_on(poll_once(response.as_mut())).is_none());
        } else {
            sender.send_blocking(&request).unwrap();
        }
        dispatch(&mut harness);
        harness.advance(Duration::from_millis(600));

        let after = hidden_order(&query.get(harness.world()).unwrap().extract().unwrap());
        assert_eq!(after, vec![before[1], before[0]]);
        if answered {
            let deadline = Instant::now() + Duration::from_secs(1);
            let reply = loop {
                if let Some(reply) = block_on(poll_once(response.as_mut())) {
                    break reply.unwrap();
                }
                assert!(Instant::now() < deadline, "missing Apply reply");
                thread::sleep(Duration::from_millis(1));
            };
            assert_eq!(reply, Response::Applied(vec![OpOutcome::Applied]));
        }
        assert!(
            std::iter::from_fn(|| subscriber.try_recv().ok())
                .any(|event| matches!(event.value, StateEvent::WindowsChanged { .. })),
            "missing windows_changed after {request:?}"
        );
    }

    #[test]
    fn test_window_set_apply_ipc_notifies_hidden_workspace_edit() {
        check_hidden_layout_notification(false);
    }

    #[test]
    fn test_answered_apply_ipc_notifies_hidden_workspace_edit() {
        check_hidden_layout_notification(true);
    }
}

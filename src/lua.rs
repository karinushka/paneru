//! Embedded Lua scripting runtime (mlua).
//!
//! Lets a user's `init.lua` hook into window-manager events (`paneru.on`),
//! bind keys to Lua callbacks or commands (`paneru.bind`), read state via
//! `paneru.query*`, and issue commands back via `paneru.run`.
//!
//! The interpreter runs on its own thread (see [`worker`]), not the main
//! thread: a handler is arbitrary user code of unbounded duration, and the
//! main thread hosts the Cocoa event pump, which a slow handler must not
//! freeze. As a result, `paneru.query*` results are up to about a frame
//! stale, and commands a handler issues reach the command bus a frame later
//! than synchronous dispatch would. Handlers in a batch run concurrently;
//! commands from any one handler stay in the order it queued them, but
//! ordering across handlers follows completion, not registration.
//!
//! Every system takes the worker as `Option<Res<LuaWorker>>` so the mock test
//! harness (which never starts one) keeps compiling and no-ops gracefully.

mod api;
mod convert;
mod runtime;
mod worker;
mod world;

pub(crate) use paneru::lua::shared;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bevy::app::{App, Plugin, PostUpdate, PreUpdate, Update};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::message::MessageReader;
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::system::{Commands, NonSendMut, Query, Res, ResMut};
use notify::Watcher;

use crate::commands::Command;
use crate::config::Config;
use crate::ecs::params::Windows;
use crate::ecs::script_state::ScriptStateStore;
use crate::ecs::state::QueryStateParams;
use crate::ecs::{SendMessageTrigger, SpawnCommandsExt, apply_config_side_effects};
use crate::events::Event;
use crate::manager::{Application, Display, WindowManager};
use crate::util::symlink_target;

use worker::FromLua;
pub use worker::{LuaSource, LuaWorker};

/// The Lua init-script path, kept as a resource so the reload system knows which
/// watched file to react to.
#[derive(Resource, Debug, Clone)]
pub struct LuaScriptPath(pub PathBuf);

/// What a `paneru.state` call is told when there is no store in the world at
/// all. Only reachable in a harness that never inserted one.
const MISSING_STORE: &str = "the script state store is not available";

/// Registers the Lua runtime systems. Added only in the real app, not the mock
/// test harness.
pub struct LuaPlugin {}

impl Plugin for LuaPlugin {
    fn build(&self, app: &mut App) {
        use bevy::ecs::schedule::common_conditions::{on_message, resource_exists};

        let has_world_queries =
            |worker: Option<Res<LuaWorker>>| worker.is_some_and(|w| w.has_pending_world_queries());
        let has_store_queries =
            |worker: Option<Res<LuaWorker>>| worker.is_some_and(|w| w.has_pending_store_queries());
        let has_outbox =
            |worker: Option<Res<LuaWorker>>| worker.is_some_and(|w| w.has_outbox_items());
        let has_lua_command = |mut events: MessageReader<Event>| {
            crate::ecs::drain_any_message(&mut events, |event| {
                matches!(
                    event,
                    Event::Command {
                        command: Command::Lua(_)
                    }
                )
            })
        };
        let has_config_refresh = |mut events: MessageReader<Event>| {
            crate::ecs::drain_any_message(&mut events, |event| {
                matches!(event, Event::ConfigRefresh(_))
            })
        };

        app.add_systems(
            bevy::app::First,
            (
                serve_lua_queries.run_if(has_world_queries),
                serve_lua_store.run_if(has_store_queries),
            )
                .in_set(crate::ecs::FirstSet::Pump)
                .before(crate::ecs::systems::pump_events),
        );
        app.add_systems(
            PreUpdate,
            (
                drain_lua_outbox.run_if(has_outbox),
                command_lua_handler
                    .run_if(resource_exists::<LuaWorker>)
                    .run_if(has_lua_command),
            )
                .chain()
                .in_set(crate::ecs::PreUpdateSet::Dispatch),
        );
        // ...and again after everything, for reads made during this frame's
        // `Update` dispatch.
        app.add_systems(
            PostUpdate,
            (
                serve_lua_queries.run_if(has_world_queries),
                serve_lua_store.run_if(has_store_queries),
            )
                .in_set(crate::ecs::PostUpdateSet::Bookkeeping),
        );
        app.add_systems(
            Update,
            (
                dispatch_lua_events
                    .run_if(resource_exists::<LuaWorker>)
                    .run_if(on_message::<Event>),
                lua_reload_system
                    .run_if(resource_exists::<LuaWorker>)
                    .run_if(resource_exists::<LuaScriptPath>)
                    .run_if(has_config_refresh),
            )
                .in_set(crate::ecs::UpdateSet::Housekeeping),
        );
    }
}

/// Forwards window-manager events to the worker for dispatch to `paneru.on`
/// callbacks.
pub fn dispatch_lua_events(worker: Option<Res<LuaWorker>>, mut reader: MessageReader<Event>) {
    let Some(worker) = worker else {
        return;
    };
    // No `paneru.on` handlers means nothing consumes these events; just
    // advance past them.
    let mask = worker.subscribed_event_mask();
    if mask == 0 {
        for _ in reader.read() {}
        return;
    }
    let events: Vec<convert::LuaEvent> = reader
        .read()
        .filter_map(|event| {
            let lua_event = convert::LuaEvent::try_from(event).ok()?;
            (mask & convert::LuaEvent::bit_for_name(lua_event.name()) != 0).then_some(lua_event)
        })
        .collect();
    if events.is_empty() {
        return;
    }
    worker.send_events(events);
}

/// Handles `Command::Lua(id)` by handing the bound callback to the worker.
pub fn command_lua_handler(worker: Option<Res<LuaWorker>>, mut reader: MessageReader<Event>) {
    let Some(worker) = worker else {
        return;
    };
    let ids: Vec<u32> = reader
        .read()
        .filter_map(|event| match &event {
            Event::Command {
                command: Command::Lua(id),
            } => Some(*id),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return;
    }
    worker.send_binds(ids);
}

/// Answers pending `paneru.query*` and window-set reads from the worker.
///
/// Runs in both `PreUpdate` and `PostUpdate`. Each request kind is extracted
/// at most once per pass and shared among all waiters, since building the
/// query document reads every window's title over the accessibility API.
///
/// Deliberately does *not* take the script state store: Bevy derives a
/// system's access statically for the whole run, so asking for the store here
/// would make every pass hold it exclusively even when no script has
/// mentioned `paneru.state`. See [`serve_lua_store`].
pub fn serve_lua_queries(worker: Option<Res<LuaWorker>>, state: QueryStateParams) {
    let Some(worker) = worker else {
        return;
    };
    // Collected up front so a waiter later in the queue isn't re-read for.
    let requests: Vec<_> = worker.pending_world_queries().collect();
    if requests.is_empty() {
        return;
    }

    // Filled on the first waiter that asks for that kind, reused by the rest.
    let mut extracted_state = None;
    let mut extracted_set = None;

    for request in requests {
        match request {
            worker::WorldRequest::State { reply } => {
                let _ = reply.try_send(extract_once(&mut extracted_state, || state.extract()));
            }
            worker::WorldRequest::WindowSet { reply } => {
                let _ = reply.try_send(extract_once(&mut extracted_set, || {
                    state.extract_window_set()
                }));
            }
        }
    }
}

/// Answers pending `paneru.state` calls waiting on the store.
///
/// Separate from [`serve_lua_queries`] because this needs the store
/// *mutably*; keeping it in its own system limits that exclusivity to store
/// traffic only, rather than blocking every system that touches the store.
pub fn serve_lua_store(
    worker: Option<Res<LuaWorker>>,
    mut script_state: Option<ResMut<ScriptStateStore>>,
) {
    let Some(worker) = worker else {
        return;
    };
    for request in worker.pending_store_queries() {
        match request {
            worker::StoreRequest::Read { reply } => {
                let answer = script_state
                    .as_ref()
                    .map(|store| store.snapshot())
                    .ok_or_else(|| MISSING_STORE.to_string());
                let _ = reply.try_send(answer);
            }
            // Unlike a read, a write's reply is acted on: `paneru.state.mutate`
            // retries when this reports the value was overtaken.
            worker::StoreRequest::Write { write, reply } => {
                let answer = script_state.as_mut().map_or_else(
                    || Err(MISSING_STORE.to_string()),
                    |store| store.apply(&write),
                );
                let _ = reply.try_send(answer);
            }
        }
    }
}

/// Reads the world once per pass, however many waiters ask for it.
///
/// `slot` holds what the first asker got — including a failure, which is
/// shared rather than retried per waiter.
fn extract_once<T>(
    slot: &mut Option<worker::Shared<T>>,
    extract: impl FnOnce() -> crate::errors::Result<T>,
) -> worker::Shared<T> {
    slot.get_or_insert_with(|| extract().map(Arc::new).map_err(|err| err.to_string()))
        .clone()
}

/// Puts what the callbacks queued onto the command bus.
///
/// Also the landing point for a reloaded `paneru.setup{...}`: the worker
/// performs the rebuild, so the resulting config arrives here and is swapped
/// into the shared handle.
pub fn drain_lua_outbox(
    worker: Option<Res<LuaWorker>>,
    mut config: Option<ResMut<Config>>,
    mut displays: Query<&mut Display>,
    windows: Windows,
    applications: Query<&Application>,
    mut commands: Commands,
) {
    let Some(worker) = worker else {
        return;
    };
    for effect in worker.drain_outbox() {
        match effect {
            FromLua::Command(command) => {
                commands.trigger(SendMessageTrigger(Event::Command { command }));
            }
            FromLua::Flash { message, duration } => commands.flash_message(message, duration),
            FromLua::ConfigChanged => {
                // Swap into the shared handle, then re-apply the same side
                // effects a TOML reload does.
                if let (Some(config), Some(built)) = (config.as_mut(), worker.built_config()) {
                    config.replace_inner_from(&built);
                    // The inner swap does not mutably dereference the resource.
                    config.set_changed();
                    apply_config_side_effects(config, &mut displays, &windows, &applications);
                }
            }
        }
    }
}

/// Rebuilds the Lua runtime when the init script changes, committing atomically
/// only on success so a broken edit never tears down the working setup.
pub fn lua_reload_system(
    worker: Option<Res<LuaWorker>>,
    script_path: Option<Res<LuaScriptPath>>,
    mut reader: MessageReader<Event>,
    window_manager: Res<WindowManager>,
    mut watcher: Option<NonSendMut<Box<dyn Watcher>>>,
) {
    let (Some(worker), Some(script_path)) = (worker, script_path) else {
        return;
    };
    let path = &script_path.0;

    let mut should_reload = false;
    for event in reader.read() {
        let Event::ConfigRefresh(event) = event else {
            continue;
        };
        if event.paths.iter().any(|changed| paths_match(changed, path)) {
            // Editors that atomically replace files (write-new-then-rename)
            // break the original watch; re-establish it like the TOML handler.
            if let (Some(watcher), Some(_symlink)) = (watcher.as_mut(), symlink_target(path))
                && let Some(new_watcher) = crate::ecs::rewatch_configs(&window_manager, path)
            {
                **watcher = new_watcher;
            }
            should_reload = true;
        }
    }
    if !should_reload {
        return;
    }

    worker.send_reload(path.clone());
}

/// Whether a change notification path refers to the watched script (directly or
/// by filename, covering atomic-save temp-file renames).
fn paths_match(changed: &Path, script: &Path) -> bool {
    changed == script || changed.file_name() == script.file_name()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::schedule::common_conditions::resource_changed;
    use std::cell::Cell;

    #[test]
    fn reloading_menu_visibility_marks_config_changed() {
        use crate::tests::TestHarness;
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        #[derive(Resource, Default)]
        struct ConfigUpdates(usize);

        fn count_config_updates(mut updates: ResMut<ConfigUpdates>) {
            updates.0 += 1;
        }

        let worker = LuaWorker::spawn(
            LuaSource::Inline(String::new()),
            Arc::new(AtomicU64::new(0)),
        );
        let mut harness = TestHarness::new();
        harness
            .app
            .insert_resource(worker)
            .init_resource::<ConfigUpdates>()
            .add_systems(Update, drain_lua_outbox)
            .add_systems(
                PostUpdate,
                count_config_updates.run_if(resource_changed::<Config>),
            );
        harness.app.update();
        harness.app.update();
        assert_eq!(harness.world().resource::<ConfigUpdates>().0, 1);

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let script = std::env::temp_dir().join(format!(
            "paneru-menu-reload-{}-{stamp}.lua",
            std::process::id()
        ));
        let shared_config = harness.world().resource::<Config>().clone();
        for enabled in [false, true] {
            std::fs::write(
                &script,
                format!("paneru.setup {{ decorations = {{ menu = {{ enabled = {enabled} }} }} }}"),
            )
            .unwrap();
            harness
                .world()
                .resource::<LuaWorker>()
                .send_reload(script.clone());

            let deadline = Instant::now() + Duration::from_secs(5);
            while shared_config.menubar_enabled() != enabled {
                assert!(Instant::now() < deadline, "Lua config reload timed out");
                harness.app.update();
                std::thread::sleep(Duration::from_millis(2));
            }
            let expected_updates = if enabled { 3 } else { 2 };
            assert_eq!(
                harness.world().resource::<ConfigUpdates>().0,
                expected_updates
            );
            harness.app.update();
            assert_eq!(
                harness.world().resource::<ConfigUpdates>().0,
                expected_updates
            );
        }
        std::fs::remove_file(script).unwrap();
    }

    // Many concurrent waiters should share a single read of the world.
    #[test]
    fn one_extraction_answers_every_waiter() {
        let reads = Cell::new(0);
        let mut slot = None;
        let answers: Vec<_> = (0..5)
            .map(|_| {
                extract_once(&mut slot, || {
                    reads.set(reads.get() + 1);
                    Ok(7_u32)
                })
            })
            .collect();

        assert_eq!(reads.get(), 1, "the world should be read once for all five");
        for answer in &answers {
            assert_eq!(*answer.as_ref().expect("a successful read"), Arc::new(7));
        }
        let first = answers[0].as_ref().expect("a successful read");
        assert!(
            answers[1..]
                .iter()
                .all(|other| Arc::ptr_eq(first, other.as_ref().expect("a successful read"))),
            "every waiter should hold the same extraction"
        );
    }

    // A failed read is shared rather than retried per waiter.
    #[test]
    fn a_failed_extraction_is_shared_not_retried() {
        let reads = Cell::new(0);
        let mut slot = None;
        let answers: Vec<_> = (0..3)
            .map(|_| {
                extract_once(&mut slot, || -> crate::errors::Result<u32> {
                    reads.set(reads.get() + 1);
                    Err(crate::errors::Error::InvalidInput("no world".to_string()))
                })
            })
            .collect();

        assert_eq!(reads.get(), 1, "a failure should not be retried per waiter");
        assert!(answers.iter().all(std::result::Result::is_err));
    }
}

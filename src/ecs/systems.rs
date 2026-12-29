use bevy::app::AppExit;
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut};
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Added, Changed, Has, Or, QueryFilter, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{
    Commands, Local, NonSend, NonSendMut, Populated, Query, Res, ResMut, Single,
};
use bevy::math::{IRect, IVec2, Vec2};
use bevy::tasks::futures_lite::future;
use bevy::tasks::{AsyncComputeTaskPool, Task};
use bevy::time::Time;
use objc2_foundation::NSPoint;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    ActiveDisplayMarker, BProcess, ExistingMarker, FreshMarker, ReparkSuppressed, RepositionMarker,
    ResizeMarker, RetryFrontSwitch, SpawnWindowTrigger, Timeout, VerifyWindowPosition,
};

use crate::commands::Command;
use crate::config::{Config, decorations::BorderRadiusOption};
use crate::ecs::layout::{Column, DisplayViewports, LayoutStrip, PARKED_STRIP_SLIVER, StackItem};
use crate::ecs::params::{FrameActivity, LayoutMotion, Windows};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, BruteforceWindows, CommitAfterWrite, FlashMessage,
    FloatsWhenRestored, FocusedMarker, Initializing, LowPowerMode, MissionControlActive,
    ParkedTabMarker, PendingPositionWrite, Position, ReadDisplayProperties, RecheckFrameEvent,
    RecheckPosition, RecheckSize, RestoreWindowState, Scrolling, SendMessageTrigger,
    SpawnCommandsExt, SystemTheme, Unmanaged, WidthRatio, WindowProperties,
};
use crate::events::{Event, InputEvent, OverviewEvent};
use crate::manager::{
    Application, Display, Origin, PositionWriter, Process, ProcessApi, Size, Window, WindowManager,
    WindowOS, bruteforce_windows,
};
use crate::overlay::{FlashMessageManager, OverlayManager, TabIndicatorGroup, TabIndicatorManager};
use crate::platform::input::TapHealth;
use crate::platform::{PlatformCallbacks, WinID};
use crate::tab_indicator::TabIndicatorLayout;

// Keep partially registered observers alive during slow AX startup.
// A separate, low-frequency retry must not gate discovery of usable windows.
#[derive(bevy::ecs::component::Component)]
pub(super) struct PendingApplicationObservation;

#[derive(Debug)]
enum ProbePhase {
    /// Probe again once this much time has elapsed since startup.
    Resting(Duration),
    Probing(Task<bool>),
}

/// An application that left an observer registration unanswered until the
/// accessibility timeout. Every further call could hold the main thread, and
/// the input tap with it, for that long, so the launch and recovery systems
/// leave the application alone until it answers a probe on a worker thread.
#[derive(bevy::ecs::component::Component)]
pub(super) struct AwaitingAccessibility {
    phase: ProbePhase,
    next_rest: Duration,
    remaining_probes: u32,
    remaining_observe_stalls: u32,
    remaining_observe_retries: u32,
}

impl AwaitingAccessibility {
    /// Initial rest after a failed probe or timed-out registration (`1s -> 2s -> 4s -> 8s`).
    const INITIAL_REST: Duration = Duration::from_secs(1);
    const MAX_REST: Duration = Duration::from_secs(8);
    /// Elapsed wall-clock duration above which an `Ok(false)` from `app.observe()`
    /// is treated as a real main-thread stall (approaching the 250ms AX timeout)
    /// rather than a fast partial refusal (such as Emacs startup).
    const OBSERVE_STALL_THRESHOLD: Duration = Duration::from_millis(100);
    /// Total worker probes across the backoff schedule (~2 minutes: 0 + 1 + 2 + 4 + 14*8 = 119s).
    const MAX_PROBES: u32 = 18;
    /// Tighter cap when probes answer but main-thread `observe()` still stalls,
    /// since each attempt blocks the main thread for `AX_MESSAGING_TIMEOUT_SEC`.
    const MAX_OBSERVE_STALLS: u32 = 5;
    /// Bounded 1s retries when probes answer and `observe()` returns a fast
    /// `Ok(false)` (matching `WINDOW_RECOVERY_ATTEMPTS`).
    const MAX_OBSERVE_RETRIES: u32 = WINDOW_RECOVERY_ATTEMPTS;

    fn probe_now() -> Self {
        Self {
            phase: ProbePhase::Resting(Duration::ZERO),
            next_rest: Self::INITIAL_REST,
            remaining_probes: Self::MAX_PROBES,
            remaining_observe_stalls: Self::MAX_OBSERVE_STALLS,
            remaining_observe_retries: Self::MAX_OBSERVE_RETRIES,
        }
    }

    fn schedule_backoff_rest(&mut self, now: Duration) {
        let rest = self.next_rest;
        self.next_rest = (rest * 2).min(Self::MAX_REST);
        self.phase = ProbePhase::Resting(now + rest);
    }

    /// Records a failed worker probe. Returns `true` if another probe should be
    /// attempted after resting, or `false` once the probe budget is exhausted.
    fn record_failed_probe(&mut self, now: Duration) -> bool {
        self.remaining_probes = self.remaining_probes.saturating_sub(1);
        if self.remaining_probes == 0 {
            return false;
        }
        self.schedule_backoff_rest(now);
        true
    }

    /// Records a slow main-thread `observe()` timeout after a probe answered.
    /// Returns `true` if retries remain, or `false` once the stall cap is hit.
    fn record_observe_stall(&mut self, now: Duration) -> bool {
        self.remaining_observe_stalls = self.remaining_observe_stalls.saturating_sub(1);
        if self.remaining_observe_stalls == 0 {
            return false;
        }
        self.schedule_backoff_rest(now);
        true
    }

    /// Records a fast partial `observe() == Ok(false)` from a responsive app.
    /// Returns `true` if retries remain, or `false` once the retry cap is hit.
    fn record_fast_observe_retry(&mut self, now: Duration) -> bool {
        self.remaining_observe_retries = self.remaining_observe_retries.saturating_sub(1);
        if self.remaining_observe_retries == 0 {
            return false;
        }
        self.next_rest = Self::INITIAL_REST;
        self.phase = ProbePhase::Resting(now + Self::INITIAL_REST);
        true
    }
}

fn stop_awaiting_accessibility(commands: &mut Commands, entity: Entity) {
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<(
            AwaitingAccessibility,
            PendingApplicationObservation,
            FreshMarker,
            PendingWindowRecovery,
        )>();
    }
}

// Bounded post-launch recovery budget (in 1s ticks) for newly launched
// processes and applications whose initial `FreshMarker` grace period expired
// before readiness, observer registration, or their first window settled.
#[derive(bevy::ecs::component::Component)]
pub(crate) struct PendingWindowRecovery(u32);

const WINDOW_RECOVERY_ATTEMPTS: u32 = 60;

impl Default for PendingWindowRecovery {
    fn default() -> Self {
        Self(WINDOW_RECOVERY_ATTEMPTS)
    }
}

/// Launched applications whose windows have yet to be found.
type LaunchedApplications<'w, 's> = Populated<
    'w,
    's,
    (&'static mut Application, Entity, Has<Children>),
    (With<FreshMarker>, Without<AwaitingAccessibility>),
>;

/// Applications that refused an observer registration, rather than leaving it
/// unanswered.
type RetryableObservations<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static mut Application),
    (
        With<PendingApplicationObservation>,
        Without<AwaitingAccessibility>,
    ),
>;

type RecoverableApplications<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        Option<&'static Application>,
        Option<&'static ChildOf>,
        Option<&'static mut PendingWindowRecovery>,
        Has<PendingApplicationObservation>,
        Has<AwaitingAccessibility>,
    ),
    (
        Without<Children>,
        Without<FreshMarker>,
        Or<(
            With<PendingWindowRecovery>,
            With<PendingApplicationObservation>,
        )>,
    ),
>;

/// Processes and applications that finished launching before their spawn grace
/// period expired and still hold a `Timeout` to remove.
type TimedOutSpawns<'w, 's> = Populated<
    'w,
    's,
    Entity,
    (
        Without<FreshMarker>,
        With<Timeout>,
        Or<(With<BProcess>, With<Application>)>,
    ),
>;

/// Windows as [`window_moved_update_frame`] sees them: the element to re-read,
/// the origin to update, and the markers saying we are moving or parking it.
type MovableWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Position,
        &'static Bounds,
        Option<&'static Unmanaged>,
        Has<RepositionMarker>,
        Has<VerifyWindowPosition>,
        Has<ParkedTabMarker>,
        Option<&'static ReparkSuppressed>,
        Has<PendingPositionWrite>,
    ),
    Without<LayoutStrip>,
>;

/// Whether a strip is parked, animating to a new offset, or scrolling.
type StripMotion<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        Has<crate::ecs::workspace::PreviousStripPosition>,
        Has<RepositionMarker>,
        Has<Scrolling>,
    ),
>;

/// Windows as the resize handler rewrites them: the OS handle to re-read the
/// frame from, the size to overwrite, and whether the window is ours to lay
/// out at all.
type ResizableWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        Entity,
        &'static Position,
        &'static mut Bounds,
        Option<&'static Unmanaged>,
        Has<ResizeMarker>,
        Has<PendingPositionWrite>,
    ),
    Without<LayoutStrip>,
>;

const ANIMATE_SNAP_THRESHOLD: f32 = 5.0;
const LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS: u32 = 16;
const LOOP_MAX_TIMEOUT_LOWPOWER_MS: u32 = 2000;
// Real events (input, IPC, workspace changes, ...) wake the pump immediately
// via `EventLoopWaker`, so this only bounds how late the free-running 1s
// `on_timer` systems (`recover_lost_focus`, workspace refresh) can land, and
// how long a dead event tap can go unnoticed between the 30s health sweeps.
// Kept well under both: with no genuine work to do, this used to run the
// whole schedule 20 times a second.
const LOOP_MAX_TIMEOUT_MS: u32 = 500;
const TAP_HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const LOOP_TIMEOUT_STEP: u32 = 1;

/// Backs the pump's poll timeout off after a quiet pass.
///
/// Grows by half of the current value (at least [`LOOP_TIMEOUT_STEP`]) up to
/// `limit`. A fixed +1 ms step took ~500 passes, about two minutes, to climb
/// from a reset to [`LOOP_MAX_TIMEOUT_MS`], and any event resets it, so on a
/// normal desktop the cap was never reached: a window title changing once a
/// second was enough to keep the whole schedule running ~30 times a second.
/// Growing by half reaches the cap in 16 passes (~1.4 s) while keeping each
/// wait to at most about half the time already spent idle, so the short
/// free-running timers that fire shortly after an event are not pushed back by
/// much.
fn next_pump_timeout(timeout: u32, limit: u32) -> u32 {
    let timeout = timeout.min(limit);
    timeout
        .saturating_add((timeout / 2).max(LOOP_TIMEOUT_STEP))
        .min(limit)
}

/// How long [`pump_events`] may spend draining the incoming channel before it
/// has to hand the frame back, and how many events it may take in one go.
///
/// The drain previously ran until a full millisecond passed with nothing
/// arriving, a condition a sustained burst (drag, resize animation, a churning
/// app) never satisfies — the loop never exited and the window manager stopped
/// responding until the burst let up. Nothing is dropped when a cap is hit:
/// leftover events stay in the channel for the next frame to pick up.
const PUMP_BUDGET: Duration = Duration::from_millis(4);
const PUMP_MAX_EVENTS: usize = 256;

/// Gathers all present displays and spawns them as entities in the Bevy world.
/// The currently active display (identified by `window_manager.active_display_id()`) is marked with `ActiveDisplayMarker`.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for querying display information.
/// * `commands` - Bevy commands to spawn entities.
pub fn gather_displays(window_manager: Res<WindowManager>, mut commands: Commands) {
    let Ok(active_display_id) = window_manager.active_display_id() else {
        error!("Unable to get active display id!");
        return;
    };
    for (display, workspaces) in window_manager.present_displays() {
        let origin = Position(display.bounds().min);
        let entity = if display.id() == active_display_id {
            commands.spawn((display, ActiveDisplayMarker))
        } else {
            commands.spawn(display)
        }
        .id();

        commands.trigger(ReadDisplayProperties(entity));

        let Ok(active_space) = window_manager.active_display_space(active_display_id) else {
            return;
        };

        for id in workspaces {
            let active = id == active_space;
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin.0, entity, active);
        }
    }
}

/// Syncs the initial `virtual_index: 0` strip origins onto each display's
/// padded, dock-inset viewport (once `ReadDisplayProperties` and
/// `gather_initial_processes` have populated `DockPosition`, notch/menubar
/// overrides, and `Config`) and pre-creates additional empty virtual
/// workspaces when `config.default_workspaces() > 1`.
///
/// Must run after [`gather_displays`] and [`gather_initial_processes`].
pub fn initialise_workspaces(
    mut strips: Query<(&LayoutStrip, &ChildOf, &mut Position)>,
    displays: DisplayViewports,
    config: Res<Config>,
    mut commands: Commands,
) {
    let wanted = config.default_workspaces();
    let mut seen = HashSet::new();
    for (strip, child_of, mut origin) in &mut strips {
        if strip.virtual_index != 0 || !seen.insert((strip.id(), child_of.parent())) {
            continue;
        }
        if let Some(viewport) = displays.viewport(child_of.parent(), &config) {
            let viewport_min = viewport.min;
            if origin.0 != viewport_min {
                origin.0 = viewport_min;
            }
        }
        for virtual_index in 1..wanted {
            commands.spawn_layout_strip(
                LayoutStrip::new(strip.id(), virtual_index),
                origin.0,
                child_of.parent(),
                false,
            );
        }
    }
}

/// Adds an existing process to the window manager. This is used during initial setup for already running applications.
/// It attempts to create a new `Application` instance from the `BProcess` and attaches it as a child entity.
/// The `ExistingMarker` is then removed from the process entity.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for creating new application instances.
/// * `process_query` - A query for existing `BProcess` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn add_existing_process(
    window_manager: Res<WindowManager>,
    processes: Populated<(Entity, &BProcess), With<ExistingMarker>>,
    mut commands: Commands,
) {
    for (entity, process) in processes {
        let Ok(app) = window_manager.new_application(&*process.0) else {
            error!("creating aplication from process '{}'", process.name());
            return;
        };
        commands.spawn((app, ExistingMarker, ChildOf(entity)));
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }
    }
}

/// Adds an existing application to the window manager. This is used during initial setup.
/// It observes the application, adds its windows to the manager, and then triggers `SpawnWindowTrigger` events for newly found windows.
/// The `ExistingMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for interacting with window management logic.
/// * `displays` - A query for all `Display` entities, used to gather all existing space IDs.
/// * `app_query` - A query for existing `Application` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn add_existing_application(
    window_manager: Res<WindowManager>,
    workspaces: Query<&LayoutStrip>,
    fresh_apps: Populated<(&mut Application, Entity), With<ExistingMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let spaces = workspaces
        .into_iter()
        .map(LayoutStrip::id)
        .collect::<Vec<_>>();
    let thread_pool = AsyncComputeTaskPool::get();

    for (mut app, entity) in fresh_apps {
        let mut offscreen_windows = vec![];

        let observation = app.observe();
        let observed = matches!(observation, Ok(true));
        if !observed && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(PendingApplicationObservation);
            if observation.is_ok() {
                entity_commands.try_insert(AwaitingAccessibility::probe_now());
            }
        }
        if observed
            && let Ok((found_windows, offscreen)) = window_manager
                .find_existing_application_windows(&mut app, &spaces, &config)
                .inspect_err(|err| warn!("{err}"))
        {
            offscreen_windows.extend(offscreen);
            commands.trigger(SpawnWindowTrigger(found_windows));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }

        if !offscreen_windows.is_empty() {
            let pid = app.pid();
            let bundle_id = app.bundle_id();
            let config = config.clone();
            let bruteforce_task = thread_pool.spawn(async move {
                bruteforce_windows(pid, bundle_id.as_deref(), offscreen_windows, &config)
            });
            commands.spawn(BruteforceWindows(bruteforce_task));
        }
    }
}

/// Finishes the initialization process once all initial windows are loaded.
/// This system refreshes displays, assigns the `FocusedMarker` to the first window of the active space,
/// and logs the total number of managed windows.
///
/// # Arguments
///
/// * `windows` - A mutable query for all `Window` components, their `Entity`, and `Has<Unmanaged>` status.
/// * `displays` - A query for all `Display` entities, including whether they have the `ActiveDisplayMarker`.
/// * `window_manager` - The `WindowManager` resource for refreshing displays and getting active space information.
/// * `commands` - Bevy commands to insert components like `FocusedMarker`.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn finish_setup(
    process_query: Query<Entity, With<ExistingMarker>>,
    windows: Windows,
    applications: Query<&Application>,
    mut bruteforce_tasks: Query<(Entity, &mut BruteforceWindows)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>, &ChildOf)>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if !process_query.is_empty() {
        // The other two add_* functions are still running..
        return;
    }

    // Reap the bruteforced windows.
    if !bruteforce_tasks.is_empty() {
        for (entity, mut job) in &mut bruteforce_tasks {
            if let Some(found_windows) = future::block_on(future::poll_once(&mut job.0)) {
                commands.trigger(SpawnWindowTrigger(found_windows));
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }
            }
        }
        // Wait for the next tick to finish initialization.
        return;
    }

    info!(
        "Initialization: found {:?} windows.",
        windows.iter().size_hint()
    );

    let mut focused_managed_window = false;
    for (mut strip, active_strip, _) in &mut workspaces {
        if strip.virtual_index != 0 {
            continue;
        }
        debug!("space {}: before refresh {strip:?}", strip.id());
        let workspace_windows = window_manager
            .windows_in_workspace(strip.id())
            .inspect_err(|err| {
                warn!("failed to get windows on workspace {}: {err}", strip.id());
            })
            .ok()
            .map(|workspace_windows| {
                workspace_windows
                    .into_iter()
                    .filter_map(|window_id| windows.find_managed(window_id))
                    .filter(|(window, entity)| {
                        if window.is_minimized() {
                            if let Ok(mut entity_commands) = commands.get_entity(*entity) {
                                entity_commands.try_insert(Unmanaged::Minimized);
                            }
                            false
                        } else {
                            true
                        }
                    })
                    .collect::<Vec<_>>()
            });
        let Some(workspace_windows) = workspace_windows else {
            continue;
        };

        // Preserve the order - do not flush existing windows.
        for entity in strip.all_windows() {
            if !workspace_windows.iter().any(|(_, e)| *e == entity) {
                strip.remove(entity);
            }
        }
        for (_, entity) in workspace_windows {
            if !strip.contains(entity) {
                strip.append(entity);
            }
        }
        debug!("space {}: after refresh {strip:?}", strip.id());

        if active_strip && let Some(entity) = strip.first() {
            commands.focus_entity(entity, true);
            focused_managed_window = true;
        }
    }

    // An all-floating workspace has no strip member to receive the initial
    // focus marker. Mirror the frontmost app's AX focus so menu actions such as
    // Toggle Managed work immediately after launch.
    if !focused_managed_window
        && let Some(focused_window_id) = applications
            .iter()
            .find(|app| app.is_frontmost())
            .and_then(|app| app.focused_window_id().ok())
        && let Some((_, entity)) = windows.find(focused_window_id)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(FocusedMarker);
    }

    commands.remove_resource::<Initializing>();
    commands.trigger(RestoreWindowState);
}

fn check_force_manage(config: &Config, process: &mut dyn ProcessApi) -> bool {
    if config.should_force_manage_process(process) {
        debug!(
            "Forcing management of launched process '{}' despite unobservable policy.",
            process.name()
        );
        process.force_manage(true);
        true
    } else {
        false
    }
}

/// Handles the event when a new application is launched. It creates a `Process` and `Application` object,
/// observes the application for events, and adds its windows to the manager.
/// This system processes `BProcess` entities marked with `FreshMarker`.
/// If the process is not yet ready, it continues observing it. If ready, it attempts to create and observe an `Application`.
/// A `Timeout` is added to the application if it takes too long to become observable.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for creating new application instances.
/// * `process_query` - A `Populated` query for `(Entity, &mut BProcess, Has<Children>)` with `With<FreshMarker>`.
/// * `commands` - Bevy commands to spawn entities and manage components.
pub(super) fn add_launched_process(
    window_manager: Res<WindowManager>,
    fresh_processes: Populated<(Entity, &mut BProcess, Has<Children>), With<FreshMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    const APP_OBSERVABLE_TIMEOUT: Duration = Duration::from_secs(10);
    let mut already_seen = HashSet::new();

    for (entity, mut process, children) in fresh_processes {
        let process = &mut *process.0;

        if !already_seen.insert(process.psn()) {
            continue;
        }

        let forced = check_force_manage(&config, process);
        if !process.ready() {
            // `ready()` may have just resolved `NSRunningApplication` for a
            // process that lacked one at launch, making its bundle ID available
            // for `manage = true` rules. Re-check once and retry readiness so
            // force-managed accessory apps are adopted immediately without
            // leaving an activationPolicy KVO observer behind.
            if forced || !check_force_manage(&config, process) || !process.ready() {
                continue;
            }
        }

        if children {
            // Process already has an attached Application, so finish.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(FreshMarker, PendingWindowRecovery)>();
            }
            continue;
        }

        let Ok(mut app) = window_manager.new_application(process) else {
            error!("creating aplication from process '{}'", process.name());
            return;
        };

        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(FreshMarker, PendingWindowRecovery)>();
        }

        // Process readiness precedes usable AX during Emacs startup.
        // Keep this Application even when subscriptions fail; poll windows separately.
        let observation = app.observe();
        let timeout = Timeout::new(
            APP_OBSERVABLE_TIMEOUT,
            Some(format!(
                "{app} did not become observable in {}s.",
                APP_OBSERVABLE_TIMEOUT.as_secs()
            )),
            &mut commands,
        );
        // Timing out AX discovery must not destroy the app's
        // observer. Slow Emacs startup can outlast this grace period.
        let timeout = Timeout {
            on_expire: Some(|entity| {
                entity.try_remove::<(FreshMarker, Timeout)>();
            }),
            ..timeout
        };
        let mut entity_commands = commands.spawn((
            app,
            FreshMarker,
            PendingWindowRecovery::default(),
            timeout,
            ChildOf(entity),
        ));
        if !matches!(observation, Ok(true)) {
            entity_commands.insert(PendingApplicationObservation);
            if observation.is_ok() {
                entity_commands.insert(AwaitingAccessibility::probe_now());
            }
            debug!(
                "retaining application with pending observers {}",
                process.name()
            );
        }
    }
}

/// Adds windows for a newly launched application.
/// This system processes `Application` entities marked with `FreshMarker`.
/// It queries the application's window list, filters out already existing windows, and triggers `SpawnWindowTrigger` events for new windows.
/// The `FreshMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `app_query` - A `Populated` query for `(&mut Application, Entity)` with `With<FreshMarker>`.
/// * `windows` - A query for all `Window` components, used to check for existing windows.
/// * `commands` - Bevy commands to spawn entities and manage components.
pub(super) fn add_launched_application(
    app_query: LaunchedApplications,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    // TODO: maybe refactor this with add_existing_application_windows()
    let find_window = |window_id| windows.find(window_id);

    for (app, entity, has_children) in app_query {
        let mut create_windows = app.window_list(&config);
        // Retain the non-existing windows, so they can be created.
        create_windows.retain(|window| find_window(window.id()).is_none());

        if !create_windows.is_empty() {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
            debug!(
                "spawn! (polling path found {} new windows for {entity})",
                create_windows.len(),
            );
            commands.trigger(SpawnWindowTrigger(create_windows));
        } else if has_children {
            // Windows were already created via AXCreated notification path.
            // Remove FreshMarker so the Timeout gets cleaned up.
            debug!("removing FreshMarker from {entity}: windows already created via AXCreated");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
        }
    }
}

/// Retry on the retained Application, preserving already registered callbacks.
pub(super) fn retry_application_observers(mut apps: RetryableObservations, mut commands: Commands) {
    for (entity, mut app) in &mut apps {
        let Ok(ready) = app.observe() else {
            continue;
        };
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        if ready {
            entity_commands.try_remove::<PendingApplicationObservation>();
            debug!("application observers ready for pid {}", app.pid());
        } else {
            entity_commands.try_insert(AwaitingAccessibility::probe_now());
        }
    }
}

/// Probes unresponsive applications on a worker thread, and retries their
/// observers on the main thread only after one answers.
pub(super) fn await_accessibility(
    mut waiting: Populated<(
        Entity,
        &mut Application,
        &mut AwaitingAccessibility,
        Has<Children>,
    )>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let now = time.elapsed();
    for (entity, mut app, mut state, has_windows) in &mut waiting {
        match &mut state.phase {
            ProbePhase::Resting(until) if now < *until => continue,
            ProbePhase::Resting(_) => {
                state.phase = ProbePhase::Probing(window_manager.probe_accessibility(app.pid()));
                continue;
            }
            ProbePhase::Probing(task) => match future::block_on(future::poll_once(task)) {
                None => continue,
                Some(false) => {
                    if !state.record_failed_probe(now) {
                        warn!(
                            "stopping accessibility probes for pid {} after {} unanswered attempts",
                            app.pid(),
                            AwaitingAccessibility::MAX_PROBES
                        );
                        stop_awaiting_accessibility(&mut commands, entity);
                    }
                    continue;
                }
                Some(true) => {}
            },
        }

        let observe_started = Instant::now();
        let observation = app.observe();
        let observe_stalled =
            observe_started.elapsed() >= AwaitingAccessibility::OBSERVE_STALL_THRESHOLD;
        if matches!(observation, Ok(false)) && observe_stalled {
            if !state.record_observe_stall(now) {
                warn!(
                    "stopping accessibility retries for pid {} after {} stalled observer registrations",
                    app.pid(),
                    AwaitingAccessibility::MAX_OBSERVE_STALLS
                );
                stop_awaiting_accessibility(&mut commands, entity);
            }
            continue;
        }
        // Nothing replays a creation missed while the application was stuck,
        // and a missing observer must not gate discovery of usable windows.
        let mut found_windows = false;
        if !has_windows {
            let windows = app.window_list(&config);
            if !windows.is_empty() {
                found_windows = true;
                commands.trigger(SpawnWindowTrigger(windows));
            }
        }
        if matches!(observation, Ok(false)) {
            if found_windows && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
            if !state.record_fast_observe_retry(now) {
                warn!(
                    "stopping accessibility retries for pid {} after {} partial observer registrations",
                    app.pid(),
                    AwaitingAccessibility::MAX_OBSERVE_RETRIES
                );
                stop_awaiting_accessibility(&mut commands, entity);
            }
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<AwaitingAccessibility>();
            if found_windows {
                entity_commands.try_remove::<FreshMarker>();
            }
            if observation.is_ok() {
                entity_commands.try_remove::<PendingApplicationObservation>();
                debug!("application observers ready for pid {}", app.pid());
            }
        }
    }
}

// Creation notifications can arrive while AX is unresponsive,
// or before update_frame can read a usable rect. Retaining an observer alone
// cannot replay that event. Retry newly launched applications with no managed
// children at one-second intervals for a bounded recovery window, and despawn
// headless or permanently unobservable processes once that window expires.
pub(super) fn recover_windowless_applications(
    mut apps: RecoverableApplications,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, app, child_of, recovery, pending_observation, unresponsive) in &mut apps {
        if let Some(app) = app
            && !unresponsive
        {
            let windows = app.window_list(&config);
            if !windows.is_empty() {
                commands.trigger(SpawnWindowTrigger(windows));
                continue;
            }
        }
        if let Some(mut recovery) = recovery {
            recovery.0 = recovery.0.saturating_sub(1);
            if recovery.0 > 0 {
                continue;
            }
            let despawn_target = if app.is_none() {
                Some(entity)
            } else if pending_observation {
                Some(child_of.map_or(entity, ChildOf::parent))
            } else {
                None
            };
            if let Some(target) = despawn_target {
                if let Ok(mut entity_commands) = commands.get_entity(target) {
                    entity_commands.try_despawn();
                }
            } else if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingWindowRecovery>();
            }
        }
    }
}

/// Cleans up entities which have been initializing for too long, specifically `BProcess` or `Application` entities.
/// This system removes the `Timeout` component from entities that are no longer `Fresh`.
///
/// This can be processes which are not yet observable or applications which keep failing to
/// register some of the observers.
///
/// # Arguments
///
/// * `cleanup` - A `Populated` query for `(Entity, Has<FreshMarker>, &Timeout)` components, targeting `BProcess` or `Application` entities.
/// * `commands` - Bevy commands to remove components.
pub(super) fn fresh_marker_cleanup(cleanup: TimedOutSpawns, mut commands: Commands) {
    for entity in cleanup {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            // Process was ready before the timer finished.
            entity_commands.try_remove::<Timeout>();
        }
    }
}

/// A Bevy system that ticks `Timeout` timers and despawns entities when their timers finish.
/// This system is responsible for cleaning up entities that have exceeded their allotted time for an operation.
///
/// # Arguments
///
/// * `timers` - A `Populated` query for `(Entity, &mut Timeout)` components.
/// * `clock` - The Bevy `Time` resource for getting the delta time.
/// * `commands` - Bevy commands to despawn entities.
pub(super) fn timeout_ticker(
    timers: Populated<(Entity, &mut Timeout)>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    for (entity, mut timeout) in timers {
        if timeout.timer.is_finished() {
            if let Some(system_id) = timeout.system_id.take() {
                commands.run_system(system_id);
                commands.unregister_system(system_id);
            }
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                if let Some(on_expire) = timeout.on_expire {
                    trace!("Expiring component timer on {entity}.");
                    on_expire(&mut entity_commands);
                } else {
                    trace!("Despawning entity {entity} due to timeout.");
                    entity_commands.try_despawn();
                }
            }
        } else {
            timeout.timer.tick(clock.delta());
        }
    }
}

/// Retries querying the focused window for applications that had a transient AX error
/// during `ApplicationFrontSwitched`. Runs each frame until success or timeout.
pub(super) fn retry_front_switch(
    retries: Populated<(Entity, &RetryFrontSwitch)>,
    applications: Query<&Application>,
    mut confirmed_focus: Option<ResMut<crate::ecs::triggers::ConfirmedAppFocus>>,
    mut commands: Commands,
) {
    for (entity, retry) in retries.iter() {
        let Ok(app) = applications.get(retry.0) else {
            // Application entity no longer exists, clean up.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        };
        if !app.is_frontmost() {
            // App is no longer frontmost — this retry is stale.
            debug!("Discarding stale front switch retry (app no longer frontmost).");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        }
        if let Ok(focused_id) = app.focused_window_id() {
            debug!("Front switch retry succeeded for window {focused_id}.");
            if let Some(confirmed) = confirmed_focus.as_mut() {
                confirmed.record(retry.0, focused_id);
            }
            commands.trigger(SendMessageTrigger(Event::WindowFocused {
                window_id: focused_id,
            }));
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
        }
        // Otherwise, let timeout_ticker handle expiry.
    }
}

/// Upper bound on the timestep fed into [`ease_out_factor`].
///
/// When the event loop wakes from an idle sleep (up to 500ms, or 2s in low
/// power mode), `Time::delta_secs_f64()` reports the entire sleep duration on
/// the wakeup frame. Feeding that straight into the exponential decay would
/// consume almost the entire distance on Frame 0 and turn the animation into a
/// single-frame jump. Cap each frame's step to a 30fps tick (matching the
/// scroll integrator's `MAX_STEP_SECS`) so the wakeup frame steps smoothly.
const MAX_ANIMATION_STEP_SECS: f64 = 1.0 / 30.0;

/// Keep fractional progress between OS pixel writes. Rounding the integrator's
/// input every frame otherwise discards small steps and can stall indefinitely.
#[derive(Default)]
pub(super) struct AnimationProgress {
    precise: Vec2,
    written: IVec2,
}

impl AnimationProgress {
    fn step(&mut self, current: IVec2, target: IVec2, t: f32, reset: bool) -> (IVec2, bool) {
        if reset || self.written != current {
            self.precise = current.as_vec2();
        }
        self.precise = self.precise.lerp(target.as_vec2(), t);
        let finished = (target.as_vec2() - self.precise).length() <= ANIMATE_SNAP_THRESHOLD;
        self.written = if finished {
            target
        } else {
            self.precise.round().as_ivec2()
        };
        (self.written, finished)
    }
}

/// Animates window movement.
/// Fraction of the remaining distance an exponential ease-out consumes in a
/// frame, given a decay `rate` (per second) and the frame's `delta` in seconds.
/// Shared by the reposition and resize animators so the two never drift out of step.
#[allow(
    clippy::cast_possible_truncation,
    reason = "clamped to [0, 1], well within f32's range; only sub-pixel precision is lost"
)]
fn ease_out_factor(rate: f64, delta: f64) -> f32 {
    let delta = delta.min(MAX_ANIMATION_STEP_SECS);
    (1.0 - (-rate * delta).exp()).clamp(0.0, 1.0) as f32
}

/// Till when windows move and resize at once instead of animating there, while
/// a client shows the layout itself over them, as an overview does: what they
/// would slide through is hidden, and every frame of a resize waits for the
/// app to take it. Moves don't: they go through the [`PositionWriter`].
/// [`Request::InstantMoves`](crate::types::wire::Request::InstantMoves).
/// Counted in [`Time::elapsed`].
#[derive(Default, Resource)]
pub(crate) struct InstantMoves(Option<Duration>);

impl InstantMoves {
    fn live(&self, now: Duration) -> bool {
        self.0.is_some_and(|until| now < until)
    }

    /// The fraction of the way a frame takes: all of it while live.
    fn factor(&self, rate: f64, time: &Time) -> f32 {
        if self.live(time.elapsed()) {
            1.0
        } else {
            ease_out_factor(rate, time.delta_secs_f64())
        }
    }
}

pub(super) fn has_instant_moves_event(mut events: MessageReader<Event>) -> bool {
    crate::ecs::drain_any_message(&mut events, |event| matches!(event, Event::InstantMoves(_)))
}

/// Takes a client's [`Event::InstantMoves`].
pub(super) fn take_instant_moves(
    mut messages: MessageReader<Event>,
    mut instant: ResMut<InstantMoves>,
    time: Res<Time>,
) {
    let now = time.elapsed();
    for message in messages.read() {
        let Event::InstantMoves(span) = message else {
            continue;
        };
        let was = instant.live(now);
        instant.0 = (!span.is_zero()).then(|| now.saturating_add(*span));
        if was != instant.live(now) {
            info!("moves {}", if was { "animated" } else { "instant" });
        }
    }
}

fn step_animated_property<Marker: bevy::ecs::component::Component>(
    entity: Entity,
    current: &mut IVec2,
    target: IVec2,
    reset: bool,
    t: f32,
    progress: &mut EntityHashMap<AnimationProgress>,
    commands: &mut Commands,
) {
    let (next, finished) = progress
        .entry(entity)
        .or_default()
        .step(*current, target, t, reset);
    trace!("entity {entity} source {current} dest {target} t {t:.3} -> {next}");
    if *current != next {
        *current = next;
    }
    if finished {
        progress.remove(&entity);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<Marker>();
        }
    }
}

fn animation_factor(
    rate: f64,
    time: &Time,
    instant: &InstantMoves,
    overview: Option<&crate::ecs::overview::OverviewPhase>,
) -> f32 {
    if overview.is_some_and(|phase| phase.hides_windows()) {
        1.0
    } else {
        instant.factor(rate, time)
    }
}

/// Smoothly moves entities toward their [`RepositionMarker`] target positions.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_entities(
    animate: Populated<(
        &mut Position,
        Entity,
        bevy::ecs::change_detection::Ref<RepositionMarker>,
    )>,
    time: Res<Time>,
    config: Res<Config>,
    instant: Res<InstantMoves>,
    overview: Option<Res<crate::ecs::overview::OverviewPhase>>,
    mut commands: Commands,
    mut progress: Local<EntityHashMap<AnimationProgress>>,
) {
    progress.retain(|entity, _| animate.contains(*entity));
    // Frame-rate-independent exponential smoothing (ease-out).
    // `animation_speed` is the decay rate (per second); higher = snappier.
    let t = animation_factor(
        config.animation_speed(),
        &time,
        &instant,
        overview.as_deref(),
    );

    for (mut position, entity, marker) in animate {
        step_animated_property::<RepositionMarker>(
            entity,
            &mut position.0,
            marker.0,
            marker.is_added(),
            t,
            &mut progress,
            &mut commands,
        );
    }
}

/// Smoothly resizes entities toward their [`ResizeMarker`] target dimensions.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_resize_entities(
    animate: Populated<(
        &mut Bounds,
        Entity,
        bevy::ecs::change_detection::Ref<ResizeMarker>,
    )>,
    time: Res<Time>,
    config: Res<Config>,
    instant: Res<InstantMoves>,
    overview: Option<Res<crate::ecs::overview::OverviewPhase>>,
    mut commands: Commands,
    mut progress: Local<EntityHashMap<AnimationProgress>>,
) {
    progress.retain(|entity, _| animate.contains(*entity));
    let t = animation_factor(
        config.animation_speed(),
        &time,
        &instant,
        overview.as_deref(),
    );

    for (mut bounds, entity, marker) in animate {
        step_animated_property::<ResizeMarker>(
            entity,
            &mut bounds.0,
            marker.0,
            marker.is_added(),
            t,
            &mut progress,
            &mut commands,
        );
    }
}

/// Republishes the pointer, gesture, and overview events onto [`InputEvent`]
/// and [`OverviewEvent`] so downstream systems do not have to sift the whole
/// stream for them every frame.
///
/// Runs right after [`pump_events`], which is what puts this frame's events on
/// the stream in the first place.
pub(crate) fn demux_input_events(
    mut messages: MessageReader<Event>,
    mut input: MessageWriter<InputEvent>,
    mut overview: MessageWriter<OverviewEvent>,
    overview_phase: Option<Res<crate::ecs::overview::OverviewPhase>>,
) {
    let mut overview_active = overview_phase.is_some_and(|phase| phase.is_active());
    for event in messages.read() {
        if event.is_input() {
            input.write(InputEvent(event.clone()));
        }
        if event.is_overview() {
            overview_active = true;
            overview.write(OverviewEvent(event.clone()));
        } else if overview_active
            && (event.invalidates_overview()
                || event.moves_overview_selection()
                || matches!(event, Event::WindowTitleChanged { .. }))
        {
            overview.write(OverviewEvent(event.clone()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_events(
    mut exit: MessageWriter<AppExit>,
    mut messages: MessageWriter<Event>,
    low_power_mode: Option<Res<LowPowerMode>>,
    incoming_events: Option<NonSend<Receiver<Event>>>,
    platform: Option<NonSendMut<Pin<Box<PlatformCallbacks>>>>,
    activity: FrameActivity,
    active_display: Query<&Display, With<ActiveDisplayMarker>>,
    mut timeout: Local<u32>,
    mut last_tap_check: Local<Option<Instant>>,
    mut received_events: Local<Vec<Event>>,
) {
    let Some((ref mut platform, incoming_events)) = platform.zip(incoming_events) else {
        // No platform interface or incoming event pipe - probably executing in a unit test.
        return;
    };

    // Paced passes wait for the display. Idle passes retain the event-driven
    // timeout so input or IPC can wake them immediately, clamped to any
    // pending deferred restore or desktop poll deadline before sleeping.
    let paced_display = activity
        .has_layout_motion()
        .then(|| active_display.single().ok().map(Display::id))
        .flatten();
    let wait_ms = (*timeout)
        .min(crate::manager::next_enhanced_ui_restore_timeout_ms().unwrap_or(u32::MAX))
        .min(activity.desktop_poll_timeout_ms().unwrap_or(u32::MAX))
        .min(activity.pending_focus_timeout_ms().unwrap_or(u32::MAX))
        .min(
            activity
                .pending_viewport_refresh_timeout_ms()
                .unwrap_or(u32::MAX),
        );
    platform.pump_cocoa_event_loop(f64::from(wait_ms) / 1000.0, paced_display);

    received_events.clear();
    let mut deadline: Option<Instant> = None;
    let mut pending_mouse = None;
    let mut woke = false;

    // `true` when the channel went quiet, `false` when a cap sent us home with
    // events still queued. Only the quiet case may back the poll timeout off.
    let drained = loop {
        // Checked before the receive so a burst cannot keep extending the stay:
        // whatever is left stays in the channel for the next frame.
        if received_events.len() >= PUMP_MAX_EVENTS
            || deadline.is_some_and(|limit| Instant::now() >= limit)
        {
            trace!(
                "pump_events: yielding the frame with {} events taken",
                received_events.len()
            );
            break false;
        }

        // Non-blocking drain: the Cocoa pump above already did this frame's
        // sleeping, so an empty channel means we can proceed immediately
        // without paying an extra millisecond of wait latency.
        match incoming_events.try_recv() {
            Ok(Event::Exit) | Err(TryRecvError::Disconnected) => {
                exit.write(AppExit::Success);
                return;
            }
            Ok(event) => {
                deadline.get_or_insert_with(|| Instant::now() + PUMP_BUDGET);
                woke |= matches!(event, Event::SystemWoke { .. } | Event::ScreenUnlocked);
                if matches!(event, Event::MouseMoved { .. }) {
                    pending_mouse = Some(event);
                } else {
                    received_events.extend(pending_mouse.take());
                    received_events.push(event);
                }
                *timeout = LOOP_TIMEOUT_STEP;
            }
            Err(TryRecvError::Empty) => break true,
        }
    };

    received_events.extend(pending_mouse.take());
    if !received_events.is_empty() {
        messages.write_batch(received_events.drain(..));
    }

    if drained {
        let frame_active = activity.mid_frame() || activity.is_verifying();
        let low_power = low_power_mode.is_some_and(|low_power| low_power.0);
        let timeout_limit = if frame_active {
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        } else if low_power {
            LOOP_MAX_TIMEOUT_LOWPOWER_MS
        } else {
            LOOP_MAX_TIMEOUT_MS
        };
        *timeout = next_pump_timeout(*timeout, timeout_limit);
    } else {
        // Still backed up: come straight back rather than sleeping on it.
        *timeout = LOOP_TIMEOUT_STEP;
    }

    // macOS can invalidate the event tap while the machine sleeps without ever
    // notifying the callback, which kills every keybinding, click and swipe
    // while the socket and the layout engine carry on as normal. Waking is the
    // usual trigger, so sweep on a slow timer too for the deaths without one.
    if woke || last_tap_check.is_none_or(|last| last.elapsed() >= TAP_HEALTH_CHECK_INTERVAL) {
        *last_tap_check = Some(Instant::now());
        match platform.ensure_input_tap_alive() {
            TapHealth::Healthy => {}
            health => warn!("input tap not healthy (woke={woke}), recovery: {health:?}"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::TRACE, skip_all)]
pub(crate) fn window_resized_update_frame(
    mut messages: MessageReader<Event>,
    mut rechecks: MessageReader<RecheckFrameEvent>,
    mut windows: ResizableWindows,
    mut workspaces: Query<(&LayoutStrip, &mut Position, Option<&ChildOf>)>,
    displays: DisplayViewports,
    drag: Res<crate::ecs::drag::WindowDrag>,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut seen: Vec<WinID> = Vec::new();
    let window_ids = messages
        .read()
        .filter_map(|event| match event {
            Event::WindowResized { window_id } => Some(*window_id),
            _ => None,
        })
        .chain(rechecks.read().filter_map(|event| match event {
            RecheckFrameEvent::Resized(window_id) => Some(*window_id),
            RecheckFrameEvent::Moved(_) => None,
        }));
    for window_id in window_ids {
        if seen.contains(&window_id) {
            continue;
        }
        seen.push(window_id);

        let Some((mut window, entity, position, mut bounds, unmanaged, resizing, writing)) =
            windows.iter_mut().find(|window| window.0.id() == window_id)
        else {
            continue;
        };
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        // Our own resize, echoed back: `commit_window_size` requested this size
        // and `animate_resize_entities` is still stepping toward it, so reading
        // the echo in here would fight the animation producing that difference.
        // Only a resize we did not initiate is new information.
        if resizing || drag.holds(entity) {
            continue;
        }
        let active_strip = workspaces
            .iter_mut()
            .find(|(strip, ..)| strip.contains(entity));
        if active_strip
            .as_ref()
            .is_some_and(|(strip, ..)| strip.is_parked_tab(entity))
        {
            continue;
        }
        if writing {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(RecheckSize);
            }
            continue;
        }
        let Ok(new_frame) = window.update_frame() else {
            continue;
        };
        let tabbed = active_strip
            .as_ref()
            .is_some_and(|strip| strip.0.tabbed(entity));

        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        if old_frame.size() != new_frame.size() {
            if tabbed {
                bounds.bypass_change_detection().0 = new_frame.size();
            } else {
                bounds.0 = new_frame.size();
            }
            // Dragging an edge is a deliberate width change. Other resizes of
            // the window, an app's own among them, don't replace the share.
            if old_frame.width() != new_frame.width()
                && drag.resizing_by_hand(entity, time.elapsed())
                && let Some((strip, _, parent)) = active_strip.as_ref()
                && let Some(viewport) = displays.viewport_of(*parent, &config)
            {
                let share = f64::from(new_frame.width()) / f64::from(viewport.width());
                for member in strip.column_members(entity) {
                    commands.set_width_share(member, share);
                    commands.clear_full_width(member);
                }
            }
        }

        // If the window was resized, shift LayoutStrip slightly to avoid moving right corner.
        let Some((strip, mut strip_position, _)) = active_strip else {
            // Floating window, don't nudge the strip.
            continue;
        };
        if tabbed {
            // Native tabs share a single layout slot. Keep the strip anchored
            // and let the tab sync/layout systems propagate the new size.
            continue;
        }

        if old_frame.min.x != new_frame.min.x {
            let shift = (old_frame.size() - new_frame.size()).with_y(0);
            // Search marke: reposition_entity - Updating position directly to reduce jitter.
            strip_position.0.x += shift.x;
        }

        // When the user drags the top edge of a stacked window, we adjust the window above to
        // accomodate.
        let diff = old_frame.min.y - new_frame.min.y;
        if diff.abs() > 0
            && let Some(above_entity) = strip.above(entity)
            && let Ok((_, _, _, mut above_bounds, ..)) = windows.get_mut(above_entity)
            && above_bounds.0.y - diff > 200
        {
            above_bounds.0.y -= diff;
        }
    }
}

/// Normal macOS titlebar clamping shifts a parked window upward by ~22-50 px
/// while keeping it tucked at the display edge. Anything pushed horizontally
/// off its parked x (left into the display or right onto a neighboring display)
/// or shifted outside the vertical titlebar-clamp window is an escape.
const PARKED_VERTICAL_CLAMP_TOLERANCE: i32 = 120;

/// Reports whether a parked window (on a hidden virtual strip or as an
/// inactive tab) left its parked slot rather than merely being clamped
/// vertically upward for its titlebar.
pub(crate) fn parked_window_escaped(
    is_parked_strip: bool,
    target: Origin,
    observed: Origin,
) -> bool {
    observed.x != target.x
        || (is_parked_strip
            && (observed.y < target.y - PARKED_VERTICAL_CLAMP_TOLERANCE || observed.y > target.y))
}

/// Reports whether a window's live OS origin matches its ECS `Position` closely
/// enough for [`verify_window_position`] to stop retrying. Parked windows allow
/// macOS's upward titlebar clamping so already-parked windows converge on the
/// first check instead of burning retries.
fn position_converged(
    strip_parked: bool,
    parked_tab: bool,
    target: Origin,
    observed: Origin,
) -> bool {
    if strip_parked || parked_tab {
        !parked_window_escaped(strip_parked, target, observed)
    } else {
        observed == target
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(crate) fn window_moved_update_frame(
    mut messages: MessageReader<Event>,
    mut rechecks: MessageReader<RecheckFrameEvent>,
    mut windows: MovableWindows,
    strips: StripMotion,
    mut commands: Commands,
) {
    let mut seen: Vec<WinID> = Vec::new();
    let window_ids = messages
        .read()
        .filter_map(|event| match event {
            Event::WindowMoved { window_id } => Some(*window_id),
            _ => None,
        })
        .chain(rechecks.read().filter_map(|event| match event {
            RecheckFrameEvent::Moved(window_id) => Some(*window_id),
            RecheckFrameEvent::Resized(_) => None,
        }));
    for window_id in window_ids {
        if seen.contains(&window_id) {
            continue;
        }
        seen.push(window_id);
        trace!("window {window_id} moved");

        let Some((
            entity,
            mut window,
            mut position,
            bounds,
            unmanaged,
            repositioning,
            verifying,
            parked_tab,
            suppressed,
            writing,
        )) = windows
            .iter_mut()
            .find(|(_, window, ..)| window.id() == window_id)
        else {
            continue;
        };
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        // Our own move, echoed back: `animate_entities` lerps from the current
        // `Position`, so overwriting it with the echoed frame mid-animation
        // restarts each step from behind, and the two chase each other.
        // Verification skips unmanaged windows, so one left pending on a window
        // that has since floated would never finish and would freeze its position.
        if repositioning || (verifying && unmanaged.is_none()) {
            continue;
        }
        let strip_state = strips
            .iter()
            .find(|(strip, ..)| strip.contains(entity))
            .map(|(_, parked, repositioning, scrolling)| (parked, repositioning, scrolling));
        if strip_state.is_some_and(|(_, repositioning, _)| repositioning) {
            continue;
        }
        if writing || strip_state.is_some_and(|(.., scrolling)| scrolling) {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(RecheckPosition);
            }
            continue;
        }
        let Ok(new_frame) = window.update_frame() else {
            continue;
        };

        let strip_parked = strip_state.is_some_and(|(parked, ..)| parked);
        // A tab marker can outlive the window's tiling; an unmanaged window
        // is nobody's to park.
        if (strip_parked || parked_tab) && unmanaged.is_none() {
            if parked_window_escaped(strip_parked, position.0, new_frame.min) {
                if suppressed.is_none_or(|suppressed| suppressed.0 != new_frame.min) {
                    info!(
                        "parked window {window_id} escaped to {}, re-parking to {}",
                        new_frame.min, position.0,
                    );
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands
                            .try_remove::<ReparkSuppressed>()
                            .try_insert(VerifyWindowPosition::default());
                    }
                }
            } else if suppressed.is_some()
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<ReparkSuppressed>();
            }
            continue;
        }

        if suppressed.is_some()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<ReparkSuppressed>();
        }
        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        if old_frame.min != new_frame.min {
            position.0 = new_frame.min;
        }
    }
}

/// Lets go of windows whose last move has landed. Runs before anything reads a
/// frame, so one answer holds for the whole frame.
///
/// A window that also waits for a resize is let go right before the commits
/// instead. Its real size is still the old one, and a system that read it any
/// earlier would undo the resize.
pub(super) fn settle_position_writes<F: QueryFilter + 'static>(
    pending: Populated<(Entity, &Window), (With<PendingPositionWrite>, F)>,
    writer: Res<PositionWriter>,
    mut commands: Commands,
) {
    for (entity, window) in &pending {
        let writing = window
            .pid()
            .is_ok_and(|pid| writer.is_pending(pid, window.id()));
        if !writing && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<PendingPositionWrite>();
        }
    }
}

type RecheckedFrames<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Window,
        Has<RecheckPosition>,
        Has<RecheckSize>,
    ),
    (
        Or<(With<RecheckPosition>, With<RecheckSize>)>,
        Without<PendingPositionWrite>,
    ),
>;

/// Replays the moves and resizes that were reported while a window could not
/// be read, so a change the app made itself is not lost. Waits for the layout
/// to come to rest: one read per motion, and none while a slow app could hold
/// up the frames of the others.
pub(super) fn recheck_settled_frames(
    windows: RecheckedFrames,
    motion: LayoutMotion,
    mut rechecks: MessageWriter<RecheckFrameEvent>,
    mut commands: Commands,
) {
    if motion.layout_is_changing() {
        return;
    }
    for (entity, window, moved, resized) in &windows {
        let window_id = window.id();
        if resized {
            rechecks.write(RecheckFrameEvent::Resized(window_id));
        }
        if moved {
            rechecks.write(RecheckFrameEvent::Moved(window_id));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(RecheckPosition, RecheckSize)>();
        }
    }
}

/// Spawns a process that was already running at startup. One that isn't
/// Regular yet, such as an app keeping its Dock icon hidden while it sits in
/// the menu bar, is kept with its activation policy watched (`ready` arms
/// that), so it is adopted when it turns Regular, as a launched one is.
pub(crate) fn spawn_initial_process(mut process: BProcess, forced: bool, commands: &mut Commands) {
    if process.is_observable() || forced {
        if forced {
            debug!(
                "Forcing management of existing process '{}' despite unobservable policy.",
                process.name()
            );
            process.force_manage(true);
        } else {
            debug!("Adding existing process {}", process.name());
        }
        commands.spawn((ExistingMarker, process));
    } else if process.ready() {
        // Turned Regular since `is_observable` asked.
        commands.spawn((ExistingMarker, process));
    } else {
        debug!(
            "Existing application '{}' is not observable yet, watching its activation policy.",
            process.name(),
        );
        commands.spawn(process);
    }
}

pub(crate) fn gather_initial_processes(
    receiver: Option<NonSendMut<Receiver<Event>>>,
    existing_config: Option<Res<Config>>,
    mut displays: Query<&mut Display>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(receiver) = receiver else {
        // Probably running in a mock environment, ignore.
        return;
    };
    let mut initial_processes: Vec<BProcess> = Vec::new();
    let mut toml_config = None;
    let mut exiting = false;
    loop {
        match receiver.recv() {
            Ok(Event::ProcessesLoaded) => break,
            Ok(
                Event::Exit
                | Event::Command {
                    command: Command::Quit,
                },
            ) => {
                exiting = true;
            }
            Err(_) => {
                exiting = true;
                break;
            }
            Ok(Event::ApplicationLaunched { psn, observer }) => {
                if !exiting {
                    let process: BProcess = Process::new(&psn, observer.clone()).into();
                    if process.pid() != 0 {
                        initial_processes.push(process);
                    } else {
                        debug!("Skipping process with PID 0 (likely kernel_task).");
                    }
                }
            }
            Ok(Event::InitialConfig(config)) => {
                toml_config = Some(config);
            }
            Ok(event) => warn!("Stray event during initial process gathering: {event:?}"),
        }
    }

    // Always ensure `Config` is present even when exiting: Bevy runs the rest
    // of `Startup` (`initialise_workspaces`) and the first frame before
    // `autorelease_runner` checks `app.should_exit()`.
    //
    // The input event tap holds its own clone of the `Config` handle from
    // `InitialConfig` and reads swipe/scroll settings off it per event. A Lua
    // `paneru.setup{...}` builds a fresh handle, so its settings must be
    // published into the tap's existing handle rather than replacing it, or
    // gestures would keep reading stale settings.
    match (existing_config.as_deref(), toml_config.clone()) {
        #[cfg(feature = "lua")]
        (Some(lua_config), Some(shared)) => {
            shared.replace_inner_from(lua_config);
            commands.insert_resource(shared);
        }
        (None, Some(config)) => commands.insert_resource(config),
        (None, None) if exiting => {
            if let Ok(defaults) = Config::defaults() {
                commands.insert_resource(defaults);
            }
        }
        _ => {}
    }

    if exiting {
        exit.write(AppExit::Success);
        return;
    }

    // A Lua `paneru.setup{...}` config is inserted at build time and wins; the
    // TOML config drained from the channel is only the fallback. Use whichever
    // is authoritative for the force-manage and menubar decisions below.
    let effective = existing_config.as_deref().cloned().or(toml_config);

    if let Some(config) = &effective {
        let height = config.menubar_height();
        for mut display in &mut displays {
            display.set_menubar_height_override(height);
        }
    }

    while let Some(process) = initial_processes.pop() {
        let forced = effective
            .as_ref()
            .is_some_and(|c| c.should_force_manage_process(&**process));
        spawn_initial_process(process, forced, &mut commands);
    }
}

#[derive(Default)]
pub(super) struct OverlayWindowConfigCache {
    window_id: Option<WinID>,
    focused_border_radius: Option<f64>,
    detected_border_radius: Option<f64>,
    fullscreen_window_id: Option<WinID>,
    is_full_screen: bool,
    /// Cached floating-window Space membership `(window_id, space_id, on_space)`,
    /// cleared on workspace activation or overlay hide so moving/resizing a
    /// floating window does not query `SkyLight` on every frame.
    floating_on_space: Option<(WinID, crate::platform::WorkspaceId, bool)>,
}

type FocusedExternalResize<'w, 's> =
    Query<'w, 's, (), (With<FocusedMarker>, Changed<Bounds>, Without<ResizeMarker>)>;

impl OverlayWindowConfigCache {
    /// Returns the focused window's fullscreen state, re-probing AX only when
    /// focus, non-animated window bounds, or active workspace changed rather
    /// than on every animation step.
    fn resolve_fullscreen(
        &mut self,
        window_id: WinID,
        bounds_changed: bool,
        workspace_activated: bool,
        probe: impl FnOnce() -> bool,
    ) -> bool {
        if self.fullscreen_window_id != Some(window_id) || bounds_changed || workspace_activated {
            self.fullscreen_window_id = Some(window_id);
            self.is_full_screen = probe();
        }
        self.is_full_screen
    }

    fn resolve_floating_on_space(
        &mut self,
        window_id: WinID,
        space_id: crate::platform::WorkspaceId,
        workspace_activated: bool,
        probe: impl FnOnce() -> bool,
    ) -> bool {
        if !workspace_activated
            && let Some((cached_wid, cached_space, on_space)) = self.floating_on_space
            && cached_wid == window_id
            && cached_space == space_id
        {
            return on_space;
        }
        let on_space = probe();
        self.floating_on_space = Some((window_id, space_id, on_space));
        on_space
    }

    fn refresh_border_radius(
        &mut self,
        entity: Entity,
        window: &Window,
        windows: &Windows,
        applications: &Query<&Application>,
        config: &Config,
    ) -> bool {
        let focused_window_id = window.id();
        let focused_border_radius = if config.has_border_radius_rules() {
            let Some(parent) = windows.parent(entity) else {
                return false;
            };
            let Ok(app) = applications.get(parent) else {
                return false;
            };
            WindowProperties::new(app, window, config).border_radius()
        } else {
            None
        };
        let detected_border_radius = match config.border_radius() {
            BorderRadiusOption::Auto => window.border_radius(),
            BorderRadiusOption::Value(_) => None,
        };
        self.window_id = Some(focused_window_id);
        self.focused_border_radius = focused_border_radius;
        self.detected_border_radius = detected_border_radius;
        true
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_overlays(
    active_workspace: Populated<(
        Has<Scrolling>,
        &LayoutStrip,
        bevy::ecs::change_detection::Ref<ActiveWorkspaceMarker>,
    )>,
    focused_resized: FocusedExternalResize,
    windows: Windows,
    applications: Query<&Application>,
    overlay_mgr: Option<NonSendMut<OverlayManager>>,
    drag: Option<Res<crate::ecs::drag::WindowDrag>>,
    mission_control_active: Res<MissionControlActive>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
    mut window_config_cache: Local<OverlayWindowConfigCache>,
    window_manager: Res<WindowManager>,
) {
    use crate::overlay::BorderParams;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let Some(mut overlay_mgr) = overlay_mgr else {
        return;
    };

    let dim_opacity = config.dim_inactive_opacity();
    let border_enabled = config.border_active_window();

    // Hide overlays during swipe, title-bar drag, mission control, native
    // fullscreen spaces, or briefly after a space change (macOS space-switch animation).
    let Some((swiping, active_strip, active_marker)) = active_workspace.iter().next() else {
        return;
    };

    if swiping
        || drag.is_some_and(|drag| drag.dragging())
        || mission_control_active.0
        || active_strip.is_fullscreen()
    {
        window_config_cache.floating_on_space = None;
        overlay_mgr.hide_all();
        return;
    }

    if dim_opacity == 0.0 && !border_enabled {
        overlay_mgr.remove_all();
        return;
    }

    let Some((window, entity)) = windows.focused() else {
        // The last window was closed — do not leave its border on the empty desktop.
        window_config_cache.floating_on_space = None;
        overlay_mgr.hide_all();
        return;
    };
    let focused_window_id = window.id();
    let workspace_activated = active_marker.is_added();
    let is_full_screen = window_config_cache.resolve_fullscreen(
        focused_window_id,
        !focused_resized.is_empty(),
        workspace_activated,
        || window.is_full_screen(),
    );
    let show_overlay = !is_full_screen
        && (active_strip.contains(entity)
            // if the window is floating, check whether it's present in the workspace.
            || window_config_cache.resolve_floating_on_space(
                focused_window_id,
                active_strip.id(),
                workspace_activated,
                || {
                    window_manager
                        .windows_in_workspace(active_strip.id())
                        .is_ok_and(|ids| ids.contains(&focused_window_id))
                },
            ));

    if !show_overlay {
        // No managed window on the active workspace has focus — hide the overlay rather than
        // dimming everything or drawing a ghost border around an off-screen window.
        overlay_mgr.hide_all();
        return;
    }

    // Find the focused managed window's absolute CG frame.
    let frame = window.visual_frame();
    let focused_abs_cg = Some(NSRect::new(
        NSPoint::new(f64::from(frame.min.x), f64::from(frame.min.y)),
        NSSize::new(f64::from(frame.width()), f64::from(frame.height())),
    ));

    let border_params = if border_enabled {
        if (window_config_cache.window_id != Some(focused_window_id) || config.is_changed())
            && !window_config_cache.refresh_border_radius(
                entity,
                window,
                &windows,
                &applications,
                &config,
            )
        {
            return;
        }

        let calculated_radius = match config.border_radius() {
            BorderRadiusOption::Auto => window_config_cache.detected_border_radius.unwrap_or(10.0),
            BorderRadiusOption::Value(value) => value.max(0.0),
        };

        Some(BorderParams {
            color: config.border_color(theme.is_some_and(|theme| theme.is_dark)),
            opacity: config.border_opacity(),
            width: config.border_width(),
            radius: window_config_cache
                .focused_border_radius
                .unwrap_or(calculated_radius),
        })
    } else {
        window_config_cache.window_id = None;
        None
    };

    let dim_color = config.dim_inactive_color();
    overlay_mgr.update(
        dim_opacity,
        dim_color,
        focused_abs_cg,
        border_params.as_ref(),
    );
}

/// Rebuilds the tab indicators, one per tabbed `Column::Stack` on each
/// display's active workspace.
pub(super) fn update_tab_indicators(
    active_strips: Query<(Has<Scrolling>, &LayoutStrip, &ChildOf), With<ActiveWorkspaceMarker>>,
    displays: DisplayViewports,
    windows: Windows,
    tab_indicator_mgr: Option<NonSendMut<TabIndicatorManager>>,
    mission_control_active: Res<MissionControlActive>,
    config: Res<Config>,
) {
    let Some(mut manager) = tab_indicator_mgr else {
        return;
    };

    if !config.tab_indicator_enabled() || mission_control_active.0 {
        manager.remove_all();
        return;
    }

    let layout = TabIndicatorLayout {
        position: config.tab_indicator_position(),
        #[allow(clippy::cast_possible_truncation)]
        width: config.tab_indicator_width() as i32,
        #[allow(clippy::cast_possible_truncation)]
        gap: config.tab_indicator_gap() as i32,
        #[allow(clippy::cast_possible_truncation)]
        segment_gap: config.tab_indicator_segment_gap() as i32,
    };

    let sliver_width = config.sliver_width();
    let mut groups = Vec::new();
    for (swiping, strip, child_of) in &active_strips {
        if swiping || !strip.has_tabbed_stacks() || strip.is_fullscreen() {
            continue;
        }
        let Some(viewport) = displays.viewport_of(Some(child_of), &config) else {
            continue;
        };
        for column in strip.columns() {
            let Column::Stack(items) = column else {
                continue;
            };
            let Some(first) = column.top() else {
                continue;
            };
            let Some(active_entity) = strip.active_tab(first) else {
                continue;
            };
            let Some(active_window) = windows.get(active_entity) else {
                continue;
            };

            // `Window::frame()` includes padding; strip it as `update_overlays`
            // does, or the indicator drifts toward the neighboring column.
            let column_rect = active_window.visual_frame();

            // Skip columns scrolled out of the viewport (beyond the
            // off-screen sliver).
            if !crate::tab_indicator::column_is_visible(column_rect, viewport, sliver_width) {
                continue;
            }

            let mut active_index = None;
            let mut window_ids = Vec::with_capacity(items.len());
            for (idx, entity) in items.iter().flat_map(StackItem::window_iter).enumerate() {
                let Some(window) = windows.get(entity) else {
                    window_ids.clear();
                    break;
                };
                if entity == active_entity {
                    active_index = Some(idx);
                }
                window_ids.push(window.id());
            }
            let Some(active_index) = active_index.filter(|_| window_ids.len() >= 2) else {
                continue;
            };

            groups.push(TabIndicatorGroup {
                column_rect,
                window_ids,
                active_index,
            });
        }
    }

    manager.update(
        &groups,
        &layout,
        config.tab_indicator_active_color(),
        config.tab_indicator_inactive_color(),
    );
}

/// Windows whose position and size both changed on the same tick.
type ShrinkingWindows<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static mut Window, &'static Bounds),
    (
        Or<((Changed<Bounds>, Changed<Position>), With<CommitAfterWrite>)>,
        Without<PendingPositionWrite>,
    ),
>;

/// Runs `action` inside an `autoreleasepool` for every entity in `selected` —
/// inline when there is a single target (avoiding task-pool overhead) and in
/// 1-window-per-task parallel batches when multiple AX IPC calls must overlap.
fn commit_selected_windows<D, F>(
    query: &mut Populated<D, F>,
    selected: &EntityHashSet,
    entity_of: impl Fn(&D::Item<'_, '_>) -> Entity + Sync,
    action: impl Fn(D::Item<'_, '_>) + Sync,
) where
    D: bevy::ecs::query::QueryData + bevy::ecs::query::IterQueryData,
    F: bevy::ecs::query::QueryFilter,
{
    match selected.len() {
        0 => {}
        1 => {
            if let Some(&entity) = selected.iter().next()
                && let Ok(item) = query.get_mut(entity)
            {
                objc2::rc::autoreleasepool(|_| action(item));
            }
        }
        _ => {
            // `par_iter_mut` runs on `ComputeTaskPool` worker threads, which have
            // no `CFRunLoop` to drain autorelease pools. Force 1 window per task:
            // each AX call is I/O-bound (0.5-50 ms), so coarse batching would
            // serialize fast apps behind a slow app in the same batch.
            query
                .par_iter_mut()
                .batching_strategy(bevy::ecs::batching::BatchingStrategy::fixed(1))
                .for_each(|item| {
                    if selected.contains(&entity_of(&item)) {
                        objc2::rc::autoreleasepool(|_| action(item));
                    }
                });
        }
    }
}

/// Shrinks any axis getting smaller before [`commit_window_position`] moves a
/// window whose `Position` and `Bounds` both changed on the same tick.
///
/// Moving a full-height window downward into a stacked slot before shrinking
/// it pushes its bottom half past the display boundary (and onto the lower
/// monitor in a vertical dual-display setup), where macOS/`AppKit` can clamp
/// the subsequent vertical shrink. Growing axes still wait until after
/// [`commit_window_position`] in [`commit_window_size`] so unstacking and
/// stack-to-tabbed expansions move to the top of the column first.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_shrink(
    drag: Res<crate::ecs::drag::WindowDrag>,
    mut shrinking_windows: ShrinkingWindows,
    mut selected: Local<EntityHashSet>,
) {
    selected.clear();
    for (entity, window, bounds) in &shrinking_windows {
        if drag.holds(entity) {
            continue;
        }
        let current = window.frame().size();
        let pre_size = current.min(bounds.0);
        if pre_size != current && pre_size.x > 0 && pre_size.y > 0 {
            selected.insert(entity);
        }
    }
    commit_selected_windows(
        &mut shrinking_windows,
        &selected,
        |&(entity, ..)| entity,
        |(_, mut window, bounds)| {
            let pre_size = window.frame().size().min(bounds.0);
            window.resize(pre_size);
        },
    );
}

type MovedWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static Position,
        bevy::ecs::change_detection::Ref<'static, Bounds>,
        Has<PendingPositionWrite>,
        Has<CommitAfterWrite>,
        Has<ResizeMarker>,
    ),
    Or<(
        Changed<Position>,
        (With<CommitAfterWrite>, Without<PendingPositionWrite>),
    )>,
>;

/// Hands each move to the [`PositionWriter`], so no frame waits for an app.
///
/// A window that is also being resized is the exception: its position and size
/// depend on each other, and a resize animation that kept queueing positions
/// would never get to the size. Such a window is moved here, once no earlier
/// move of it is pending.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_position(
    drag: Res<crate::ecs::drag::WindowDrag>,
    writer: Res<PositionWriter>,
    mut moved_windows: MovedWindows,
    mut resizing: Local<EntityHashSet>,
    mut commands: Commands,
) {
    resizing.clear();
    for (entity, mut window, position, bounds, writing, deferred, has_resize_marker) in
        &mut moved_windows
    {
        if drag.holds(entity) {
            continue;
        }
        let frame = window.frame();
        if frame.size() != bounds.0 {
            if !writing {
                resizing.insert(entity);
            } else if !deferred && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(CommitAfterWrite);
            }
            continue;
        }
        // `commit_window_shrink` may have already shrunk `frame.size()` down to
        // `bounds.0` on this tick. Keep the paired move synchronous so shrink
        // animations and deferred `CommitAfterWrite` shrinks do not re-enter
        // `PendingPositionWrite` and stall subsequent resize steps.
        if !writing && (deferred || has_resize_marker || bounds.is_changed()) {
            resizing.insert(entity);
            continue;
        }
        // The writer is already on its way there.
        if writing && frame.min == position.0 {
            continue;
        }
        let Ok(pid) = window.pid() else {
            continue;
        };
        let Some(write) = window.queue_position(position.0) else {
            continue;
        };
        let window_id = window.id();
        writer.queue(pid, window_id, write);
        if !writing
            && writer.is_pending(pid, window_id)
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_insert(PendingPositionWrite);
        }
    }
    commit_selected_windows(
        &mut moved_windows,
        &resizing,
        |&(entity, ..)| entity,
        |(_, mut window, position, ..)| window.reposition(position.0),
    );
}

/// Drops [`CommitAfterWrite`] once the commits above have acted on it.
pub(super) fn finish_deferred_commits(
    windows: Populated<Entity, (With<CommitAfterWrite>, Without<PendingPositionWrite>)>,
    mut commands: Commands,
) {
    for entity in &windows {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<CommitAfterWrite>();
        }
    }
}

/// Windows awaiting post-refresh/post-slide position verification.
type VerifiableWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static Position,
        &'static mut VerifyWindowPosition,
        Has<ParkedTabMarker>,
    ),
    (
        Without<RepositionMarker>,
        Without<PendingPositionWrite>,
        Without<Unmanaged>,
    ),
>;

enum VerifyOutcome {
    Done,
    Suppressed(Origin),
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn verify_window_position(
    mut windows: VerifiableWindows,
    drag: Res<crate::ecs::drag::WindowDrag>,
    strips: Query<(
        &LayoutStrip,
        Has<Scrolling>,
        Has<crate::ecs::workspace::PreviousStripPosition>,
    )>,
    mut commands: Commands,
) {
    let mut scrolling_windows = EntityHashSet::default();
    let mut parked_strip_windows = EntityHashSet::default();
    for (strip, scrolling, parked) in &strips {
        if scrolling {
            scrolling_windows.extend(strip.window_iter());
        } else if parked {
            parked_strip_windows.extend(strip.window_iter());
        }
    }
    let outcomes = std::sync::Mutex::new(Vec::new());
    let record = |entity: Entity, outcome: VerifyOutcome| {
        if let Ok(mut list) = outcomes.lock() {
            list.push((entity, outcome));
        }
    };

    // One window per task, as in `commit_window_position`: each `update_frame`
    // and `reposition` is a cross-process AX call, and a slow app must not hold
    // up the windows batched with it.
    windows
        .par_iter_mut()
        .batching_strategy(bevy::ecs::batching::BatchingStrategy::fixed(1))
        .for_each(
            |(entity, mut window, position, mut verification, parked_tab)| {
                if drag.holds(entity) || scrolling_windows.contains(&entity) {
                    record(entity, VerifyOutcome::Done);
                    return;
                }
                if verification.waiting() {
                    return;
                }
                let strip_parked = parked_strip_windows.contains(&entity);
                objc2::rc::autoreleasepool(|_| match window.update_frame() {
                    // A parked window is where it should be unless it escaped: macOS
                    // keeps its title bar on the display, so it never sits exactly
                    // at the parked origin and retrying would only repeat the write.
                    Ok(frame)
                        if position_converged(strip_parked, parked_tab, position.0, frame.min) =>
                    {
                        record(entity, VerifyOutcome::Done);
                    }
                    // An app that cannot answer (frozen, or the window is gone)
                    // costs an AX timeout per read on the main thread: give up
                    // rather than write blindly and read again, the next
                    // reconcile queues a fresh check.
                    Err(_) => record(entity, VerifyOutcome::Done),
                    Ok(frame) => {
                        if strip_parked || frame.min.x != position.0.x {
                            info!(
                                "verify: window {} drifted to {}, restoring to {}",
                                window.id(),
                                frame.min,
                                position.0,
                            );
                        }
                        window.reposition(position.0);
                        if verification.tick() {
                            let outcome = if strip_parked || parked_tab {
                                VerifyOutcome::Suppressed(frame.min)
                            } else {
                                VerifyOutcome::Done
                            };
                            record(entity, outcome);
                        }
                    }
                });
            },
        );

    for (entity, outcome) in outcomes.into_inner().unwrap_or_default() {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowPosition>();
            match outcome {
                VerifyOutcome::Done => {
                    entity_commands.try_remove::<ReparkSuppressed>();
                }
                VerifyOutcome::Suppressed(origin) => {
                    entity_commands.try_insert(ReparkSuppressed(origin));
                }
            }
        }
    }
}

type ResizedBounds<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static Bounds,
        Has<PendingPositionWrite>,
        Has<CommitAfterWrite>,
    ),
    Or<(
        Changed<Bounds>,
        (With<CommitAfterWrite>, Without<PendingPositionWrite>),
    )>,
>;

/// Resizes windows whose `Bounds` changed, except one dragged by its title bar,
/// which keeps its size until it's let go.
///
/// A resize also writes the window's position, so a window whose move is still
/// pending is resized once that has landed.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_size(
    drag: Res<crate::ecs::drag::WindowDrag>,
    mut resized_windows: ResizedBounds,
    mut to_resize: Local<EntityHashSet>,
    mut commands: Commands,
) {
    to_resize.clear();
    for (entity, window, bounds, writing, deferred) in &mut resized_windows {
        if drag.holds(entity) || window.frame().size() == bounds.0 {
            continue;
        }
        if writing {
            if !deferred && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(CommitAfterWrite);
            }
        } else {
            to_resize.insert(entity);
        }
    }
    commit_selected_windows(
        &mut resized_windows,
        &to_resize,
        |&(entity, ..)| entity,
        |(_, mut window, size, ..)| window.resize(size.0),
    );
}

/// Re-enables `AXEnhancedUserInterface` on apps whose windows stopped moving.
/// Window operations leave it disabled for a short while after the last one so
/// an animation does not toggle it every frame; this hands it back afterwards.
/// Gated on [`crate::manager::enhanced_ui_restore_pending`], so it only runs
/// while a restoration is owed.
pub(super) fn restore_enhanced_ui() {
    crate::manager::restore_deferred_enhanced_ui(false);
}

/// How long exit waits for moves already being written. One write makes up to
/// three accessibility calls, and each gives up after 250 ms. Apps are waited
/// for at the same time, so this is the most they can add together.
const EXIT_WRITE_WAIT: Duration = Duration::from_secs(1);

/// Stops the position writer ahead of [`cleanup_on_exit`], so no earlier move
/// lands on top of the frames that restores.
pub(super) fn stop_position_writes(writer: Res<PositionWriter>) {
    writer.close(EXIT_WRITE_WAIT);
}

/// Restores user-visible window state before Paneru shuts down: clears any
/// brightness dim, removes the dim/border overlay window, and centers every
/// tiled window on its own display: the one whose strip holds it, else the
/// one its frame center falls in. A hidden workspace's windows are parked off
/// screen, where their centers lie in another display or in none. Hidden apps'
/// windows still hold tiled frames, so they are centered too. Floating and
/// minimized windows stay where they are.
pub(crate) fn cleanup_on_exit(
    mut exit_events: MessageReader<AppExit>,
    mut all_windows: Query<(
        Entity,
        &mut Window,
        Option<&Unmanaged>,
        Has<FloatsWhenRestored>,
    )>,
    strips: Query<(&LayoutStrip, &ChildOf)>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut overlay_mgr: Option<NonSendMut<OverlayManager>>,
    mut tab_indicator_mgr: Option<NonSendMut<TabIndicatorManager>>,
) {
    for _ in exit_events.read() {
        let ids = all_windows
            .iter()
            .map(|(_, w, ..)| w.id())
            .collect::<Vec<_>>();
        info!("exit cleanup: restoring {} window(s)", ids.len());
        window_manager.dim_windows(&ids, 0.0);

        if let Some(ref mut overlay_mgr) = overlay_mgr {
            overlay_mgr.remove_all();
        }
        if let Some(ref mut tab_indicator_mgr) = tab_indicator_mgr {
            tab_indicator_mgr.remove_all();
        }

        let display_bounds = displays.iter().map(Display::bounds).collect::<Vec<_>>();
        if display_bounds.is_empty() {
            crate::manager::restore_deferred_enhanced_ui(true);
            return;
        }

        for (entity, mut window, unmanaged, floats_when_restored) in &mut all_windows {
            if matches!(unmanaged, Some(Unmanaged::Floating | Unmanaged::Minimized))
                || floats_when_restored
            {
                continue;
            }
            let frame = window.frame();
            let center = frame.center();
            let bounds = strips
                .iter()
                .find(|(strip, _)| strip.contains(entity))
                .and_then(|(_, parent)| displays.get(parent.parent()).ok())
                .map(Display::bounds)
                .or_else(|| {
                    display_bounds
                        .iter()
                        .find(|b| {
                            center.x >= b.min.x
                                && center.x <= b.max.x
                                && center.y >= b.min.y
                                && center.y <= b.max.y
                        })
                        .copied()
                })
                .unwrap_or(display_bounds[0]);

            let mut size = frame.size();
            if size.x > bounds.width() || size.y > bounds.height() {
                let new_size = bevy::math::IVec2::new(
                    size.x.min(bounds.width() * 9 / 10),
                    size.y.min(bounds.height() * 9 / 10),
                );
                window.resize(new_size);
                size = new_size;
            }

            let origin = bevy::math::IVec2::new(
                bounds.min.x + (bounds.width() - size.x) / 2,
                bounds.min.y + (bounds.height() - size.y) / 2,
            );
            info!(
                "exit cleanup: window {} -> origin {:?}, size {:?}",
                window.id(),
                origin,
                size
            );
            window.reposition(origin);
        }
        // Hand back every flag the moves above (or a cut-short animation)
        // left disabled: nothing will run the delayed restoration after this.
        crate::manager::restore_deferred_enhanced_ui(true);
    }
}

pub(crate) fn update_flash_messages(
    messages: Populated<(Entity, &FlashMessage, &Timeout)>,
    active_display: Single<(&Display, Entity), With<ActiveDisplayMarker>>,
    flash_mgr: Option<NonSendMut<FlashMessageManager>>,
    mut commands: Commands,
) {
    let Some(mut flash_manager) = flash_mgr else {
        return;
    };

    let (display, _) = *active_display;
    let bounds = display.bounds();
    let top_right = NSPoint::new(f64::from(bounds.max.x), f64::from(bounds.min.y));

    // When several FlashMessages coexist (rapid keypresses spawn a fresh
    // one per workspace switch before the previous timer expires), the
    // naïve loop would call `show()` for every one of them in arbitrary
    // order — the OSD ends up flickering between strings, and the moment
    // any one of them expires its `is_finished()` branch calls
    // `flash_manager.remove()` even though the newer ones are still
    // alive. Keep the newest (most time remaining), despawn the rest,
    // and render exactly once.
    let mut alive: Option<(Entity, &str, &Timeout)> = None;
    let mut stale: Vec<Entity> = Vec::new();
    for (entity, FlashMessage(flash), timeout) in messages {
        if timeout.timer.is_finished() {
            stale.push(entity);
            continue;
        }
        match alive {
            None => alive = Some((entity, flash, timeout)),
            Some((prev_entity, _, prev_timeout)) => {
                if timeout.timer.remaining() > prev_timeout.timer.remaining() {
                    stale.push(prev_entity);
                    alive = Some((entity, flash, timeout));
                } else {
                    stale.push(entity);
                }
            }
        }
    }

    for entity in stale {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }
    }

    if let Some((_, flash, timeout)) = alive {
        let opacity = timeout.timer.fraction_remaining();
        flash_manager.show(flash, opacity, top_right);
    } else {
        flash_manager.remove();
    }
}

pub(crate) fn update_low_power_state(low_power_mode: Option<ResMut<LowPowerMode>>) {
    let Some(mut state) = low_power_mode else {
        return;
    };
    let process_info = objc2_foundation::NSProcessInfo::processInfo();
    state.0 = process_info.isLowPowerModeEnabled();
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn window_creation_event(mut messages: MessageReader<Event>, mut commands: Commands) {
    for event in messages.read() {
        let Event::WindowCreated { element } = event else {
            continue;
        };

        if let Ok(window) = WindowOS::new(element)
            .inspect_err(|err| {
                trace!("not adding window {element:?}: {err}");
            })
            .map(|window| Window::new(Box::new(window)))
        {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        }
    }
}

/// Managed windows whose geometry has settled: nothing in flight, so two of them
/// sharing a frame really do share it.
type SettledWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
        Option<&'static WidthRatio>,
    ),
    (
        Without<Unmanaged>,
        Without<RepositionMarker>,
        Without<ResizeMarker>,
    ),
>;

/// Whether the app is showing `window_id` right now.
///
/// Two signals, because neither alone covers a native tab: the window server
/// stops listing a window it has ordered out, and an app drops a background tab
/// from its accessibility list while the window server still calls that tab on
/// screen. Ghostty does the latter. An empty accessibility list is an app that
/// did not answer, not an app showing nothing.
fn app_shows_window(ax_window_ids: &[WinID], on_screen: &[WinID], window_id: WinID) -> bool {
    on_screen.contains(&window_id)
        && (ax_window_ids.is_empty() || ax_window_ids.contains(&window_id))
}

/// One settled column top on the active strip, collected before any OS/AX queries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColumnTopCandidate {
    entity: Entity,
    window_id: WinID,
    position: Origin,
    bounds: Size,
    app: Entity,
    is_single: bool,
}

impl ColumnTopCandidate {
    fn shares_frame_with(&self, other: &Self) -> bool {
        self.entity != other.entity
            && self.app == other.app
            && self.position.chebyshev_distance(other.position) <= 1
            && self.bounds.chebyshev_distance(other.bounds) <= 1
    }
}

/// Whether a window frame sits clamped on an off-screen display sliver or the
/// bottom parked row, where unrelated same-size columns collide intentionally.
fn is_offscreen_sliver(
    position: Origin,
    bounds: Size,
    h_pad: i32,
    viewport: IRect,
    config: &Config,
) -> bool {
    let sliver = config.sliver_width();
    let (_, pad_right, _, pad_left) = config.edge_padding();
    let right_sliver_x = viewport.max.x - sliver + pad_right - h_pad;
    let left_sliver_max_x = viewport.min.x + sliver - pad_left + h_pad;
    let park_row = viewport.max.y - PARKED_STRIP_SLIVER;
    position.x >= right_sliver_x - 1
        || position.x + bounds.x <= left_sliver_max_x + 1
        || position.y >= park_row - 1
}

fn collect_onscreen_column_tops(
    strip: &LayoutStrip,
    windows: &SettledWindows,
    viewport: IRect,
    config: &Config,
    out: &mut Vec<ColumnTopCandidate>,
) {
    out.clear();
    // Column tops only: a window sharing a column is already grouped, and
    // stacked siblings never share a frame. Only a column of its own can be a
    // stray: pulling a window out of a stack or an existing tab group would
    // break a grouping the user set up.
    out.extend(strip.columns().filter_map(|column| {
        let is_single = matches!(column, Column::Single(_));
        let entity = column.top()?;
        let (_, window, Position(position), Bounds(bounds), child, _) = windows.get(entity).ok()?;
        if is_offscreen_sliver(
            *position,
            *bounds,
            window.horizontal_padding(),
            viewport,
            config,
        ) {
            return None;
        }
        Some(ColumnTopCandidate {
            entity,
            window_id: window.id(),
            position: *position,
            bounds: *bounds,
            app: child.parent(),
            is_single,
        })
    }));
}

/// Folds a background native tab that ended up in a column of its own back into
/// the column of the tab that is actually showing.
///
/// [`detect_tabbed_windows`] catches this when the tab window is created, but
/// only when the app has already stopped showing the sibling by then. Ghostty
/// does not always oblige, and the leftover column is a slot in the strip that
/// can never show anything: focus lands in it, the strip scrolls to it, and
/// there is nothing there.
///
/// Deliberately narrow. Two on-screen managed windows of one app share a frame
/// exactly only when they share a column (off-screen slivers are skipped
/// because unrelated columns of equal size pile onto the same edge sliver), and
/// [`app_shows_window`] is what tells a background tab from a window the user
/// can see.
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
pub(crate) fn regroup_stray_native_tabs(
    windows: SettledWindows,
    apps: Query<&Application>,
    mut workspaces: Query<(&mut LayoutStrip, Option<&ChildOf>), With<ActiveWorkspaceMarker>>,
    displays: DisplayViewports,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    mission_control: Res<MissionControlActive>,
    mut last_snapshot: Local<Vec<ColumnTopCandidate>>,
    mut candidates: Local<Vec<ColumnTopCandidate>>,
    mut commands: Commands,
) {
    if mission_control.0 {
        return;
    }
    let Some((mut strip, parent)) = workspaces.iter_mut().next() else {
        return;
    };
    let Some(viewport) = displays.viewport_of(parent, &config) else {
        return;
    };

    collect_onscreen_column_tops(&strip, &windows, viewport, &config, &mut candidates);

    if *last_snapshot == *candidates {
        return;
    }

    // Pre-filter in pure ECS before making any WindowServer or Accessibility IPC
    // calls: only apps that actually have a `Column::Single` sharing its frame
    // with another column top of the same app can possibly have a stray tab.
    let has_overlapping_stray = candidates.iter().any(|stray| {
        stray.is_single
            && candidates
                .iter()
                .any(|other| stray.shares_frame_with(other))
    });
    last_snapshot.clone_from(&candidates);
    if !has_overlapping_stray {
        return;
    }

    let Some(on_screen) = window_manager.windows_on_screen() else {
        return;
    };

    // One accessibility round trip per candidate app, not for every app on the
    // strip: this runs on a timer and the call crosses into the app.
    let mut ax_windows: EntityHashMap<Vec<WinID>> = EntityHashMap::default();
    let showing = candidates
        .iter()
        .map(|candidate| {
            let has_overlap = candidates
                .iter()
                .any(|other| candidate.shares_frame_with(other));
            if !has_overlap {
                return false;
            }
            let ax_window_ids = ax_windows.entry(candidate.app).or_insert_with(|| {
                apps.get(candidate.app)
                    .map(|app| app.ax_window_ids())
                    .unwrap_or_default()
            });
            app_shows_window(ax_window_ids, &on_screen, candidate.window_id)
        })
        .collect::<Vec<_>>();

    let mut regrouped = Vec::new();
    for (idx, hidden) in candidates.iter().enumerate() {
        if showing[idx] || regrouped.contains(&hidden.entity) || !hidden.is_single {
            continue;
        }
        let Some((leader_idx, _)) = candidates.iter().enumerate().find(|(cand_idx, candidate)| {
            showing[*cand_idx] && hidden.shares_frame_with(candidate)
        }) else {
            continue;
        };
        let leader = candidates[leader_idx].entity;

        debug!(
            "stray native tab {} folded into the column of {leader}",
            hidden.entity
        );
        if strip
            .convert_to_tabs(leader, hidden.entity)
            .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
            .is_ok()
        {
            if let Ok((_, _, _, _, _, Some(share))) = windows.get(leader) {
                commands.set_width_share(hidden.entity, share.0);
            }
            regrouped.push(hidden.entity);
        }
    }

    if let Some(leader) = regrouped.first() {
        last_snapshot.clear();
        commands.reshuffle_around(*leader);
    }
}

type TabCandidateWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
        Option<&'static WidthRatio>,
        Has<FocusedMarker>,
    ),
>;

pub(crate) fn detect_tabbed_windows(
    created: Populated<(Entity, &Position, &Bounds, &ChildOf), Added<Window>>,
    windows: TabCandidateWindows,
    apps: Query<(Entity, &Application)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: Res<WindowManager>,
    active_display: Single<&Display, With<ActiveDisplayMarker>>,
    mut commands: Commands,
) {
    let display_bounds = active_display.bounds();
    let Some(workspace_entities) = workspaces
        .iter()
        .find_map(|(strip, active)| active.then(|| strip.all_windows()))
    else {
        return;
    };

    let mut on_screen_cache: Option<Vec<WinID>> = None;
    let mut ax_ids_cache: EntityHashMap<Vec<WinID>> = EntityHashMap::default();
    for (entity, Position(position), Bounds(bounds), child) in created {
        let Ok((app_entity, app)) = apps.get(child.parent()) else {
            continue;
        };

        // First find all the windows which have the same size and the same parent app.
        // .. and in the same workspace.
        let mut same_size = workspace_entities
            .iter()
            .filter_map(|e| windows.get(*e).ok())
            .filter(|(leader, _, _, Bounds(leader_bounds), child, _, _)| {
                *leader != entity
                    && child.parent() == app_entity
                    && leader_bounds.chebyshev_distance(*bounds) <= 1
            })
            .collect::<Vec<_>>();
        if same_size.is_empty() {
            continue;
        }

        let on_screen = on_screen_cache
            .get_or_insert_with(|| window_manager.windows_on_screen().unwrap_or_default());
        let ax_window_ids = ax_ids_cache
            .entry(app_entity)
            .or_insert_with(|| app.ax_window_ids());
        // A leader the app has stopped showing is the tab this one replaced.
        let hidden_leader = |leader_id| !app_shows_window(ax_window_ids, on_screen, leader_id);

        // Now check whether any of these found windows have the same position?
        let tabbed = same_size
            .iter()
            .find_map(
                |(
                    leader,
                    window,
                    Position(leader_position),
                    _,
                    _,
                    leader_share,
                    leader_focused,
                )| {
                    // If the window has a positional match, it's tabbed! The hidden
                    // test belongs here rather than after the search: a group the
                    // app is already showing one member of would otherwise be
                    // picked and then rejected, hiding the sibling that matches.
                    (leader_position.chebyshev_distance(*position) <= 1
                        && hidden_leader(window.id()))
                    .then_some((
                        *leader,
                        window.id(),
                        leader_share.map(|share| share.0),
                        *leader_focused,
                    ))
                },
            )
            .or_else(|| {
                // Otherwise if no windows were found by position, sort all the windows by distance
                // and then pick the one which is currently offscreen.
                // This heuristic relaxes the position matching, because the window is bumped into view.
                same_size.sort_by_key(|(_, _, Position(candidate_position), _, _, _, _)| {
                    position.x.abs_diff(candidate_position.x)
                });
                same_size.into_iter().find_map(
                    |(
                        leader,
                        window,
                        Position(leader_position),
                        Bounds(leader_bounds),
                        _,
                        leader_share,
                        leader_focused,
                    )| {
                        let offscreen = !display_bounds.contains(*leader_position)
                            || !display_bounds.contains(*leader_position + leader_bounds);
                        offscreen.then_some((
                            leader,
                            window.id(),
                            leader_share.map(|share| share.0),
                            leader_focused,
                        ))
                    },
                )
            });

        if let Some((leader, leader_id, leader_share, leader_focused)) = tabbed
            && hidden_leader(leader_id)
            && let Some((mut strip, _)) =
                workspaces.iter_mut().find(|strip| strip.0.contains(leader))
        {
            debug!("Tabbed window detected: adding {entity} to leader {leader}");
            if strip
                .convert_to_tabs(leader, entity)
                .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
                .is_ok()
            {
                if let Some(share) = leader_share {
                    commands.set_width_share(entity, share);
                }
                if (leader_focused || app.is_frontmost())
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    // The app already switched its native tab group from `leader`
                    // to `entity`. Mirror the focus in ECS without sending a raw
                    // SkyLight deactivate to the hidden sibling tab, which leaves
                    // native-tabbed apps like Ghostty thinking the tab lost focus.
                    entity_commands.try_insert(FocusedMarker);
                }
            }
        }
    }
}

/// Listens for focus events for unknown window IDs and attempts to auto-discover
/// and manage them on the fly (e.g., when a user clicks an unmanaged tab or window).
///
/// Asks only the application that owns the window. This runs on the main
/// thread, which also carries the input tap: asking every application in turn
/// held each keystroke for as long as the unresponsive ones took to time out.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn auto_discover_unmanaged_focused_windows(
    mut messages: MessageReader<Event>,
    windows: Query<&Window>,
    apps: Query<&Application>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut cache: Local<HashSet<WinID>>,
    mut commands: Commands,
) {
    const CACHE_CLEANUP_SIZE: usize = 1000;
    if cache.len() > CACHE_CLEANUP_SIZE {
        cache.clear();
    }

    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        if windows.iter().any(|w| w.id() == window_id) || cache.contains(&window_id) {
            continue;
        }

        trace!("Focus event for unknown window id {window_id}; attempting on-the-fly discovery.");

        // Not cached: an owner that isn't known yet may be by the next focus.
        let Some(owner) = window_manager.window_owner(window_id) else {
            trace!("No owner for focused window {window_id}; skipping discovery.");
            continue;
        };
        let Some(app) = apps.iter().find(|app| app.pid() == owner) else {
            trace!(
                "Focused window {window_id} belongs to unknown pid {owner}; skipping discovery."
            );
            continue;
        };

        let discovered = app
            .focused_window(&config)
            .filter(|window| window.id() == window_id)
            .inspect(|_| {
                debug!("Discovered unknown focused window {window_id} via focused_window.");
            })
            .or_else(|| {
                let window = app
                    .window_list(&config)
                    .into_iter()
                    .find(|w| w.id() == window_id)?;
                debug!("Discovered unknown focused window {window_id} via window_list scan.");
                Some(window)
            });

        if let Some(window) = discovered {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        } else {
            trace!(
                "Failed to discover manageable window for focused ID {window_id}; caching as unmanageable."
            );
            cache.insert(window_id);
        }
    }
}

#[cfg(test)]
mod startup_tests {
    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::{gather_initial_processes, initialise_workspaces};
    use crate::commands::Command;
    use crate::config::Config;
    use crate::events::Event;

    /// Ctrl-C or SIGTERM while startup gathers processes reaches the startup
    /// queue ahead of `ProcessesLoaded`. It must still stop the daemon.
    #[test]
    fn an_exit_during_startup_stops_the_daemon() {
        let (sender, receiver) = channel();
        sender
            .send(Event::InitialConfig(
                Config::defaults().expect("defaults should parse"),
            ))
            .expect("send initial config");
        sender.send(Event::Exit).expect("send exit");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_non_send(receiver);
        app.add_systems(Startup, gather_initial_processes);
        app.update();

        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }

    /// Ctrl-C / SIGTERM arriving before `InitialConfig` must keep draining
    /// until `ProcessesLoaded` so `Config` is still inserted for chained
    /// `Startup` systems like `initialise_workspaces`.
    #[test]
    fn exit_before_initial_config_still_provides_config_for_chained_startup() {
        let (sender, receiver) = channel();
        sender.send(Event::Exit).expect("send exit");
        sender
            .send(Event::InitialConfig(
                Config::defaults().expect("defaults should parse"),
            ))
            .expect("send initial config");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_non_send(receiver);
        app.add_systems(
            Startup,
            (gather_initial_processes, initialise_workspaces).chain(),
        );
        app.update();

        assert!(app.world().contains_resource::<Config>());
        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }

    #[test]
    fn quit_command_and_disconnect_during_startup_stop_cleanly() {
        // `paneru send-cmd quit` received ahead of `ProcessesLoaded`.
        {
            let (sender, receiver) = channel();
            sender
                .send(Event::Command {
                    command: Command::Quit,
                })
                .expect("send quit");
            sender
                .send(Event::InitialConfig(
                    Config::defaults().expect("defaults should parse"),
                ))
                .expect("send initial config");
            sender.send(Event::ProcessesLoaded).expect("send loaded");

            let mut app = App::new();
            app.insert_non_send(receiver);
            app.add_systems(
                Startup,
                (gather_initial_processes, initialise_workspaces).chain(),
            );
            app.update();

            assert!(app.world().contains_resource::<Config>());
            assert_eq!(app.should_exit(), Some(AppExit::Success));
        }

        // Channel disconnected before `InitialConfig` or `ProcessesLoaded`.
        {
            let (sender, receiver) = channel::<Event>();
            drop(sender);

            let mut app = App::new();
            app.insert_non_send(receiver);
            app.add_systems(
                Startup,
                (gather_initial_processes, initialise_workspaces).chain(),
            );
            app.update();

            assert!(app.world().contains_resource::<Config>());
            assert_eq!(app.should_exit(), Some(AppExit::Success));
        }
    }
}

#[cfg(all(test, feature = "lua"))]
mod tests {
    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::gather_initial_processes;
    use crate::config::Config;
    use crate::events::Event;

    /// The input event tap keeps the handle it received on `InitialConfig` and
    /// reads swipe settings off it per event, so the Lua config must land in
    /// *that* handle rather than in a fresh one only the ECS can see.
    #[test]
    fn lua_config_reaches_the_handle_the_event_tap_holds() {
        let lua_config: Config = "[options]\n[swipe.gesture]\nfingers_count = 3\n"
            .try_into()
            .expect("config should parse");
        let tap_config = Config::defaults().expect("defaults should parse");
        assert_eq!(tap_config.swipe_gesture_fingers(), None);

        let (sender, receiver) = channel();
        sender
            .send(Event::InitialConfig(tap_config.clone()))
            .expect("send initial config");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_resource(lua_config);
        app.insert_non_send(receiver);
        app.add_systems(Update, gather_initial_processes);
        app.update();

        assert_eq!(tap_config.swipe_gesture_fingers(), Some(3));
    }
}

#[cfg(test)]
mod pump_timeout_tests {
    use super::{
        LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS, LOOP_MAX_TIMEOUT_LOWPOWER_MS, LOOP_MAX_TIMEOUT_MS,
        LOOP_TIMEOUT_STEP, next_pump_timeout,
    };

    /// Quiet passes from a reset until the timeout sits at `limit`.
    fn passes_to_reach(limit: u32) -> usize {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut passes = 0;
        while timeout < limit {
            timeout = next_pump_timeout(timeout, limit);
            passes += 1;
            assert!(passes < 100, "timeout never reached {limit}");
        }
        passes
    }

    #[test]
    fn reaches_the_idle_cap_within_a_couple_of_seconds() {
        assert_eq!(passes_to_reach(LOOP_MAX_TIMEOUT_MS), 16);
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut waited = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            waited += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
        }
        assert!(waited < 2000, "took {waited} ms to reach the cap");
    }

    #[test]
    fn reaches_the_low_power_cap() {
        assert!(passes_to_reach(LOOP_MAX_TIMEOUT_LOWPOWER_MS) < 25);
    }

    #[test]
    fn holds_at_the_cap() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_MS),
            LOOP_MAX_TIMEOUT_MS
        );
    }

    #[test]
    fn clamps_to_a_lower_limit_when_a_frame_starts() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS),
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        );
    }

    #[test]
    fn always_grows_by_at_least_one_step_below_the_cap() {
        for timeout in 0..LOOP_MAX_TIMEOUT_MS {
            assert!(next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS) > timeout);
        }
    }

    /// The wait after a quiet stretch stays a bounded fraction of the time
    /// already spent idle, so a timer armed by the event that reset the pump
    /// fires at most about half its delay late.
    #[test]
    fn wait_stays_proportional_to_idle_time() {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut idle = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            idle += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
            if idle >= 10 {
                assert!(timeout <= idle, "waiting {timeout} ms after {idle} ms idle");
            }
        }
    }
}

#[cfg(test)]
mod animation_tests {
    use super::{AnimationProgress, OverlayWindowConfigCache, ease_out_factor};
    use bevy::math::IVec2;

    #[test]
    fn subpixel_steps_accumulate_and_finish_even_at_short_event_intervals() {
        // The old rounded recurrence stopped 31 pixels short at this rate.
        for delta in [0.001, 1.0 / 60.0, 1.0 / 120.0] {
            let mut progress = AnimationProgress::default();
            let mut current = IVec2::new(100, 200);
            let target = IVec2::new(140, 220);
            let mut finished = false;
            let mut elapsed = 0.0;
            while elapsed < 1.0 && !finished {
                (current, finished) = progress.step(
                    current,
                    target,
                    ease_out_factor(16.0, delta),
                    elapsed == 0.0,
                );
                elapsed += delta;
            }
            assert!(finished, "animation stalled with delta {delta}");
            assert_eq!(current, target);
        }
    }

    #[test]
    fn fractional_progress_does_not_override_external_moves_or_new_animations() {
        let mut progress = AnimationProgress::default();
        progress.step(IVec2::ZERO, IVec2::splat(100), 0.25, true);
        assert_eq!(
            progress
                .step(IVec2::splat(200), IVec2::splat(300), 0.5, false)
                .0,
            IVec2::splat(250),
        );
        // A marker removed and re-added starts at the written pixel, even
        // when it happens to equal the preceding animation's last write.
        progress.step(IVec2::ZERO, IVec2::splat(100), 0.254, true);
        assert_eq!(
            progress
                .step(IVec2::splat(25), IVec2::splat(100), 0.0, true)
                .0,
            IVec2::splat(25),
        );
    }

    #[test]
    fn overlay_fullscreen_cache_skips_ax_probe_on_position_only_updates() {
        let mut cache = OverlayWindowConfigCache::default();
        let mut probes = 0;

        // First call for window 1 probes AX.
        assert!(!cache.resolve_fullscreen(1, false, false, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 1);

        // Position-only animation ticks for the same window reuse the cached value.
        for _ in 0..10 {
            assert!(!cache.resolve_fullscreen(1, false, false, || {
                probes += 1;
                true
            }));
        }
        assert_eq!(probes, 1);

        // Bounds change (e.g. entering fullscreen) re-probes.
        assert!(cache.resolve_fullscreen(1, true, false, || {
            probes += 1;
            true
        }));
        assert_eq!(probes, 2);

        // Subsequent position-only tick retains `true` without probing.
        assert!(cache.resolve_fullscreen(1, false, false, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 2);

        // Workspace activation re-probes.
        assert!(!cache.resolve_fullscreen(1, false, true, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 3);

        // Focus change to another window re-probes.
        assert!(cache.resolve_fullscreen(2, false, false, || {
            probes += 1;
            true
        }));
        assert_eq!(probes, 4);
    }
}

#[cfg(test)]
mod parked_escape_tests {
    use super::{parked_window_escaped, position_converged};
    use crate::manager::Origin;

    #[test]
    fn titlebar_clamp_is_not_treated_as_an_escape() {
        let target = Origin::new(1790, 1159);
        let clamped = Origin::new(target.x, target.y - 43);
        assert!(!parked_window_escaped(true, target, clamped));
        assert!(position_converged(true, false, target, clamped));
        assert!(!position_converged(false, false, target, clamped));
    }

    #[test]
    fn horizontal_escape_is_detected_for_parked_strip_and_tab() {
        let target = Origin::new(1790, 1159);
        let left = Origin::new(target.x - 500, target.y);
        let right = Origin::new(target.x + 200, target.y);
        assert!(parked_window_escaped(true, target, left));
        assert!(parked_window_escaped(false, target, left));
        assert!(parked_window_escaped(true, target, right));
        assert!(parked_window_escaped(false, target, right));
    }

    #[test]
    fn vertical_escape_up_or_down_is_detected_for_parked_strip_only() {
        let target = Origin::new(1790, 1159);
        let up = Origin::new(target.x, target.y - 1000);
        let down = Origin::new(target.x, target.y + 200);
        assert!(parked_window_escaped(true, target, up));
        assert!(!parked_window_escaped(false, target, up));
        assert!(parked_window_escaped(true, target, down));
        assert!(!parked_window_escaped(false, target, down));
    }

    #[test]
    fn instant_moves_returns_full_step_while_live_then_resets_and_expires() {
        use super::{InstantMoves, ease_out_factor};
        use bevy::time::Time;
        use std::time::Duration;

        let mut time = Time::<()>::default();
        time.advance_by(Duration::from_millis(16));
        let eased = ease_out_factor(12.0, 0.016);
        let is = |instant: &InstantMoves, time: &Time, expected: f32| {
            (instant.factor(12.0, time) - expected).abs() < f32::EPSILON
        };

        let mut instant = InstantMoves::default();
        assert!(is(&instant, &time, eased));

        instant.0 = Some(time.elapsed() + Duration::from_millis(20));
        assert!(is(&instant, &time, 1.0));
        time.advance_by(Duration::from_millis(16));
        assert!(is(&instant, &time, 1.0));
        time.advance_by(Duration::from_millis(16));
        assert!(is(&instant, &time, eased));

        instant.0 = Some(time.elapsed() + Duration::from_secs(60));
        assert!(is(&instant, &time, 1.0));
        instant.0 = None;
        assert!(is(&instant, &time, eased));
    }

    #[test]
    fn take_instant_moves_snaps_reposition_and_resize_in_one_frame() {
        use super::{
            Bounds, Config, Event, InstantMoves, Position, RepositionMarker, ResizeMarker,
            animate_entities, animate_resize_entities, has_instant_moves_event, take_instant_moves,
        };
        use crate::manager::Size;
        use bevy::app::{App, PreUpdate, Update};
        use bevy::ecs::message::Messages;
        use bevy::ecs::schedule::IntoScheduleConfigs;
        use bevy::time::Time;
        use std::time::Duration;

        let mut app = App::new();
        app.insert_resource(Config::try_from("[options]\nanimation_speed = 12.0\n").unwrap());
        app.insert_resource(Time::<()>::default());
        app.init_resource::<InstantMoves>();
        app.init_resource::<Messages<Event>>();
        app.add_systems(
            PreUpdate,
            take_instant_moves.run_if(has_instant_moves_event),
        );
        app.add_systems(Update, (animate_entities, animate_resize_entities));

        // While instant moves are live, reposition and resize finish in one frame.
        app.world_mut()
            .resource_mut::<Messages<Event>>()
            .write(Event::InstantMoves(Duration::from_secs(60)));
        let snapped = app
            .world_mut()
            .spawn((
                Position(Origin::new(0, 0)),
                Bounds(Size::new(100, 100)),
                RepositionMarker(Origin::new(400, 200)),
                ResizeMarker(Size::new(800, 600)),
            ))
            .id();
        app.world_mut()
            .resource_mut::<Time>()
            .advance_by(Duration::from_millis(16));
        app.update();

        assert_eq!(
            app.world().get::<Position>(snapped).unwrap().0,
            Origin::new(400, 200)
        );
        assert_eq!(
            app.world().get::<Bounds>(snapped).unwrap().0,
            Size::new(800, 600)
        );
        assert!(app.world().get::<RepositionMarker>(snapped).is_none());
        assert!(app.world().get::<ResizeMarker>(snapped).is_none());

        // Sending Duration::ZERO restores easing.
        app.world_mut()
            .resource_mut::<Messages<Event>>()
            .write(Event::InstantMoves(Duration::ZERO));
        let eased = app
            .world_mut()
            .spawn((
                Position(Origin::new(0, 0)),
                Bounds(Size::new(100, 100)),
                RepositionMarker(Origin::new(400, 200)),
                ResizeMarker(Size::new(800, 600)),
            ))
            .id();
        app.world_mut()
            .resource_mut::<Time>()
            .advance_by(Duration::from_millis(16));
        app.update();

        assert!(app.world().get::<RepositionMarker>(eased).is_some());
        assert!(app.world().get::<ResizeMarker>(eased).is_some());
        assert!(app.world().get::<Position>(eased).unwrap().0.x < 400);
        assert!(app.world().get::<Bounds>(eased).unwrap().0.x < 800);
    }

    #[test]
    fn overview_hiding_windows_snaps_reposition_and_resize_in_one_frame() {
        use super::{
            Bounds, Config, InstantMoves, Position, RepositionMarker, ResizeMarker,
            animate_entities, animate_resize_entities,
        };
        use crate::ecs::overview::OverviewPhase;
        use crate::manager::Size;
        use bevy::app::{App, Update};
        use bevy::time::Time;
        use std::time::Duration;

        let mut app = App::new();
        app.insert_resource(Config::try_from("[options]\nanimation_speed = 12.0\n").unwrap());
        app.insert_resource(Time::<()>::default());
        app.init_resource::<InstantMoves>();
        app.init_resource::<OverviewPhase>();
        app.add_systems(Update, (animate_entities, animate_resize_entities));

        for phase in [
            OverviewPhase::Opening,
            OverviewPhase::Open,
            OverviewPhase::Closing,
        ] {
            app.insert_resource(phase);
            let entity = app
                .world_mut()
                .spawn((
                    Position(Origin::new(0, 0)),
                    Bounds(Size::new(100, 100)),
                    RepositionMarker(Origin::new(400, 200)),
                    ResizeMarker(Size::new(800, 600)),
                ))
                .id();
            app.world_mut()
                .resource_mut::<Time>()
                .advance_by(Duration::from_millis(16));
            app.update();

            assert_eq!(
                app.world().get::<Position>(entity).unwrap().0,
                Origin::new(400, 200),
                "{phase:?} must snap position in one frame"
            );
            assert_eq!(
                app.world().get::<Bounds>(entity).unwrap().0,
                Size::new(800, 600),
                "{phase:?} must snap bounds in one frame"
            );
            assert!(app.world().get::<RepositionMarker>(entity).is_none());
            assert!(app.world().get::<ResizeMarker>(entity).is_none());
        }

        for phase in [OverviewPhase::Closed, OverviewPhase::Scrubbing] {
            app.insert_resource(phase);
            let entity = app
                .world_mut()
                .spawn((
                    Position(Origin::new(0, 0)),
                    Bounds(Size::new(100, 100)),
                    RepositionMarker(Origin::new(400, 200)),
                    ResizeMarker(Size::new(800, 600)),
                ))
                .id();
            app.world_mut()
                .resource_mut::<Time>()
                .advance_by(Duration::from_millis(16));
            app.update();

            assert!(
                app.world().get::<RepositionMarker>(entity).is_some(),
                "{phase:?} must keep easing position"
            );
            assert!(
                app.world().get::<ResizeMarker>(entity).is_some(),
                "{phase:?} must keep easing bounds"
            );
            assert!(app.world().get::<Position>(entity).unwrap().0.x < 400);
            assert!(app.world().get::<Bounds>(entity).unwrap().0.x < 800);
        }
    }
}

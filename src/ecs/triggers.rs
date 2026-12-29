use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Ref};
use bevy::ecs::component::ComponentIdFor;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::{Add, Insert, Remove, RemovedComponents};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{
    Commands, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::ecs::world::EntityWorldMut;
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode};
use notify::event::{DataChange, MetadataKind, ModifyKind};
use notify::{EventKind, Watcher};
use std::cmp::Ordering;
use std::time::Duration;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    ActiveDisplayMarker, BProcess, FloatsWhenRestored, FocusedMarker, FreshMarker,
    MissionControlActive, OpenedFrom, PendingDestroyCheck, PreviousManagedStrip, Rejoin,
    RetryFrontSwitch, SelectedVirtualMarker, SpawnWindowTrigger, StrayFocusEvent, SystemTheme,
    Timeout, Unmanaged,
};
use crate::config::Config;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{DisplayViewports, LayoutStrip, RemovableStrips};
use crate::ecs::params::{ActiveDisplay, GlobalState, WindowCtx, Windows};
use crate::ecs::state::PaneruState;
use crate::ecs::workspace::RestoreFocusMarker;
use crate::ecs::{
    ActiveWorkspaceMarker, AwaitResize, Bounds, DockPosition, DroppedResize, Initializing,
    LayoutPosition, PendingPositionWrite, PendingResizeVerify, Position, ReparkSuppressed,
    RepositionMarker, ResizeAnchor, ResizeMarker, RestoreWindowState, Scrolling,
    SendMessageTrigger, SpawnCommandsExt, VerifyFocus, VerifyWindowPosition, WidthRatio,
    WindowProperties,
};
use crate::events::{DestroySource, Event};
use crate::manager::{
    Application, Display, Origin, Process, Size, Window, WindowManager, WindowPadding,
    forget_enhanced_ui_state,
};
use crate::platform::WinID;
use crate::util::{round_px, symlink_target};

/// Per-frame cache of `app.focused_window_id()` results already read in
/// `UpdateSet::Events` (`front_switched_trigger`, `retry_front_switch`),
/// drained by `window_focused_trigger` in `UpdateSet::Focus` of the same frame
/// so app switches do not issue a second synchronous AX round-trip.
#[derive(Resource, Default)]
pub(crate) struct ConfirmedAppFocus(EntityHashMap<WinID>);

impl ConfirmedAppFocus {
    pub(crate) fn record(&mut self, app_entity: Entity, window_id: WinID) {
        self.0.insert(app_entity, window_id);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(SystemParam)]
pub(super) struct FocusTriggerState<'w, 's> {
    restore_guards: Query<'w, 's, (Entity, &'static RestoreFocusMarker)>,
    verifying_focus: Query<'w, 's, (), With<VerifyFocus>>,
    floats_when_restored: Query<'w, 's, (), With<FloatsWhenRestored>>,
    focus_history: ResMut<'w, FocusHistory>,
    confirmed_focus: Option<ResMut<'w, ConfirmedAppFocus>>,
    global_state: GlobalState<'w>,
}

/// The display currently in front, paired with the Dock's edge — together they
/// give the usable viewport a window has to be fitted into.
type ActiveDisplayViewport<'w, 's> =
    Single<'w, 's, (&'static Display, Option<&'static DockPosition>), With<ActiveDisplayMarker>>;

type AddedWindowDefaults<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut WidthRatio,
        &'static ChildOf,
    ),
    Added<Window>,
>;

type WindowDefaultsQueries<'w, 's> = ParamSet<
    'w,
    's,
    (
        AddedWindowDefaults<'static, 'static>,
        Query<
            'static,
            'static,
            (&'static Bounds, Option<&'static ResizeMarker>),
            With<FocusedMarker>,
        >,
    ),
>;

const MAX_WINDOW_PADDING: i32 = 50;

fn clamped_window_padding(properties: &WindowProperties) -> (i32, i32) {
    (
        properties.horizontal_padding().clamp(0, MAX_WINDOW_PADDING),
        properties.vertical_padding().clamp(0, MAX_WINDOW_PADDING),
    )
}

type ManagedWindowPadding<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Window,
        &'static ChildOf,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
    ),
    Without<Unmanaged>,
>;

/// Re-applies per-window `horizontal_padding` and `vertical_padding` rules to
/// already-open managed windows whenever [`Config`] changes (TOML or Lua reload).
///
/// Only windows whose clamped padding actually changed are mutated or marked
/// dirty; floating, minimized, and hidden windows are excluded (becoming tiled
/// again re-applies padding in [`window_managed_trigger`]).
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn refresh_window_padding(
    mut windows: ManagedWindowPadding,
    apps: Query<&Application>,
    config: Res<Config>,
) {
    for (mut window, child_of, mut position, mut bounds, mut layout_position) in &mut windows {
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        let properties = WindowProperties::new(app, &window, &config);
        let (horizontal, vertical) = clamped_window_padding(&properties);
        if horizontal == window.horizontal_padding() && vertical == window.vertical_padding() {
            continue;
        }
        window.set_padding(WindowPadding::Horizontal(horizontal));
        window.set_padding(WindowPadding::Vertical(vertical));
        if !window.is_full_screen() {
            layout_position.set_changed();
            position.set_changed();
            bounds.set_changed();
        }
    }
}

/// Computes the passthrough keybinding set for the given window/app and
/// publishes it to the input thread. Called on focus change and config reload.
fn update_passthrough(window: &Window, app: &Application, config: &Config) {
    if !config.has_passthrough_rules() {
        crate::platform::input::set_focused_passthrough(Vec::new());
        return;
    }
    let properties = WindowProperties::new(app, window, config);
    crate::platform::input::set_focused_passthrough(properties.passthrough_keys());
}

/// Re-applies the configuration side effects that must follow any config change:
/// the per-display menubar-height override and the focused window's passthrough
/// keys. Shared by the TOML reload trigger ([`refresh_configuration_trigger`])
/// and the Lua reload system so both config sources behave identically on reload.
pub(crate) fn apply_config_side_effects(
    config: &Config,
    displays: &mut Query<&mut Display>,
    windows: &Windows,
    applications: &Query<&Application>,
) {
    let height = config.menubar_height();
    for mut display in &mut *displays {
        display.set_menubar_height_override(height);
    }

    // Recompute passthrough keys for the currently focused window.
    if let Some((window, entity)) = windows.focused()
        && let Some(parent) = windows.parent(entity)
        && let Ok(app) = applications.get(parent)
    {
        update_passthrough(window, app, config);
    }
}

/// Handles the event when an application switches to the front. It updates the focused window and PSN.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the application front switched event.
/// * `processes` - A query for all processes with their children.
/// * `applications` - A query for all applications.
/// * `focused_window` - A query for the focused window.
/// * `focus_follows_mouse_id` - The resource to track focus follows mouse window ID.
/// * `commands` - Bevy commands to trigger events and manage components.
pub(super) fn front_switched_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, &Children)>,
    applications: Query<&Application>,
    window_manager: Res<WindowManager>,
    mut confirmed_focus: Option<ResMut<ConfirmedAppFocus>>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    const FRONT_SWITCH_RETRY_SEC: u64 = 2;
    for event in messages.read() {
        let Event::ApplicationFrontSwitched { psn } = event else {
            continue;
        };

        let Some((BProcess(process), children)) =
            processes.iter().find(|process| &process.0.psn() == psn)
        else {
            debug!("Unable to find process with PSN {psn:?}");
            continue;
        };

        if children.len() > 1 {
            warn!("Multiple apps registered to process '{}'.", process.name());
        }
        let Some(&app_entity) = children.first() else {
            error!("No application for process '{}'.", process.name());
            continue;
        };
        let Some(app) = applications.get(app_entity).ok() else {
            error!("No application for process '{}'.", process.name());
            continue;
        };

        debug!("front switching process: {}", process.name());

        if let Ok(focused_id) = app.focused_window_id().inspect_err(|err| {
            warn!("can not get current focus: {err}");
        }) {
            if let Some(confirmed) = confirmed_focus.as_mut() {
                confirmed.record(app_entity, focused_id);
            }
            if let Some(point) = window_manager.cursor_position()
                && window_manager
                    .find_window_at_point(&point)
                    .is_ok_and(|window_id| window_id != focused_id)
            {
                // Window got focus without mouse movement - probably with a Cmd-Tab.
                // If so, bring it into view.
                config.set_skip_reshuffle(false);
                config.set_ffm_flag(None);
            }
            commands.trigger(SendMessageTrigger(Event::WindowFocused {
                window_id: focused_id,
            }));
        } else {
            // Transient AX error (e.g. kAXErrorCannotComplete during app transitions).
            // Schedule a retry to query the focused window once the app is ready.
            let timeout = Timeout::new(
                Duration::from_secs(FRONT_SWITCH_RETRY_SEC),
                Some(format!(
                    "Front switch retry for '{}' timed out.",
                    process.name()
                )),
                &mut commands,
            );
            commands.spawn((timeout, RetryFrontSwitch(app_entity)));
        }
    }
}

pub(super) fn theme_change_trigger(
    mut messages: MessageReader<Event>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut theme: Option<ResMut<SystemTheme>>,
) {
    for event in messages.read() {
        let Event::ThemeChanged = event else {
            continue;
        };

        let Some(ref mut theme) = theme else {
            continue;
        };

        let is_dark = crate::util::is_dark_mode();
        if theme.is_dark == is_dark {
            continue;
        }
        theme.is_dark = is_dark;
        info!("System theme changed: dark_mode={is_dark}");

        let Some(dim_ratio) = config.window_dim_ratio(is_dark) else {
            continue;
        };

        // Re-apply dimming to all windows that are NOT focused.
        let focused_id = windows.focused().map(|(window, _)| window.id());
        let windows_to_dim: Vec<WinID> = windows
            .iter()
            .filter(|(window, _)| Some(window.id()) != focused_id)
            .map(|(window, _)| window.id())
            .collect();

        if !windows_to_dim.is_empty() {
            window_manager.dim_windows(&windows_to_dim, dim_ratio);
        }
    }
}

/// Handles the event when a window gains focus. It updates the focused window, PSN, and reshuffles windows.
/// It also centers the mouse on the focused window if focus-follows-mouse is enabled.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the window focused event.
/// * `applications` - A query for all applications.
/// * `workspaces` - A query for the layout strips, to reorder the focused column.
/// * `restore_guards` - Guards absorbing the OS acknowledgment of a restored focus.
/// * `focus_history` - Per-workspace record of what was focused last.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `ctx` - Window queries, configuration and the command buffer.
#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_lines)]
pub(super) fn window_focused_trigger(
    mut messages: MessageReader<Event>,
    applications: Query<&Application>,
    mut workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut focus_state: FocusTriggerState,
    mut ctx: WindowCtx,
) {
    const STRAY_FOCUS_RETRY_SEC: u64 = 2;

    // Drain any same-frame `app.focused_window_id()` results recorded in
    // `UpdateSet::Events` without marking `ConfirmedAppFocus` changed when empty.
    let mut frame_app_focus: EntityHashMap<Option<WinID>> = if focus_state
        .confirmed_focus
        .as_deref()
        .is_some_and(|confirmed| !confirmed.0.is_empty())
    {
        focus_state
            .confirmed_focus
            .as_mut()
            .map(|confirmed| confirmed.0.drain().map(|(k, v)| (k, Some(v))).collect())
            .unwrap_or_default()
    } else {
        EntityHashMap::default()
    };

    let initial_focused = ctx
        .windows
        .focused()
        .map(|(window, entity)| (entity, window.id()));
    let mut current_focused = initial_focused;

    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        let Some((window, entity, parent)) = ctx.windows.find_parent(window_id) else {
            let timeout = Timeout::new(
                Duration::from_secs(STRAY_FOCUS_RETRY_SEC),
                None,
                &mut ctx.commands,
            );
            ctx.commands.spawn((timeout, StrayFocusEvent(window_id)));
            continue;
        };

        let Ok(app) = applications.get(parent) else {
            warn!("Unable to get parent for window {}.", window.id());
            continue;
        };

        // Guard against stale focus events: a delayed one (from
        // RetryFrontSwitch or a dont_focus re-assertion) must not pull
        // FocusedMarker back after focus has moved to another app.
        if !app.is_frontmost() {
            continue;
        }

        // Within the app, the window it says is focused wins over the id the
        // event carries, which may be a moment out of date. An app with native
        // tabs in particular answers with whichever member of the tab group it
        // decided to show. Follow it to that window rather than dropping the
        // event: dropping it leaves the strip parked where it was, so Cmd-Tab
        // into a tabbed terminal looks like nothing happened.
        //
        // Avoid redundant synchronous AX IPC in two cases:
        // 1. An echo for the non-tabbed window we just asked macOS to focus
        //    (`VerifyFocus` still checks on timeout if the app actually refused).
        // 2. Same-frame hits already read by `front_switched_trigger`,
        //    `retry_front_switch`, or an earlier `WindowFocused` in this batch.
        let skip_ax_recheck = current_focused.is_some_and(|(_, id)| id == window_id)
            && focus_state.verifying_focus.contains(entity)
            && !workspaces.iter().any(|(_, strip, _)| strip.tabbed(entity));

        let app_focused_id = if skip_ax_recheck {
            Some(window_id)
        } else {
            *frame_app_focus
                .entry(parent)
                .or_insert_with(|| app.focused_window_id().ok())
        };

        let (window, entity, window_id) = match app_focused_id {
            Some(current) if current != window_id => match ctx.windows.find_parent(current) {
                Some((current_window, current_entity, current_parent))
                    if current_parent == parent =>
                {
                    debug!(
                        "app {} reports window {current} focused, not {window_id}; following it",
                        app.name()
                    );
                    (current_window, current_entity, current)
                }
                // Nothing we track answers to that id, so the event really
                // is stale.
                _ => continue,
            },
            _ => (window, entity, window_id),
        };

        // Always keep passthrough in sync. An internal focus_entity call races
        // with the OS WindowFocused event; without this the passthrough keys
        // remain stale from a previously focused window.
        update_passthrough(window, app, &ctx.config);

        let already_focused = current_focused.is_some_and(|(_, id)| id == window_id);

        let managed = ctx
            .windows
            .get_managed(entity)
            .and_then(|(_, _, managed)| managed);
        if matches!(managed, Some(Unmanaged::Hidden)) {
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                if focus_state.floats_when_restored.contains(entity) {
                    entity_commands
                        .try_remove::<FloatsWhenRestored>()
                        .try_insert(Unmanaged::Floating);
                } else {
                    entity_commands.try_remove::<Unmanaged>();
                }
            }
            ctx.commands
                .trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
            continue;
        }

        // Handle tab switching: if the focused window is a tab, make it the leader.
        // Also reactivate the owning virtual strip before treating duplicate
        // focus as a no-op; the focus marker can be stale on a hidden strip.
        // Track the active workspace as a fallback so focus_history can record
        // a workspace id even when the entity hasn't been routed into a strip.
        let mut owner = None;
        let mut owning_workspace_id = None;
        let mut active_workspace_id = None;
        for (strip_entity, mut strip, active) in &mut workspaces {
            if active {
                active_workspace_id = Some(strip.id());
            }
            if owner.is_none() && strip.contains(entity) {
                if strip.tabbed(entity)
                    && let Some(index) = strip.position_of(entity)
                    && strip
                        .column(index)
                        .is_some_and(|column| column.top() != Some(entity))
                    && let Some(column) = strip.get_column_mut(index)
                {
                    column.move_to_front(entity);
                }
                owning_workspace_id = Some(strip.id());
                owner = Some((strip_entity, active));
            }
        }

        if owner.is_none() && managed.is_none() {
            // The window just spawned and has not yet been inserted into the strip.
            continue;
        }

        if let Some((strip_entity, active)) = owner
            && !active
            && let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity)
        {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }

        // Record before the already-focused short-circuit below: focus_entity
        // sets FocusedMarker synchronously, so OS-confirmed events for the
        // same entity would otherwise skip the write.
        if let Some(workspace_id) = owning_workspace_id.or(active_workspace_id) {
            focus_state
                .focus_history
                .record(workspace_id, entity, managed);
            if !already_focused && matches!(managed, Some(Unmanaged::Floating)) {
                ctx.commands
                    .trigger(crate::ecs::focus::PromoteFloatingLayer(Some(workspace_id)));
            }
        }

        // The restore guard absorbs the OS focus acknowledgment from a restore;
        // reshuffling on it would slide the strip away from where the restore
        // placed it. It may fire twice (front_switched_trigger synthesizes a
        // duplicate), so a match keeps the guard; focus moving elsewhere despawns it.
        let mut restored_focus = false;
        for (guard_entity, guard) in &focus_state.restore_guards {
            if guard.entity == entity {
                restored_focus = true;
            } else if let Ok(mut entity_commands) = ctx.commands.get_entity(guard_entity) {
                entity_commands.try_despawn();
            }
        }

        if already_focused {
            if restored_focus {
                continue;
            }
            // A repeat focus event for the window that already holds focus (a
            // new browser tab, an app re-activating) is not new layout
            // information, so it must not re-derive the strip offset — that
            // threw away a manual centering. Expose the window if it has been
            // scrolled off an edge, and otherwise leave the strip alone.
            if !focus_state.global_state.skip_reshuffle()
                && !focus_state.global_state.initializing()
            {
                ctx.commands.ensure_visible(entity);
            }
            continue;
        }

        current_focused = Some((entity, window_id));
    }

    // Apply `FocusedMarker` at most once for the final target in this frame's
    // batch: queueing `try_insert(FocusedMarker)` for multiple entities in one
    // deferred command buffer causes `maintain_focus_singleton` to queue
    // `try_remove::<FocusedMarker>()` on both of them, stripping focus entirely.
    if let Some((entity, window_id)) = current_focused
        && current_focused != initial_focused
        && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
    {
        entity_commands.try_insert(FocusedMarker);
        debug!("window {window_id} ({entity}) focused.");
    }
}

/// Handles Mission Control events, updating the `MissionControlActive` resource.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the Mission Control event.
/// * `mission_control_active` - The `MissionControlActive` resource.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn mission_control_trigger(
    mut messages: MessageReader<Event>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    mut mission_control_active: ResMut<MissionControlActive>,
    window_manager: Res<WindowManager>,
    mut ctx: WindowCtx,
) {
    for event in messages.read() {
        match event {
            Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop => {
                mission_control_active.as_mut().0 = true;
                for item in &workspaces {
                    if item.scrolling.is_some()
                        && let Ok(mut entity_commands) = ctx.commands.get_entity(item.entity)
                    {
                        entity_commands.try_remove::<Scrolling>();
                    }
                }
            }
            Event::MissionControlExit => {
                mission_control_active.as_mut().0 = false;

                // Check if some windows disappeared from the current workspace
                // - e.g. they were moved away during mission control.
                if let Some(mut active_strip) = workspaces.iter_mut().find(|item| item.active)
                    && let Ok(present_windows) =
                        window_manager.windows_in_workspace(active_strip.strip.id())
                {
                    let focused = ctx.windows.focused().map(|(_, focused)| focused);
                    let moved_windows = active_strip
                        .strip
                        .window_iter()
                        .filter_map(|entity| ctx.windows.get(entity).zip(Some(entity)))
                        .filter(|(window, _)| !present_windows.contains(&window.id()))
                        .collect::<Vec<_>>();
                    for (window, entity) in moved_windows {
                        // A parked tab's off-screen position can look like
                        // a move to another display; ignore it.
                        if active_strip.strip.is_parked_tab(entity) {
                            continue;
                        }
                        debug!(
                            "window {} {entity} moved, removing from workspace {}",
                            window.id(),
                            active_strip.strip.id(),
                        );
                        // Simply removing them from the current strip is enough,
                        // they will be re-detected during the workspace change.
                        active_strip.remove_preserving_focus(
                            entity,
                            focused,
                            &ctx.windows,
                            &displays,
                            &ctx.config,
                        );
                    }
                }
            }
            _ => (),
        }
    }
}

/// Dispatches process-related messages, such as application launch and termination.
///
const PROCESS_READY_TIMEOUT_SEC: u64 = 5;

fn process_ready_timeout(name: &str, commands: &mut Commands) -> Timeout {
    let timeout = Timeout::new(
        Duration::from_secs(PROCESS_READY_TIMEOUT_SEC),
        Some(format!(
            "Process '{name}' did not become ready in {PROCESS_READY_TIMEOUT_SEC}s.",
        )),
        commands,
    );
    // Stop rapid polling after the grace period, but keep Process and its
    // finishedLaunching/activationPolicy KVO so a late readiness notification
    // can resume discovery within the recovery window.
    Timeout {
        on_expire: Some(|entity| {
            entity.try_remove::<(FreshMarker, Timeout)>();
        }),
        ..timeout
    }
}

/// Handles application launch and termination events.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the application event.
/// * `processes` - A query for all processes.
/// * `commands` - Bevy commands to spawn or despawn entities.
pub(super) fn application_event_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, Entity)>,
    mut commands: Commands,
) {
    let find_process = |psn| {
        processes
            .iter()
            .find(|(BProcess(process), _)| process.psn() == psn)
    };

    for event in messages.read() {
        match &event {
            Event::ApplicationLaunched { psn, observer } => {
                if let Some((BProcess(process), entity)) = find_process(*psn) {
                    // Readiness KVO uses the same message as the initial launch.
                    // Re-arm an existing process instead of ignoring that signal.
                    let timeout = process_ready_timeout(process.name(), &mut commands);
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_insert((
                            FreshMarker,
                            crate::ecs::systems::PendingWindowRecovery::default(),
                            timeout,
                        ));
                    }
                    continue;
                }
                let process: BProcess = Process::new(psn, observer.clone()).into();
                if process.pid() == 0 {
                    debug!("Skipping process with PID 0 (likely kernel_task).");
                    continue;
                }
                let timeout = process_ready_timeout(process.name(), &mut commands);
                commands.spawn((
                    FreshMarker,
                    crate::ecs::systems::PendingWindowRecovery::default(),
                    timeout,
                    process,
                ));
            }

            Event::ApplicationTerminated { psn } => {
                if let Some((BProcess(process), entity)) = find_process(*psn) {
                    forget_enhanced_ui_state(process.pid());
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_despawn();
                    }
                }
            }
            _ => (),
        }
    }
}

/// Dispatches application-related messages, such as window creation, destruction, and resizing.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the window event.
/// * `windows` - A query for all windows.
/// * `displays` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to spawn or despawn entities.
pub(super) fn dispatch_application_messages(
    mut messages: MessageReader<Event>,
    windows: Windows,
    applications: Query<(&Application, &Children)>,
    floats_when_restored: Query<(), With<FloatsWhenRestored>>,
    mut commands: Commands,
) {
    let find_window = |window_id| windows.find(window_id);
    let unmanaged_of = |entity| windows.get_managed(entity).and_then(|(_, _, u)| u);

    for event in messages.read() {
        match &event {
            Event::WindowMinimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id) {
                    suspend_window_management(
                        entity,
                        Unmanaged::Minimized,
                        unmanaged_of(entity),
                        &mut commands,
                    );
                }
            }

            Event::WindowDeminimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id) {
                    restore_unmanaged_window(
                        entity,
                        Unmanaged::Minimized,
                        unmanaged_of(entity),
                        &floats_when_restored,
                        &mut commands,
                    );
                }
            }

            Event::ApplicationHidden { pid } => {
                let Some((_, children)) = applications.iter().find(|(app, _)| app.pid() == *pid)
                else {
                    warn!("Unable to find with pid {pid}");
                    continue;
                };
                for &entity in children {
                    suspend_window_management(
                        entity,
                        Unmanaged::Hidden,
                        unmanaged_of(entity),
                        &mut commands,
                    );
                }
            }

            Event::ApplicationVisible { pid } => {
                let Some((_, children)) = applications.iter().find(|(app, _)| app.pid() == *pid)
                else {
                    warn!("Unable to find application with pid {pid}");
                    continue;
                };
                for &entity in children {
                    // Only restore windows that were hidden by the app hide/show cycle.
                    // Preserve Minimized states and restore Floating windows as floating.
                    restore_unmanaged_window(
                        entity,
                        Unmanaged::Hidden,
                        unmanaged_of(entity),
                        &floats_when_restored,
                        &mut commands,
                    );
                }
            }
            _ => (),
        }
    }
}

/// Transitions `entity` into `target` (`Unmanaged::Minimized` or
/// `Unmanaged::Hidden`), preserving [`FloatsWhenRestored`] when floating (or
/// when transitioning from hidden to minimized) and clearing stale markers when
/// tiled.
fn suspend_window_management(
    entity: Entity,
    target: Unmanaged,
    current: Option<&Unmanaged>,
    commands: &mut Commands,
) {
    let Ok(mut entity_commands) = commands.get_entity(entity) else {
        return;
    };
    match (current, target) {
        (Some(cur), _) if *cur == target => {}
        (Some(Unmanaged::Floating), _) => {
            entity_commands.try_insert((target, FloatsWhenRestored));
        }
        (Some(Unmanaged::Hidden), Unmanaged::Minimized) => {
            entity_commands.try_insert(target);
        }
        (None, _) => {
            entity_commands
                .try_remove::<FloatsWhenRestored>()
                .try_insert(target);
        }
        // Preserve `Unmanaged::Minimized` when the owning app hides.
        _ => {}
    }
}

/// Restores `entity` when its current [`Unmanaged`] state matches `expected`,
/// returning it to [`Unmanaged::Floating`] if [`FloatsWhenRestored`] was set.
fn restore_unmanaged_window(
    entity: Entity,
    expected: Unmanaged,
    current: Option<&Unmanaged>,
    floats_when_restored: &Query<(), With<FloatsWhenRestored>>,
    commands: &mut Commands,
) {
    if current == Some(&expected)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        if floats_when_restored.contains(entity) {
            entity_commands
                .try_remove::<FloatsWhenRestored>()
                .try_insert(Unmanaged::Floating);
        } else {
            entity_commands.try_remove::<Unmanaged>();
        }
    }
}

/// Computes `(origin, size)` for a floating window rule's `grid` ratios within
/// `bounds`.
fn grid_rect(bounds: IRect, (rx, ry, rw, rh): (f64, f64, f64, f64)) -> (Origin, Size) {
    let x = bounds.min.x + round_px(f64::from(bounds.width()) * rx);
    let y = bounds.min.y + round_px(f64::from(bounds.height()) * ry);
    let w = round_px(f64::from(bounds.width()) * rw);
    let h = round_px(f64::from(bounds.height()) * rh);
    (Origin::new(x, y), Size::new(w, h))
}

fn clamp_origin_to_bounds(origin: IRect, size: Size, bounds: IRect) -> IRect {
    let max = (bounds.max - size).max(bounds.min);
    let min = origin.min.clamp(bounds.min, max);
    IRect::from_corners(min, min + size)
}

fn offset_frame_within_bounds(frame: IRect, bounds: IRect, offset: i32) -> IRect {
    let candidates = [
        (offset, offset),
        (offset, -offset),
        (-offset, offset),
        (-offset, -offset),
        (offset, 0),
        (-offset, 0),
        (0, offset),
        (0, -offset),
    ];

    for (dx, dy) in candidates {
        let moved = IRect::from_corners(
            Origin::new(frame.min.x + dx, frame.min.y + dy),
            Origin::new(frame.max.x + dx, frame.max.y + dy),
        );
        if moved.min.x >= bounds.min.x
            && moved.max.x <= bounds.max.x
            && moved.min.y >= bounds.min.y
            && moved.max.y <= bounds.max.y
        {
            return moved;
        }
    }

    frame
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_unmanaged_trigger(
    trigger: On<Add<Unmanaged>>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    // `Option<Single>` rather than `Single`: an unresolvable display would skip the
    // whole observer, but the strip removal below must still run without one.
    active_display: Option<ActiveDisplayViewport>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    const UNMANAGED_MAX_SCREEN_RATIO_NUM: i32 = 4;
    const UNMANAGED_MAX_SCREEN_RATIO_DEN: i32 = 5;
    const UNMANAGED_POP_OFFSET: i32 = 32;

    let entity = trigger.event().entity;
    let Some((_, _, Some(Unmanaged::Floating))) = ctx.windows.get_managed(entity) else {
        return;
    };

    debug!("Entity {entity} is floating.");
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<(VerifyWindowPosition, ReparkSuppressed)>();
    }

    // A window on a virtual row that isn't on screen is off-screen by design;
    // popping it onto the active display would paint it over the row the user
    // is actually looking at.
    let parked_out_of_view = workspaces
        .iter()
        .any(|item| !item.active && item.strip.contains(entity));

    // Drop the strip membership first, before anything below can bail early —
    // a floating window still reserves column space in the strip otherwise,
    // leaving a gap that never closes on its own.
    let focused = initializing
        .is_none()
        .then(|| ctx.windows.focused().map(|(_, focused)| focused))
        .flatten();
    for mut item in &mut workspaces {
        if item.strip.contains(entity) {
            remember_managed_strip(entity, &item.strip, Rejoin::VisibleRow, &mut ctx.commands);
            item.remove_preserving_focus(entity, focused, &ctx.windows, &displays, &ctx.config);
        }
    }

    let Some((display, dock)) = active_display.map(|display| *display) else {
        return;
    };
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);

    let Some((window, frame)) = ctx.windows.get(entity).zip(ctx.windows.frame(entity)) else {
        return;
    };
    let Some((_, app)) = ctx
        .windows
        .parent(entity)
        .and_then(|parent| apps.get(parent).ok())
    else {
        return;
    };

    let properties = WindowProperties::new(app, window, &ctx.config);

    // Skip the active-display reposition/resize during init; the strip
    // removal below still has to run.
    if parked_out_of_view {
        debug!("Entity {entity} is floating on a hidden virtual row, keeping its frame.");
    } else if let Some(ratios) = properties.grid_ratios() {
        let (origin, size) = grid_rect(display_bounds, ratios);
        ctx.commands.reposition_entity(entity, origin);
        ctx.commands.resize_entity(entity, size);
    } else if initializing.is_none() && !properties.floating(window) {
        let max_width = display_bounds.width() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let max_height = display_bounds.height() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let new_width = frame.width().min(max_width);
        let new_height = frame.height().min(max_height);

        let mut target_frame =
            IRect::from_corners(frame.min, frame.min + Origin::new(new_width, new_height));
        target_frame = clamp_origin_to_bounds(target_frame, target_frame.size(), display_bounds);
        target_frame =
            offset_frame_within_bounds(target_frame, display_bounds, UNMANAGED_POP_OFFSET);

        if target_frame.size() != frame.size() {
            ctx.commands.resize_entity(
                entity,
                Size::new(target_frame.width(), target_frame.height()),
            );
        }
        if target_frame.min != frame.min {
            ctx.commands.reposition_entity(entity, target_frame.min);
        }
    }
}

fn remember_managed_strip(
    entity: Entity,
    strip: &LayoutStrip,
    rejoin: Rejoin,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(PreviousManagedStrip {
            workspace_id: strip.id(),
            virtual_index: strip.virtual_index,
            index: strip.index_of(entity).unwrap_or(strip.len()),
            rejoin,
        });
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
#[allow(clippy::too_many_arguments)]
pub(super) fn window_minimized_trigger(
    trigger: On<Insert<Unmanaged>>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    active_display: Single<&Display, With<ActiveDisplayMarker>>,
    openers: Query<&OpenedFrom>,
    focus_history: Option<Res<FocusHistory>>,
    mut global_state: GlobalState,
    mut ctx: WindowCtx,
) {
    let entity = trigger.event().entity;
    if let Some((_, _, Some(Unmanaged::Minimized | Unmanaged::Hidden))) =
        ctx.windows.get_managed(entity)
    {
        debug!("Entity {entity} is minimized or hidden.");
        let display_bounds = active_display.bounds();
        let opener = openers.get(entity).ok().map(|opened| opened.0);
        let focused = (!global_state.initializing())
            .then(|| ctx.windows.focused().map(|(_, focused)| focused))
            .flatten();
        if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
            entity_commands.try_remove::<(OpenedFrom, VerifyWindowPosition, ReparkSuppressed)>();
            if focused == Some(entity) {
                entity_commands.try_remove::<FocusedMarker>();
            }
        }

        for mut item in &mut workspaces {
            if item.active {
                give_away_focus(
                    entity,
                    opener,
                    &ctx.windows,
                    &item.strip,
                    focus_history.as_deref(),
                    &display_bounds,
                    &mut global_state,
                    &mut ctx.commands,
                );
            }
            if item.strip.contains(entity) {
                remember_managed_strip(entity, &item.strip, Rejoin::AnyRow, &mut ctx.commands);
                item.remove_preserving_focus(entity, focused, &ctx.windows, &displays, &ctx.config);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RetileWidth {
    Measure,
    KeepShare,
    KeepColumn,
}

fn apply_retile_defaults(
    entity: Entity,
    display_bounds: IRect,
    properties: &WindowProperties,
    width_mode: RetileWidth,
    ctx: &mut WindowCtx,
) {
    // A window that opened floating never got the padding that
    // `apply_window_defaults` gives a tiled one.
    let (horizontal, vertical) = clamped_window_padding(properties);
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.queue_silenced(move |mut entity: EntityWorldMut| {
            if let Some(mut window) = entity.get_mut::<Window>() {
                window.set_padding(WindowPadding::Vertical(vertical));
                window.set_padding(WindowPadding::Horizontal(horizontal));
            }
        });
    }

    if matches!(width_mode, RetileWidth::KeepColumn) {
        return;
    }

    // Re-managing an existing window (e.g. after un-floating it) retains
    // its width under the dynamic rule. Fixed rules keep their old behavior.
    // `display_bounds` is the display's viewport, padding already out.
    let viewport_width = f64::from(display_bounds.width());
    if let Some(width_ratio) = properties.fixed_width_ratio() {
        let width = round_px(viewport_width * width_ratio);
        let height = display_bounds.height();
        ctx.commands.resize_entity(entity, Size::new(width, height));
        ctx.commands.set_width_share(entity, width_ratio);
    } else if matches!(width_mode, RetileWidth::Measure)
        && let Some(frame) = ctx.windows.moving_frame(entity)
        && display_bounds.width() > 0
    {
        let width = frame.width().min(display_bounds.width());
        if width != frame.width() {
            ctx.commands
                .resize_entity(entity, Size::new(width, frame.height()));
        }
        ctx.commands
            .set_width_share(entity, f64::from(width) / viewport_width);
    }
}

type ManagedStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Option<&'static ChildOf>,
        Has<ActiveWorkspaceMarker>,
    ),
    Without<Window>,
>;

fn insert_unplaced_window(
    entity: Entity,
    previous: Option<PreviousManagedStrip>,
    insert_at: Option<usize>,
    workspaces: &mut ManagedStrips,
    windows: &Windows,
) -> Option<(Entity, bool)> {
    for (_, mut strip, _, _, _) in workspaces.iter_mut() {
        if strip.contains(entity) {
            strip.remove(entity);
        }
    }
    if let Some(previous) = previous {
        for (strip_entity, mut strip, _, _, active) in workspaces.iter_mut() {
            if previous.came_from(&strip) {
                strip.insert_at(insert_at.unwrap_or(previous.index), entity);
                return Some((strip_entity, active));
            }
        }
    }
    let (strip_entity, mut active_strip, _, _, _) =
        workspaces.iter_mut().find(|(_, _, _, _, active)| *active)?;
    let insertion = insert_at.unwrap_or_else(|| {
        // Insert at the column the floating window visually overlaps so the
        // strip doesn't have to scroll to the end to expose the new column.
        windows
            .frame(entity)
            .and_then(|frame| {
                let center_x = frame.center().x;
                active_strip.all_columns().into_iter().position(|top| {
                    windows
                        .frame(top)
                        .is_some_and(|col| col.center().x > center_x)
                })
            })
            .unwrap_or(active_strip.len())
    });
    active_strip.insert_at(insertion, entity);
    Some((strip_entity, true))
}

fn resolve_managed_display_bounds(
    placed_display: Option<Entity>,
    previous: Option<PreviousManagedStrip>,
    workspaces: &ManagedStrips,
    displays: &crate::ecs::params::DisplayViewports,
    active_display: Option<&ActiveDisplayViewport>,
    config: &Config,
) -> Option<IRect> {
    let target_display = placed_display
        .or_else(|| {
            previous.and_then(|prev| {
                workspaces.iter().find_map(|(_, strip, _, parent, _)| {
                    prev.came_from(strip).then_some(parent.map(ChildOf::parent))
                })?
            })
        })
        .or_else(|| {
            workspaces
                .iter()
                .find_map(|(_, _, _, parent, active)| active.then_some(parent.map(ChildOf::parent)))
                .flatten()
        });
    target_display
        .and_then(|parent| displays.viewport(parent, config))
        .or_else(|| active_display.map(|active| active.0.actual_display_bounds(active.1, config)))
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
#[allow(clippy::too_many_arguments)]
pub(super) fn window_managed_trigger(
    trigger: On<Remove<Unmanaged>>,
    window_component: ComponentIdFor<Window>,
    active_display: Option<ActiveDisplayViewport>,
    displays: crate::ecs::params::DisplayViewports,
    apps: Query<(Entity, &Application)>,
    mut workspaces: ManagedStrips,
    previous_strips: Query<&PreviousManagedStrip>,
    placed_in_strip: Query<&crate::ecs::layout_ops::PlacedInStrip>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    // finish_setup handles the initial strip assignment during init.
    if initializing.is_some() {
        return;
    }
    // `On<Remove<Unmanaged>>` also fires when the entity is being despawned
    // (`new_archetype == None`) or when `Window` is removed alongside
    // `Unmanaged`. Only re-tile when `Window` survives in the new archetype.
    if !trigger
        .trigger()
        .new_archetype
        .is_some_and(|archetype| archetype.contains(*window_component))
    {
        return;
    }
    let entity = trigger.event().entity;

    debug!("Entity {entity} is managed again.");
    let placed = placed_in_strip.get(entity).ok().and_then(|placed| {
        workspaces
            .iter()
            .find_map(|(strip_entity, strip, _, parent, active)| {
                strip.contains(entity).then_some((
                    strip_entity,
                    parent.map(ChildOf::parent),
                    active,
                    placed.keep_width_share,
                ))
            })
    });
    let previous = previous_strips
        .get(entity)
        .ok()
        .copied()
        .filter(|previous| {
            previous.rejoin == Rejoin::AnyRow
                || workspaces
                    .iter()
                    .any(|(_, strip, _, _, active)| active && previous.came_from(strip))
        });
    let display_bounds = resolve_managed_display_bounds(
        placed.and_then(|(_, parent, _, _)| parent),
        previous,
        &workspaces,
        &displays,
        active_display.as_ref(),
        &ctx.config,
    );
    let mut insert_at = previous.map(|previous| previous.index);

    if let Some(display_bounds) = display_bounds
        && let Some(window) = ctx.windows.get(entity)
        && let Some((_, app)) = ctx
            .windows
            .parent(entity)
            .and_then(|parent| apps.get(parent).ok())
    {
        let properties = WindowProperties::new(app, window, &ctx.config);
        let width_mode = if placed.is_some_and(|(_, _, _, keep)| keep) {
            RetileWidth::KeepColumn
        } else if previous.is_some_and(|p| p.rejoin == Rejoin::AnyRow) {
            RetileWidth::KeepShare
        } else {
            RetileWidth::Measure
        };
        apply_retile_defaults(entity, display_bounds, &properties, width_mode, &mut ctx);

        // A visible slot from a manual float takes precedence over the rule.
        if previous.is_none_or(|previous| previous.rejoin == Rejoin::AnyRow) {
            insert_at = properties.insertion().or(insert_at);
        }
    }

    let landed_in = placed
        .map(|(strip_entity, _, active, _)| (strip_entity, active))
        .or_else(|| {
            insert_unplaced_window(entity, previous, insert_at, &mut workspaces, &ctx.windows)
        });

    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands
            .try_remove::<PreviousManagedStrip>()
            .try_remove::<FloatsWhenRestored>()
            .try_remove::<ReparkSuppressed>()
            .try_remove::<crate::ecs::layout_ops::PlacedInStrip>();
    }

    if let Some((strip_entity, false)) = landed_in {
        // This strip isn't on screen, so the window's current frame (possibly
        // popped onto the active display while unmanaged) must not be kept.
        // Marking the strip's position changed forces the layout to re-derive
        // this window's frame from the strip's off-screen origin, instead of
        // painting it over the active row while it still belongs to the hidden one.
        if let Ok((_, _, mut position, _, _)) = workspaces.get_mut(strip_entity) {
            position.set_changed();
        }
        return;
    }

    if let Some(origin) = ctx.windows.origin(entity) {
        ctx.commands.reposition_entity(entity, origin);
    }
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_insert(VerifyWindowPosition::default());
    }
    ctx.commands.reshuffle_around(entity);
}

/// Handles the event when a window is destroyed. The windows itself is not removed from the layout
/// strip. This happens in the On<Remove, Window> trigger.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the ID of the destroyed window.
/// * `active_display` - The active display and its layout strip.
/// * `apps` - A query for all applications.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `windows` - A query for all windows with their parent.
/// * `openers` - The window each window was opened from, if any.
/// * `window_manager` - Platform queries for lock state and active displays.
/// * `commands` - Bevy commands to despawn entities and trigger events.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn window_destroyed_trigger(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    mut apps: Query<&mut Application>,
    mut global_state: GlobalState,
    windows: Windows,
    openers: Query<&OpenedFrom>,
    focus_history: Option<Res<FocusHistory>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let mut destroy_suppressed: Option<bool> = None;

    for event in messages.read() {
        let Event::WindowDestroyed { window_id, source } = &event else {
            continue;
        };

        let Some((window, entity, parent)) = windows.find_parent(*window_id) else {
            debug!("Duplicate event: window {window_id} already destroyed.");
            continue;
        };

        // While the screen is locked, or while macOS reports no displays or a
        // display with no spaces yet, display reconfiguration moves windows across
        // spaces and emits destroy events for windows that are still alive. Keep
        // them here and tag them with `PendingDestroyCheck` so
        // `cleanup_unordered_windows` verifies liveness once unlocked and settled
        // (including floating, minimized/hidden, and native-tabbed windows).
        if *destroy_suppressed
            .get_or_insert_with(|| window_manager.screen_locked_or_displays_unsettled())
        {
            debug!(
                "Window {window_id} destroy ({source:?}) deferred while the screen is locked or displays are unsettled."
            );
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PendingDestroyCheck::new());
            }
            continue;
        }

        // Only the SLS notification is ambiguous — it also fires when a window merely leaves a
        // space, so it needs confirming. A `kAXUIElementDestroyedNotification` means the AX element
        // itself has been torn down and is taken at face value: confirming it against the app is
        // not just unnecessary but actively wrong, because both signals below lag the teardown.
        // `is_alive()` keeps succeeding on the dead element for apps that outlive their windows, and
        // the app's AX window list is still warm for a moment after the close. Re-checking them
        // raced the window back to life, leaving the entity in the strip and a permanent gap where
        // the window had been.
        if matches!(source, DestroySource::SpaceNotification) && window.is_alive() {
            debug!(
                "Window {} still present, this was SLS workspace change.",
                window.id()
            );
            continue;
        }

        let Ok(mut app) = apps.get_mut(parent) else {
            error!("Window {} has no parent!", window.id());
            continue;
        };

        app.unobserve_window(window);

        give_away_focus(
            entity,
            openers.get(entity).ok().map(|opened| opened.0),
            &windows,
            active_display.active_strip(),
            focus_history.as_deref(),
            &active_display.bounds(),
            &mut global_state,
            &mut commands,
        );

        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }

        // The window entity will be removed from the layout strip in the On<Remove> trigger.
    }
}

/// Drops a window's cached title when its app reports the title changed.
///
/// Runs before overview search and the broadcast handler read titles, so
/// they see the new title in the same frame it changed.
pub(super) fn invalidate_window_title(mut messages: MessageReader<Event>, windows: Windows) {
    for event in messages.read() {
        let Event::WindowTitleChanged { window_id } = &event else {
            continue;
        };
        if let Some((window, _)) = windows.find(*window_id) {
            window.invalidate_title();
        }
    }
}

/// Moves the focus away to a neighbour window.
#[allow(clippy::too_many_arguments)]
fn give_away_focus(
    entity: Entity,
    opener: Option<Entity>,
    windows: &Windows,
    active_strip: &LayoutStrip,
    focus_history: Option<&FocusHistory>,
    viewport: &IRect,
    config: &mut GlobalState,
    commands: &mut Commands,
) {
    // 2026-10-26: Dismissing an unfocused Emacs popup must not select another
    // tile. Only the disappearing window that owns focus can give it away.
    if windows
        .focused()
        .is_none_or(|(_, focused)| focused != entity)
    {
        return;
    }

    if active_strip.is_tabbed_display(entity)
        && let Some(sibling) = active_strip.tab_display_sibling(entity)
    {
        // Closing/losing focus on the active tab of a paneru-tabbed-display
        // stack must focus the next tab, not fall through to the
        // nearest-column search below — that search returns one
        // representative entity per column, and this column's own entry
        // was `entity` itself, so it would otherwise jump to an unrelated
        // neighbouring column.
        config.set_ffm_flag(None);
        commands.focus_entity(sibling, true);
        return;
    }

    if active_strip.tabbed(entity) {
        // Do not give away focus for tabbed windows.
        // Remaining tab gets the focus.
        return;
    }
    // The focused window going hands focus to its heir, so where focus lands
    // never depends on where the strip happens to be scrolled.
    let display_center = viewport.center().x;
    let closest = active_strip
        .heir(entity, opener)
        .or_else(|| {
            // When a focused floating window (not in `active_strip`) closes or
            // minimizes, return focus to the last focused managed window on
            // this workspace rather than jumping to whichever column happens
            // to sit nearest the display center.
            let candidate = focus_history
                .and_then(|history| history.last_managed(active_strip.id()))
                .filter(|&candidate| candidate != entity && active_strip.contains(candidate))?;
            let resolved = active_strip.active_tab(candidate).unwrap_or(candidate);
            (resolved != entity && matches!(windows.get_managed(resolved), Some((_, _, None))))
                .then_some(resolved)
        })
        .or_else(|| {
            active_strip
                .all_columns()
                .into_iter()
                .filter(|&candidate| candidate != entity)
                .filter_map(|candidate| {
                    let center = windows.moving_frame(candidate)?.center().x;
                    let distance = (center - display_center).abs();
                    Some((candidate, distance))
                })
                .min_by_key(|(_, dist)| *dist)
                .map(|(e, _)| e)
        })
        .or_else(|| {
            // Fallback when no candidate has a usable frame: pick any other
            // column in the strip. Without this, losing focus on the only
            // geometrically-known window would leave FocusedMarker unset and
            // silently break keybindings.
            active_strip
                .all_columns()
                .into_iter()
                .find(|&candidate| candidate != entity)
        });

    if let Some(neighbour) = closest
        && windows.get(neighbour).is_some()
    {
        config.set_ffm_flag(None);
        // Use focus_entity instead of triggering Event::WindowFocused: the
        // OS has usually handed focus to a different app after the current
        // window closed/hid, so window_focused_trigger's frontmost/focused
        // guards would reject a fabricated event. focus_entity calls the
        // AX API to raise the neighbour and inserts FocusedMarker directly.
        commands.focus_entity(neighbour, true);
    }
}

/// Handles the event when a new window is created. It adds the window to the manager and sets focus.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the new windows.
/// * `windows` - A query for all windows.
/// * `apps` - A query for all applications.
/// * `active_display` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to manage components and trigger events.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn spawn_window_trigger(
    mut trigger: On<SpawnWindowTrigger>,
    windows: Query<&Window>,
    mut apps: Query<(Entity, &mut Application)>,
    active_display: ActiveDisplay,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    mut commands: Commands,
) {
    let new_windows = &mut trigger.event_mut().0;

    while let Some(mut window) = new_windows.pop() {
        let window_id = window.id();

        if windows.iter().any(|window| window.id() == window_id) {
            continue;
        }

        let Ok(pid) = window.pid() else {
            trace!("Unable to get window pid for {window_id}");
            continue;
        };
        let Some((app_entity, mut app)) = apps.iter_mut().find(|(_, app)| app.pid() == pid) else {
            trace!("unable to find application with pid {pid}.");
            continue;
        };

        if tracing::enabled!(Level::DEBUG) {
            let title = window.title().unwrap_or_default();
            let role = window.role().unwrap_or_default();
            let subrole = window.subrole().unwrap_or_default();
            let element = window
                .element()
                .map(|element| format!("{element}"))
                .unwrap_or_default();
            debug!(
                "created {window_id} title: {title} role: {role} subrole: {subrole} element: {element}",
            );
        }

        if app.observe_window(&window).is_err() {
            warn!("Error observing window {window_id}.");
        }

        // Initial AX frame before per-window padding rules run in
        // `apply_window_defaults`, where `set_padding` adjusts the cached frame.
        let Ok(frame) = window.update_frame().inspect_err(|err| error!("{err}")) else {
            continue;
        };
        let position = Position(frame.min);
        let bounds = Bounds(frame.size());
        let width_ratio =
            WidthRatio(f64::from(frame.width()) / f64::from(active_display.bounds().width()));
        let layout_position = LayoutPosition::default();

        let title = window.title().unwrap_or_default();
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let app_name = app.name().to_string();
        let bundle_id = app.bundle_id().unwrap_or_default();
        let window_frame = crate::util::frame_from_irect(frame);

        // Insert the window into the internal Bevy state.
        // This insertion triggers window attributes observer.
        if let Ok(mut app_commands) = commands.get_entity(app_entity) {
            app_commands.try_remove::<crate::ecs::systems::PendingWindowRecovery>();
        }
        commands.spawn((
            position,
            bounds,
            width_ratio,
            window,
            layout_position,
            ChildOf(app_entity),
        ));

        commands.trigger(SendMessageTrigger(Event::WindowSpawned {
            window_id,
            pid,
            app_name,
            bundle_id,
            title,
            role,
            subrole,
            frame: window_frame,
            floating: false,
            managed: true,
        }));
    }

    if initializing.is_none()
        && restore
            .as_deref()
            .is_some_and(crate::ecs::restore::SessionRestore::has_pending_windows)
    {
        commands.trigger(RestoreWindowState);
    }
}

/// The padded viewport width of the display showing most of `frame`.
fn viewport_width_under(
    frame: IRect,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
) -> Option<i32> {
    displays
        .iter()
        .map(|(display, dock)| {
            let shown = frame.intersect(display.bounds()).size();
            (i64::from(shown.x) * i64::from(shown.y), display, dock)
        })
        .filter(|(area, ..)| *area > 0)
        .max_by_key(|(area, ..)| *area)
        .map(|(_, display, dock)| display.actual_display_bounds(dock, config).width())
}

pub(super) fn apply_window_defaults(
    mut windows: WindowDefaultsQueries,
    apps: Query<(Entity, &Application)>,
    active_display: ActiveDisplay,
    displays: Query<(&Display, Option<&DockPosition>)>,
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
) {
    // A rule's width, and what the focused window leaves of it, is a share of
    // the padded viewport. Prefer any in-flight `ResizeMarker` so a spawn
    // mid-animation complements the target width rather than an intermediate frame.
    let active_width = f64::from(active_display.actual_bounds(&config).width());
    let focused_ratio = (active_width > 0.0)
        .then(|| {
            windows.p1().single().ok().map(|(bounds, resize)| {
                let width = resize.map_or(bounds.0.x, |resize| resize.0.x);
                f64::from(width) / active_width
            })
        })
        .flatten();
    for (ref mut window, mut position, mut bounds, mut width_ratio, child) in windows.p0() {
        let Ok((_, app)) = apps.get(child.parent()) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &config);
        debug!("Applying window defaults for '{}'", window.id());

        let initializing = initializing.is_some();

        // Do not add padding to floating windows.
        if properties.floating(window) {
            // Skip grid_ratios during init: we don't know this window's display.
            if !initializing && let Some(ratios) = properties.grid_ratios() {
                let (origin, size) = grid_rect(active_display.actual_bounds(&config), ratios);
                window.reposition(origin);
                window.resize(size);
            }
            continue;
        }
        let (hpadding, vpadding) = clamped_window_padding(&properties);
        window.set_padding(WindowPadding::Vertical(vpadding));
        window.set_padding(WindowPadding::Horizontal(hpadding));
        let frame = window.frame();
        position.0 = frame.min;
        bounds.bypass_change_detection().0 = frame.size();
        // During init the window's display needn't be the active one.
        let viewport_width =
            viewport_width_under(frame, &displays, &config).map_or(active_width, f64::from);
        if viewport_width > 0.0 {
            width_ratio.0 = f64::from(frame.width()) / viewport_width;
        }

        // Apply configured width AFTER update_frame so it isn't overwritten.
        // A rule's width is of the padded viewport, as a preset's is.
        // Safe during init: this only resizes, it doesn't reposition, so a
        // window on an inactive display stays put.
        if let Some(width) = properties.width_ratio(focused_ratio) {
            let new_width = round_px(viewport_width * width);
            if new_width > 0 {
                let height = window.frame().height();
                window.resize(Size::new(new_width, height));
                // `WindowOS::resize` already reads back the post-clamp AX frame
                // (including any app-enforced minimum width), so reuse `window.frame()`
                // instead of issuing a redundant AX IPC round-trip.
                let frame = window.frame();
                position.0 = frame.min;
                bounds.bypass_change_detection().0 = frame.size();
                width_ratio.0 = width;
            }
        }
    }
}

/// Finds the strip a newly created window belongs to, as `(strip, is_active)`.
///
/// Asks the window server which Space holds the window, starting with the active strip's
/// Space. For another Space the target is its selected virtual row, else its lowest
/// `virtual_index` (the same pick as `workspace_change_handler`). When the Space cannot be
/// determined the active strip is returned, which is the historical behavior.
fn home_strip(
    window_id: WinID,
    strips: &[(Entity, &LayoutStrip, bool, bool)],
    window_manager: &WindowManager,
) -> Option<(Entity, bool)> {
    let (active_entity, active_id) = strips
        .iter()
        .find_map(|&(entity, strip, active, _)| active.then_some((entity, strip.id())))?;
    let on_space = |space_id| {
        window_manager
            .windows_in_workspace(space_id)
            .is_ok_and(|windows| windows.contains(&window_id))
    };
    if on_space(active_id) {
        return Some((active_entity, true));
    }

    let mut checked = vec![active_id];
    for (_, strip, _, _) in strips {
        if checked.contains(&strip.id()) {
            continue;
        }
        checked.push(strip.id());
        if !on_space(strip.id()) {
            continue;
        }
        let target = strips
            .iter()
            .filter(|(_, other, _, _)| other.id() == strip.id() && !other.is_fullscreen())
            .min_by_key(|(_, other, _, selected)| other.priority_key(*selected))
            .map(|(entity, _, _, _)| entity);
        if let Some(entity) = target {
            return Some((*entity, false));
        }
    }
    debug!("Space of new window {window_id} unknown, using the active strip.");
    Some((active_entity, true))
}

/// Marks `entity` as opened from the focused window when it landed in the
/// column right of it.
fn remember_opener(
    entity: Entity,
    strip: &LayoutStrip,
    windows: &Windows,
    commands: &mut Commands,
) {
    if let Some((_, opener)) = windows.focused()
        && let (Ok(at), Ok(from)) = (strip.index_of(entity), strip.index_of(opener))
        && from + 1 == at
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(OpenedFrom(opener));
    }
}

type SpawnStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
    Without<Window>,
>;

#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn apply_window_positions(
    added: Populated<Entity, Added<Window>>,
    mut workspaces: SpawnStrips,
    window_manager: Res<WindowManager>,
    apps: Query<&Application>,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    restoration: Option<Res<PaneruState>>,
    sent_hidden: Query<(), With<crate::ecs::desktop::SentToInactiveDesktop>>,
    mut ctx: WindowCtx,
) {
    for entity in added {
        if workspaces
            .iter()
            .any(|(_, strip, _, _, _, _)| strip.tabbed(entity))
        {
            debug!("Ignoring tabbed {entity} attributes.");
            continue;
        }

        let Some(window) = ctx.windows.get(entity) else {
            continue;
        };
        let Some(parent) = ctx.windows.parent(entity) else {
            continue;
        };
        let Ok(app) = apps.get(parent) else {
            continue;
        };

        if crate::ecs::restore::matches_startup_restore_state(
            entity,
            window,
            app,
            restore.as_deref(),
            restoration.as_deref(),
            &ctx.config,
        ) {
            continue;
        }

        let properties = WindowProperties::new(app, window, &ctx.config);

        if properties.floating(window) {
            if let Some(mut strip) = workspaces
                .iter_mut()
                .find_map(|(_, strip, _, _, _, _)| strip.contains(entity).then_some(strip))
            {
                strip.remove(entity);
            }
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                // Avoid managing window if it's floating.
                entity_commands.try_insert(Unmanaged::Floating);
            }
            // As for a tiled window below: the window may have taken focus
            // before Paneru tracked its app, so no focus event will follow.
            if initializing.is_none() && !properties.dont_focus() && !sent_hidden.contains(entity) {
                debug!("Synthesizing WindowFocused for newly spawned floating window {entity}");
                ctx.commands
                    .trigger(SendMessageTrigger(Event::WindowFocused {
                        window_id: window.id(),
                    }));
            }
            continue;
        }

        // During startup, the window is already inserted into some strip by finish_setup
        // (or placed on an inactive Desktop strip by `apply_window_desktop_rules`).
        let existing_strip_active = workspaces
            .iter()
            .find_map(|(_, strip, _, _, active, _)| strip.contains(entity).then_some(active));
        let allready_inserted = existing_strip_active.is_some();
        let sent_to_inactive = sent_hidden.contains(entity);
        let mut on_hidden_space = existing_strip_active == Some(false) || sent_to_inactive;
        if initializing.is_none()
            && !allready_inserted
            && !sent_to_inactive
            && let Some((target, is_active)) = home_strip(
                window.id(),
                &workspaces
                    .iter()
                    .map(|(e, s, _, _, active, sel)| (e, s, active, sel))
                    .collect::<Vec<_>>(),
                &window_manager,
            )
            && let Ok((_, mut strip, mut strip_position, strip_reposition, _, _)) =
                workspaces.get_mut(target)
        {
            if is_active {
                let focused_index = ctx
                    .windows
                    .focused()
                    .and_then(|(_, focused)| strip.index_of(focused).ok());
                // Attempt inserting the window at a pre-defined position.
                let insert_at = properties.insertion().or_else(|| {
                    // Otherwise attempt inserting it after the current focus.
                    focused_index.and_then(|idx| (idx + 1 < strip.len()).then_some(idx + 1))
                });

                debug!("New window {entity} adding at {}", *strip);
                match insert_at {
                    Some(after) => {
                        debug!("New window inserted at {after}");
                        let insertion = after.min(strip.len());
                        strip.insert_at(insertion, entity);
                        // Keep the focused column at the same screen x when a
                        // background window lands at or left of it: shifting the
                        // strip origin (and any in-flight animation target) by
                        // the new column's width absorbs the slot shift on the
                        // left without moving existing windows.
                        if properties.dont_focus()
                            && focused_index.is_some_and(|idx| insertion <= idx)
                            && let Some(width) =
                                ctx.windows.moving_frame(entity).map(|frame| frame.width())
                        {
                            strip_position.0.x -= width;
                            if let Some(mut target) = strip_reposition {
                                target.0.x -= width;
                            }
                        }
                    }
                    None => strip.append(entity),
                }
                remember_opener(entity, &strip, &ctx.windows, &mut ctx.commands);
            } else {
                // The window opened on a Space the user is not looking at.
                debug!("New window {entity} appended to inactive {}", *strip);
                strip.append(entity);
                on_hidden_space = true;
            }
        }

        // During init, skip per-window reshuffles. finish_setup does a single
        // reshuffle after all windows are added.
        if initializing.is_none() {
            if properties.dont_focus() {
                if let Some((focus, prev)) = ctx.windows.focused() {
                    debug!(
                        "Not focusing new window {entity}, keeping focus on '{}'",
                        focus.title().unwrap_or_default()
                    );
                    ctx.commands.focus_entity(prev, true);
                }
            } else if !on_hidden_space {
                debug!("Synthesizing WindowFocused for newly spawned window {entity}");
                ctx.commands
                    .trigger(SendMessageTrigger(Event::WindowFocused {
                        window_id: window.id(),
                    }));
            }
        }
    }
}

/// Whether a `notify` event kind indicates that a watched config file's
/// content or write time changed.
///
/// `RecommendedWatcher` (`FSEvents`) emits `Data(Content)`, while `notify` 9's
/// `PollWatcher` emits `Data(Any)` for content changes and
/// `Metadata(WriteTime)` for mtime-only changes.
fn is_config_reload_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::WriteTime)
                | ModifyKind::Data(DataChange::Content | DataChange::Any),
        )
    )
}

pub(super) fn refresh_configuration_trigger(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
    mut config: ResMut<Config>,
    mut watcher: Option<NonSendMut<Box<dyn Watcher>>>,
    windows: Windows,
    mut displays: Query<&mut Display>,
    applications: Query<&Application>,
) {
    for event in messages.read() {
        let Event::ConfigRefresh(event) = event else {
            continue;
        };

        let Some(ref mut watcher) = watcher else {
            continue;
        };

        match event.kind {
            kind if is_config_reload_event(kind) => (),
            EventKind::Remove(_) => {
                for path in &event.paths {
                    _ = watcher.unwatch(path).inspect_err(|err| {
                        error!("unwatching the config '{}': {err}", path.display());
                    });
                }
                continue;
            }
            _ => continue,
        }

        // An init.lua disables the TOML path entirely, so there is nothing here
        // to reload — see `CONFIGURATION_FILE`.
        if crate::config::CONFIGURATION_FILE.is_none() {
            continue;
        }

        for path in &event.paths {
            // The Lua init script shares this watcher and `ConfigRefresh` event;
            // it is reloaded separately by `lua_reload_system`. Skip it here so
            // we never try to TOML-parse a Lua file.
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
            {
                continue;
            }
            if let Some(symlink) = symlink_target(path) {
                debug!(
                    "symlink '{}' changed, replacing the watcher.",
                    symlink.display()
                );
                if let Some(new_watcher) =
                    crate::ecs::rewatch_configs(&window_manager, path.as_path())
                {
                    **watcher = new_watcher;
                }
            }
            info!("Reloading configuration file; {}", path.display());
            _ = config.reload_config(path.as_path()).inspect_err(|err| {
                error!("loading config '{}': {err}", path.display());
            });
        }

        apply_config_side_effects(&config, &mut displays, &windows, &applications);
    }
}

pub(super) fn window_removal_trigger(
    trigger: On<Remove<Window>>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    windows: Windows,
    initializing: Option<Res<Initializing>>,
    config: Res<Config>,
    focus_history: Option<ResMut<FocusHistory>>,
) {
    let entity = trigger.event().entity;
    if let Some(mut focus_history) = focus_history {
        focus_history.forget(entity);
    }
    let focused = initializing
        .is_none()
        .then(|| windows.focused().map(|(_, focused)| focused))
        .flatten();

    for mut item in &mut workspaces {
        if item.strip.contains(entity) {
            debug!(
                "Removing despawned entity {entity} from strip {}",
                item.strip.id()
            );
            item.remove_preserving_focus(entity, focused, &windows, &displays, &config);
        }
    }
}

pub(super) fn send_message_trigger(
    trigger: On<SendMessageTrigger>,
    mut messages: MessageWriter<Event>,
) {
    let event = &trigger.event().0;
    messages.write(event.clone());
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn cleanup_timeout_trigger(
    trigger: On<Remove<Timeout>>,
    all_timeouts: Query<&Timeout>,
    mut commands: Commands,
) {
    if let Ok(timeout) = all_timeouts.get(trigger.entity)
        && let Some(system_id) = timeout.system_id
    {
        commands.unregister_system(system_id);
    }
}

/// How long a slow app has to apply a requested size before the window counts
/// as having refused it.
const RESIZE_REFUSAL_TIMEOUT: Duration = Duration::from_secs(1);

type UnanchoredWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static Bounds,
        Ref<'static, ResizeMarker>,
        Option<&'static AwaitResize>,
    ),
    Without<ResizeAnchor>,
>;

type ResizedWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static mut Bounds,
        Option<&'static ResizeAnchor>,
        Has<FocusedMarker>,
        Option<&'static Unmanaged>,
    ),
>;

type RefusedResizes<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static mut AwaitResize,
    ),
>;

/// Windows whose real frame still trails the layout.
type UnsettledWindows<'w, 's> =
    Query<'w, 's, (), Or<(With<ResizeMarker>, With<PendingPositionWrite>)>>;

/// Records the center a window resizes around. That is the center of where the
/// window is moving to, so a resize during a strip animation keeps the place
/// the animation settles on. A resize that replaces one still running has no
/// settled width to go with that place, so it keeps the center on screen. A
/// resize that starts while an earlier one waits on the app, with the window
/// still in place, keeps the earlier center.
pub(super) fn record_resize_anchor(
    trigger: On<Insert<ResizeMarker>>,
    windows: UnanchoredWindows,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    let Ok((position, reposition, bounds, marker, waiting)) = windows.get(entity) else {
        return;
    };
    let x = destination_x(position, reposition);
    let center = waiting.filter(|waiting| waiting.x == x).map_or_else(
        || {
            // Replacing a component keeps the tick it was added at.
            let replaced = marker.added() != marker.last_changed();
            let origin = if replaced {
                position.0
            } else {
                position.0.with_x(x)
            };
            IRect::from_corners(origin, origin + bounds.0).center().x
        },
        |waiting| x + waiting.anchor_offset,
    );
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(ResizeAnchor(center));
        entity_commands.try_remove::<AwaitResize>();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn window_resize_verifier(
    mut removed: RemovedComponents<ResizeMarker>,
    deferred: Query<Entity, (With<PendingResizeVerify>, Without<PendingPositionWrite>)>,
    resizing: Query<(), With<ResizeMarker>>,
    writing: Query<(), With<PendingPositionWrite>>,
    dropped: Query<(), With<DroppedResize>>,
    drag: Res<crate::ecs::drag::WindowDrag>,
    mut windows: ResizedWindows,
    layout_strips: Query<&LayoutStrip>,
    mut commands: Commands,
) {
    use std::cmp::Ordering;
    let mut seen = EntityHashSet::default();
    for entity in deferred.iter().chain(removed.read()) {
        if !seen.insert(entity) {
            continue;
        }
        // A resize a change of display dropped: the app hasn't been asked for
        // the new width yet, so its frame is no answer to check.
        if dropped.contains(entity)
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<DroppedResize>();
            entity_commands.try_remove::<PendingResizeVerify>();
            if !resizing.contains(entity) {
                entity_commands.try_remove::<ResizeAnchor>();
            }
            continue;
        }
        if resizing.contains(entity) || drag.holds(entity) {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingResizeVerify>();
            }
            continue;
        }
        if writing.contains(entity) {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PendingResizeVerify);
            }
            continue;
        }
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        entity_commands.try_remove::<(ResizeAnchor, PendingResizeVerify)>();
        let Ok((mut window, position, reposition, mut bounds, anchor, _, unmanaged)) =
            windows.get_mut(entity)
        else {
            continue;
        };
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        let Ok(frame) = window.update_frame() else {
            continue;
        };

        let actual_size = frame.size();
        let expected_size = bounds.0;

        if sizes_match(actual_size, expected_size) {
            continue;
        }
        debug!(
            "window '{}'({}) did not fully resized to {}, was {} instead",
            window.title().unwrap_or_default(),
            window.id(),
            expected_size,
            actual_size,
        );
        if let Some(anchor) = anchor {
            let x = destination_x(position, reposition);
            entity_commands.try_insert(AwaitResize {
                timer: Timer::new(RESIZE_REFUSAL_TIMEOUT, TimerMode::Once),
                requested: expected_size,
                x,
                anchor_offset: anchor.0 - x,
            });
        }
        bounds.0 = actual_size;

        // we may hitting minimum width constraint on this window or this window isn't resizable.
        // if this window is a part of a column, other windows in the column might have resized(shrunk) successfully,
        // which leaves an empty space next to those windows.
        // try to expand those windows to fill the empty space. (it's free real estate after all)
        //
        // note that those windows might have max window constraints or isn't resiable.
        // so we need to ignore cases where windows are failing to expand to the target.
        if fuzzy_equal(actual_size.x, expected_size.x) == Ordering::Less {
            let Some(column) = layout_strips
                .iter()
                .find_map(|strip| strip.column_of(entity))
            else {
                continue;
            };

            let get_window_frame = |entity| {
                windows
                    .get(entity)
                    .map(|(_, position, _, bounds, _, _, _)| {
                        IRect::from_corners(position.0, position.0 + bounds.0)
                    })
                    .ok()
            };

            let Some(column_width) = column.width(&get_window_frame) else {
                continue;
            };

            column
                .window_iter()
                .filter(|e| *e != entity)
                .for_each(|entity| {
                    if let Some(width) = get_window_frame(entity).as_ref().map(IRect::width)
                        && width < column_width
                    {
                        commands.resize_entity(entity, Size::new(column_width, actual_size.y));
                    }
                });
        }
    }
}

/// Reconciles the native column after grace and restores placement around its
/// focused member if any member still refuses the requested size.
pub(super) fn settle_refused_resize(
    mut waiting: RefusedResizes,
    mut windows: ResizedWindows,
    unsettled: UnsettledWindows,
    layout_strips: Query<&LayoutStrip>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for (entity, position, reposition, mut wait) in &mut waiting {
        if !wait.timer.tick(time.delta()).is_finished() {
            continue;
        }
        let column = layout_strips
            .iter()
            .find_map(|strip| strip.column_of(entity));
        if column.as_ref().is_some_and(|column| {
            column
                .window_iter()
                .any(|member| unsettled.contains(member))
        }) {
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<AwaitResize>();
        }
        let stayed_in_place = destination_x(position, reposition) == wait.x;
        let Some(column) = column else {
            continue;
        };
        let mut owner = None;
        let mut refused = false;
        let mut complete = true;
        let mut column_width = 0;
        for member in column.window_iter() {
            let Ok((mut window, position, reposition, mut bounds, _, focused, _)) =
                windows.get_mut(member)
            else {
                complete = false;
                continue;
            };
            let Ok(frame) = window.update_frame() else {
                complete = false;
                continue;
            };
            let size = frame.size();
            column_width = column_width.max(size.x);
            if bounds.0 != size {
                bounds.0 = size;
            }
            if member == entity {
                refused = !sizes_match(size, wait.requested);
            }
            if stayed_in_place && focused && destination_x(position, reposition) == wait.x {
                owner = Some(member);
            }
        }
        if !complete {
            continue;
        }
        // Layout uses the master's width for every stack member. Keep the
        // widest accepted width so a refusing sibling cannot be overwritten.
        for member in column.window_iter() {
            if let Ok((_, _, _, mut bounds, _, _, _)) = windows.get_mut(member)
                && bounds.0.x != column_width
            {
                bounds.0.x = column_width;
            }
        }
        if refused && let Some(owner) = owner {
            if let Ok(mut entity_commands) = commands.get_entity(owner) {
                entity_commands.try_insert(ResizeAnchor(wait.x + wait.anchor_offset));
            }
            commands.reshuffle_around(owner);
        }
    }
}

fn destination_x(position: &Position, reposition: Option<&RepositionMarker>) -> i32 {
    reposition.map_or(position.0.x, |target| target.0.x)
}

fn sizes_match(actual: Size, expected: Size) -> bool {
    // note: macOS loves to make window sizes to even numbers, so we treat actual+1 as equal.
    fuzzy_equal(actual.x, expected.x) == Ordering::Equal
        && fuzzy_equal(actual.y, expected.y) == Ordering::Equal
}

fn fuzzy_equal<N>(actual_size: N, expected_size: N) -> Ordering
where
    N: std::ops::Sub<Output = N> + Ord + From<i8>,
{
    let diff = expected_size - actual_size;

    if diff < N::from(-1) {
        Ordering::Less
    } else if diff > N::from(1) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, RemoveKind, RenameMode};

    #[test]
    fn config_reload_event_matches_fsevents_and_poll_watcher_notify_v9() {
        assert!(is_config_reload_event(EventKind::Modify(ModifyKind::Data(
            DataChange::Content
        ))));
        assert!(is_config_reload_event(EventKind::Modify(ModifyKind::Data(
            DataChange::Any
        ))));
        assert!(is_config_reload_event(EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::WriteTime)
        )));
        assert!(!is_config_reload_event(EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Permissions)
        )));
        assert!(!is_config_reload_event(EventKind::Modify(
            ModifyKind::Name(RenameMode::Any)
        )));
        assert!(!is_config_reload_event(EventKind::Create(CreateKind::File)));
        assert!(!is_config_reload_event(EventKind::Remove(RemoveKind::File)));
        assert!(!is_config_reload_event(EventKind::Access(AccessKind::Any)));
    }
}

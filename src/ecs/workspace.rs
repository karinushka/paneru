use bevy::app::{App, Plugin, PostUpdate, PreUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Add, RemovedComponents};
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Changed, Has, With, Without};
use bevy::ecs::schedule::common_conditions::{
    not, on_message, resource_exists, resource_exists_and_changed, resource_removed,
};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{
    Commands, Local, NonSend, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::common_conditions::on_timer;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use tracing::{Level, debug, error, info, instrument, warn};

use super::{ActiveDisplayMarker, SpawnWindowTrigger};
use crate::commands::{
    Direction, MoveFocus, Operation, WindowCommands, filter_window_operations,
    get_window_in_direction,
};
use crate::config::Config;
use crate::ecs::drag::{ColumnInTransit, WindowDrag};
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{
    LayoutStrip, PARKED_STRIP_SLIVER, compensate_left_removal, origin_exposing,
    remove_left_column_width, shift_origin_after_left_removal, strip_origin_for_window,
};
use crate::ecs::layout_ops::convert_widths;
use crate::ecs::overview::OverviewInput;
use crate::ecs::params::{ActiveDisplay, WindowCtx, Windows};
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, EnsureVisibleMarker, FocusedMarker, Initializing,
    ManualStripOffset, NativeFullscreenMarker, PendingDestroyCheck, Position, RaiseWindow,
    ReparkSuppressed, RepositionMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger,
    SpawnCommandsExt, Timeout, Unmanaged,
};
use crate::errors::Result;
use crate::events::{DestroySource, Event};
use crate::manager::{Application, Display, Origin, Window, WindowManager};
use crate::platform::{Pid, WinID, WorkspaceId};
use crate::types::windowset::workspace_move;

pub struct WorkspaceEventsPlugin;

/// Suppresses the popup for a strip activated by startup session restore.
/// Removed after that activation so later user switches still flash.
#[derive(Component)]
pub(crate) struct RestoredActivation;

/// The strip, its origin, whether it's visible, and its saved position, as
/// [`handle_virtual_window_moves`] needs them to slide a strip to/from its
/// parked position.
type MovableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Has<ActiveWorkspaceMarker>,
        Option<&'static mut PreviousStripPosition>,
        Has<ManualStripOffset>,
    ),
    Without<Window>,
>;

/// The saved origin and any in-flight `RepositionMarker`, as
/// [`show_active_workspace`] needs them to restore a strip.
type RestorableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Position,
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static PreviousStripPosition>,
        Option<&'static RepositionMarker>,
    ),
    Without<Window>,
>;

/// `p0`: strips added this tick. `p1`: rewrites indexes of strips sharing
/// their workspace. Must be a `ParamSet` since `p1` aliases `p0` mutably.
type RenumberStrips<'w, 's> = ParamSet<
    'w,
    's,
    (
        Query<'static, 'static, &'static LayoutStrip, Added<LayoutStrip>>,
        Query<'static, 'static, (Entity, &'static mut LayoutStrip)>,
    ),
>;

/// Workspace identity, display ownership, and popup-specific activation state.
type PopupStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Has<RestoredActivation>,
    ),
>;

/// Non-restore workspace activations observed during a `SessionRestore` grace window.
type UserActivatedStrips<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static LayoutStrip),
    (Added<ActiveWorkspaceMarker>, Without<RestoredActivation>),
>;

/// Strips whose layout changed this tick, along with whether they are shown.
type ChangedStrips<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
    Changed<LayoutStrip>,
>;

type DestroyableStrips<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        Entity,
        Option<&'static ChildOf>,
        Option<&'static NativeFullscreenMarker>,
    ),
>;

impl Plugin for WorkspaceEventsPlugin {
    fn build(&self, app: &mut App) {
        const DISPLAY_CHANGE_CHECK_FREQ: Duration = Duration::from_secs(1);

        let reap_workspaces = |config: Option<Res<Config>>| {
            config.is_some_and(|config| config.reap_empty_workspaces())
        };
        let renumber_workspaces =
            |config: Option<Res<Config>>| config.is_some_and(|config| config.renumber_workspaces());
        let workspace_or_display_activated =
            |workspace_activated: Query<(), Added<ActiveWorkspaceMarker>>,
             display_activated: Query<(), Added<ActiveDisplayMarker>>| {
                !workspace_activated.is_empty() || !display_activated.is_empty()
            };

        app.add_systems(
            PreUpdate,
            (switch_virtual_workspace_bind, move_virtual_workspace_bind)
                .in_set(super::PreUpdateSet::Dispatch)
                .after(OverviewInput)
                .run_if(on_message::<Event>),
        );
        app.add_systems(
            PreUpdate,
            find_orphaned_workspaces
                .in_set(super::PreUpdateSet::Dispatch)
                .after(crate::ecs::display::reconcile_displays)
                .run_if(on_timer(DISPLAY_CHANGE_CHECK_FREQ)),
        );
        app.add_systems(
            Update,
            (
                renumber_virtual_indexes
                    .run_if(|added: Query<(), Added<LayoutStrip>>| !added.is_empty()),
                reap_empty_virtual_workspaces
                    .run_if(reap_workspaces)
                    .run_if(not(resource_exists::<Initializing>))
                    .run_if(not(resource_exists::<super::restore::SessionRestore>)),
                reap_emptied_virtual_workspaces
                    .run_if(reap_workspaces)
                    .run_if(not(resource_exists::<Initializing>))
                    .run_if(not(resource_exists::<super::restore::SessionRestore>)),
                reap_restored_leftovers
                    .run_if(reap_workspaces)
                    .run_if(resource_removed::<super::restore::SessionRestore>),
                compact_virtual_indexes
                    .after(renumber_virtual_indexes)
                    .after(reap_empty_virtual_workspaces)
                    .after(reap_emptied_virtual_workspaces)
                    .after(reap_restored_leftovers)
                    .run_if(renumber_workspaces)
                    .run_if(not(resource_exists::<Initializing>))
                    .run_if(not(resource_exists::<super::restore::SessionRestore>))
                    .run_if(
                        strips_need_compacting
                            .or_eager(resource_exists_and_changed::<Config>)
                            .or_eager(resource_removed::<Initializing>)
                            .or_eager(resource_removed::<super::restore::SessionRestore>),
                    ),
                workspace_change_handler.run_if(on_message::<Event>),
                workspace_created_handler.run_if(on_message::<Event>),
                handle_virtual_window_moves,
                detect_moved_windows
                    .run_if(not(resource_exists::<Initializing>))
                    .run_if(no_setup_restore),
            )
                .in_set(super::UpdateSet::Events),
        );
        app.add_systems(
            Update,
            (
                show_active_workspace,
                record_user_workspace_activation
                    .run_if(resource_exists::<super::restore::SessionRestore>),
            )
                .in_set(super::UpdateSet::Workspace),
        );
        app.add_systems(
            PostUpdate,
            (
                workspace_destroyed_handler
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .run_if(on_message::<Event>),
                flash_workspace_on_activation
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(workspace_or_display_activated)
                    .before(crate::ecs::systems::update_flash_messages),
            ),
        );
        app.add_observer(cleanup_active_workspace_marker)
            .add_observer(cleanup_selected_space_marker);
    }
}

/// Marker component to move a window to a specific virtual index on its current workspace.
#[derive(Component)]
pub(super) struct VirtualMoveMarker {
    pub target_virtual_index: u32,
    pub move_focus: MoveFocus,
}

#[derive(Component, Debug)]
pub(crate) struct PreviousStripPosition {
    pub origin: Origin,
    pub focus: Option<Entity>,
}

/// Guard spawned alongside the re-focus of a restored strip's remembered
/// window. The OS's focus acknowledgment arrives several ticks after the
/// strip was already placed at its saved origin, so without this guard
/// `autocenter_window_on_focus` and `window_focused_trigger`'s reshuffle would
/// slide the strip away again (a visible wiggle on every switch); both skip
/// the named entity while this marker exists. It is despawned once focus
/// moves elsewhere, or expires via `timeout_ticker`.
#[derive(Component, Debug)]
pub(crate) struct RestoreFocusMarker {
    pub entity: Entity,
}

/// Long enough for the OS focus acknowledgments to arrive, short enough that
/// a user re-clicking the restored window soon after the switch gets the
/// normal expose-reshuffle back.
const RESTORE_FOCUS_GUARD_TIMEOUT: Duration = Duration::from_secs(2);

fn spawn_restore_focus_guard(entity: Entity, commands: &mut Commands) {
    let timeout = Timeout::new(RESTORE_FOCUS_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, RestoreFocusMarker { entity }));
}

/// Guard spawned when `show_active_workspace` writes a restored strip's
/// `Position` directly (`virtual_workspace_animations = false`). That write
/// only fixes the strip's own aggregate offset instantly; individual member
/// windows still get re-evaluated by `position_layout_windows` on a
/// following tick (via `position_layout_strips` reacting to the strip's now
/// -`Changed<Position>`), using whatever `Position` they were last left at —
/// which, for a lower stack member parked while its strip was hidden, can
/// land close enough to its restored target that neither the "offscreen
/// distance" nor the "parked at the corner" heuristic recognizes it as a
/// restore-driven move. Left to the ordinary heuristic, that move animates,
/// riding along even though the strip itself just snapped. While a live
/// guard names a strip, `position_layout_windows` snaps every member
/// window directly, bypassing that heuristic entirely. Expires via
/// `timeout_ticker` like `RestoreFocusMarker`.
#[derive(Component, Debug)]
pub(crate) struct SnapStripMarker {
    pub strip: Entity,
}

/// Long enough for the settle described above to actually finish (it can
/// take more than one tick), short enough that an ordinary layout change
/// shortly after a switch still animates normally.
const SNAP_STRIP_GUARD_TIMEOUT: Duration = Duration::from_millis(500);

/// On a strip a snapping switch activated, for `show_active_workspace`.
#[derive(Component)]
pub(crate) struct SnapActivation;

#[derive(Clone, Copy)]
enum SwitchMotion {
    Animate,
    Instant { park_guard: bool },
}

pub(crate) fn spawn_snap_strip_guard(strip: Entity, commands: &mut Commands) {
    let timeout = Timeout::new(SNAP_STRIP_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, SnapStripMarker { strip }));
}

fn fullscreen_window_in_strip(
    workspace_id: WorkspaceId,
    strip: &LayoutStrip,
    windows: &Windows,
    window_manager: &WindowManager,
) -> Option<Entity> {
    window_manager
        .windows_in_workspace(workspace_id)
        .ok()
        .and_then(|window_ids| {
            window_ids.into_iter().find_map(|window_id| {
                windows
                    .find_managed(window_id)
                    .map(|(_, entity)| entity)
                    .filter(|entity| strip.contains(*entity))
            })
        })
        .or_else(|| {
            windows.managed_iter().find_map(|(window, entity, _)| {
                (strip.contains(entity) && window.is_full_screen()).then_some(entity)
            })
        })
        .or_else(|| {
            windows
                .focused()
                .map(|(_, entity)| entity)
                .filter(|entity| strip.contains(*entity))
        })
}

type ChangeableWorkspaces<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Option<&'static ChildOf>,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct MovedWindowGuards<'w, 's> {
    drag: Res<'w, WindowDrag>,
    in_transit: Query<'w, 's, &'static ColumnInTransit>,

    sticky_windows: Query<'w, 's, (), With<crate::ecs::desktop::StickyWindowMarker>>,
    desktop_bridge: Option<NonSend<'w, crate::manager::spaces::DesktopBridge>>,
    reconcile_state: Option<Res<'w, crate::ecs::display::DisplayReconcileState>>,
}

fn active_space_for_display(
    display_id: objc2_core_graphics::CGDirectDisplayID,
    census: Option<&crate::ecs::desktop::DesktopCensus>,
    window_manager: &WindowManager,
) -> Option<WorkspaceId> {
    census
        .and_then(|c| c.active_space(display_id))
        .or_else(|| window_manager.active_display_space(display_id).ok())
}

fn is_space_fullscreen(
    display_id: objc2_core_graphics::CGDirectDisplayID,
    space_id: WorkspaceId,
    census: Option<&crate::ecs::desktop::DesktopCensus>,
    window_manager: &WindowManager,
) -> bool {
    census
        .and_then(|c| {
            crate::manager::spaces::SpaceId::new(space_id)
                .and_then(|sid| c.0.find_space(sid))
                .map(|rec| rec.kind.is_fullscreen())
        })
        .unwrap_or_else(|| window_manager.is_fullscreen_space(display_id))
}

#[allow(clippy::too_many_arguments)]
fn spawn_fullscreen_strip(
    old_strip_entity: Entity,
    old_strip: &mut LayoutStrip,
    fullscreen_window: Entity,
    space_id: WorkspaceId,
    display: (Entity, &Display),
    selected: bool,
    commands: &mut Commands,
) -> Option<Entity> {
    let original_index = old_strip.index_of(fullscreen_window).ok()?;
    let marker = NativeFullscreenMarker {
        layout_strip: old_strip_entity,
        workspace_id: old_strip.id(),
        index: original_index,
    };
    old_strip.remove(fullscreen_window);
    let mut spawned = commands.spawn((
        Position(display.1.bounds().min),
        marker,
        LayoutStrip::fullscreen(space_id, fullscreen_window),
        ChildOf(display.0),
    ));
    if selected {
        spawned.insert(SelectedVirtualMarker);
    }
    Some(spawned.id())
}

fn reconcile_secondary_displays(
    displays: &Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    workspaces: &mut ChangeableWorkspaces,
    windows: &Windows,
    census: Option<&crate::ecs::desktop::DesktopCensus>,
    window_manager: &WindowManager,
    commands: &mut Commands,
) {
    for (display, display_entity, is_active_display) in displays {
        if is_active_display {
            continue;
        }
        let Some(sec_space_id) = active_space_for_display(display.id(), census, window_manager)
        else {
            continue;
        };
        let best = workspaces
            .iter()
            .filter(|(strip, _, _, _, _)| strip.id() == sec_space_id)
            .min_by_key(|(strip, _, _, selected, _)| strip.priority_key(*selected))
            .map(|(_, entity, _, selected, _)| (entity, selected));
        match best {
            Some((strip_entity, false)) => {
                if let Ok(mut ec) = commands.get_entity(strip_entity) {
                    ec.try_insert(SelectedVirtualMarker);
                }
            }
            None if is_space_fullscreen(display.id(), sec_space_id, census, window_manager) => {
                let candidate = window_manager
                    .windows_in_workspace(sec_space_id)
                    .ok()
                    .and_then(|space_wids| {
                        workspaces
                            .iter()
                            .filter(|(strip, _, _, _, child)| {
                                !strip.is_fullscreen()
                                    && child.is_some_and(|c| c.parent() == display_entity)
                            })
                            .find_map(|(strip, entity, _, _, _)| {
                                let fs_win = space_wids.iter().find_map(|&wid| {
                                    let (_, win_entity) = windows.find_managed(wid)?;
                                    strip.contains(win_entity).then_some(win_entity)
                                })?;
                                Some((entity, fs_win))
                            })
                    });
                if let Some((old_entity, fs_win)) = candidate
                    && let Ok((mut old_strip, _, _, _, _)) = workspaces.get_mut(old_entity)
                {
                    spawn_fullscreen_strip(
                        old_entity,
                        &mut old_strip,
                        fs_win,
                        sec_space_id,
                        (display_entity, display),
                        true,
                        commands,
                    );
                }
            }
            Some((_, true)) | None => {}
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(crate) fn workspace_change_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: ChangeableWorkspaces,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    census: Option<Res<crate::ecs::desktop::DesktopCensus>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let triggered = messages.read().any(|event| match event {
        Event::SpaceChanged => true,
        Event::SpaceCurrentChanged { space_id } => {
            debug!("space current changed: {space_id}");
            true
        }
        _ => false,
    });
    messages.clear();
    if !triggered {
        return;
    }

    reconcile_secondary_displays(
        &displays,
        &mut workspaces,
        &windows,
        census.as_deref(),
        &window_manager,
        &mut commands,
    );

    let Some((active_display, display_entity, _)) =
        displays.iter().find(|(_, _, is_active)| *is_active)
    else {
        return;
    };

    let Some(workspace_id) =
        active_space_for_display(active_display.id(), census.as_deref(), &window_manager)
    else {
        error!("Unable to get active workspace id!");
        return;
    };

    let Ok((remove_from, best_target)) = workspaces.iter().try_fold(
        (None, None::<(bool, u32, Entity)>),
        |(remove_from, best), (strip, entity, active, selected, _)| {
            if active && strip.id() == workspace_id {
                debug!("Workspace id {} already active", strip.id());
                return Err(());
            }
            let remove_from = if active {
                debug!("Workspace id {} no longer active", strip.id());
                Some(entity)
            } else {
                remove_from
            };
            let best = if strip.id() == workspace_id {
                let (not_selected, virtual_index) = strip.priority_key(selected);
                let candidate = (not_selected, virtual_index, entity);
                match best {
                    Some(prev) if (prev.0, prev.1) <= (candidate.0, candidate.1) => Some(prev),
                    _ => Some(candidate),
                }
            } else {
                best
            };
            Ok((remove_from, best))
        },
    ) else {
        return;
    };
    let mut insert_into = best_target.map(|(_, _, entity)| entity);

    if insert_into.is_none()
        && let Some(old_space) = remove_from
        && is_space_fullscreen(
            active_display.id(),
            workspace_id,
            census.as_deref(),
            &window_manager,
        )
        && let Ok((mut old_strip, old_strip_entity, _, _, _)) = workspaces.get_mut(old_space)
        && let Some(fullscreen_window) =
            fullscreen_window_in_strip(workspace_id, &old_strip, &windows, &window_manager)
    {
        debug!("workspace_change: space={workspace_id} fullscreen");
        insert_into = spawn_fullscreen_strip(
            old_strip_entity,
            &mut old_strip,
            fullscreen_window,
            workspace_id,
            (display_entity, active_display),
            false,
            &mut commands,
        );
    }

    if let Some(into) = insert_into
        && let Ok(mut entity_commands) = commands.get_entity(into)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

// macOS reports a window on its old space until a setup restore moves its frame.
fn no_setup_restore(session: Option<Res<super::restore::SessionRestore>>) -> bool {
    !session.is_some_and(|session| session.is_cross_space())
}

#[allow(clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(crate) fn detect_moved_windows(
    activated_workspace: Single<Entity, Added<ActiveWorkspaceMarker>>,
    mut workspaces: Query<(
        &mut LayoutStrip,
        Entity,
        Has<NativeFullscreenMarker>,
        Option<&ChildOf>,
    )>,
    apps: Query<&Application>,
    guards: MovedWindowGuards,
    window_manager: Res<WindowManager>,
    mut ignored_windows: Local<HashSet<WinID>>,
    mut ctx: WindowCtx,
) {
    const IGNORED_CACHE_LIMIT: usize = 1000;
    if ignored_windows.len() > IGNORED_CACHE_LIMIT {
        ignored_windows.clear();
    }
    let Ok((workspace_id, target_display)) = workspaces
        .get(*activated_workspace)
        .map(|(strip, _, _, child)| (strip.id(), child.map(ChildOf::parent)))
    else {
        return;
    };
    debug!("workspace {workspace_id}");

    let strips = workspaces
        .iter()
        .filter_map(|strip| (strip.0.id() == workspace_id).then_some(strip.0))
        .collect::<Vec<_>>();
    let find_window = |window_id| {
        ctx.windows
            .find_managed(window_id)
            .map(|(_, entity)| entity)
    };
    let Ok((moved_windows, mut unresolved)) =
        windows_not_in_strips(workspace_id, find_window, &strips, &window_manager).inspect_err(
            |err| {
                warn!("unable to get windows in the current workspace: {err}");
            },
        )
    else {
        return;
    };
    // Skip known, but unmanaged windows.
    unresolved.retain(|window_id| {
        !ignored_windows.contains(window_id) && ctx.windows.find(*window_id).is_none()
    });

    if !unresolved.is_empty() {
        let unresolved_ids = unresolved.iter().copied().collect::<HashSet<_>>();
        // Narrow to owning PIDs via WindowServer metadata before touching AX
        // IPC so unresponsive unrelated apps cannot stall the main thread.
        let owners: Vec<(WinID, Pid)> = unresolved_ids
            .iter()
            .filter_map(|&wid| window_manager.window_owner(wid).map(|pid| (wid, pid)))
            .collect();
        let owner_pids: HashSet<Pid> = owners.iter().map(|&(_, pid)| pid).collect();
        let mut queried_pids = HashSet::new();
        // Retry unresolved window IDs: during startup bruteforce, windows on
        // inactive workspaces may have stale AX attributes (e.g. AXGroup instead
        // of AXWindow). Now that this workspace is active, re-query only the
        // owning apps' window lists — the AX data should be correct.
        let retry_windows = apps
            .iter()
            .filter(|app| owner_pids.contains(&app.pid()))
            .flat_map(|app| {
                queried_pids.insert(app.pid());
                app.window_list(&ctx.config)
                    .into_iter()
                    .filter(|window| unresolved_ids.contains(&window.id()))
            })
            .collect::<Vec<_>>();
        let found_ids: HashSet<WinID> = retry_windows.iter().map(|window| window.id()).collect();
        for &(wid, pid) in &owners {
            if queried_pids.contains(&pid) && !found_ids.contains(&wid) {
                ignored_windows.insert(wid);
            }
        }
        if !retry_windows.is_empty() {
            debug!(
                "retrying unresolved windows: {}",
                retry_windows
                    .iter()
                    .map(|window| format!("{}", window.id()))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            ctx.commands.trigger(SpawnWindowTrigger(retry_windows));
        }
    }

    if guards
        .reconcile_state
        .is_some_and(|state| state.is_settling())
    {
        return;
    }

    let moved_windows: Vec<_> = moved_windows
        .into_iter()
        .filter(|&entity| {
            !guards.drag.carries(entity)
                && !guards
                    .in_transit
                    .iter()
                    .any(|column| column.contains(entity))
        })
        .collect();
    if moved_windows.is_empty() {
        return;
    }
    // Spaces some display still has. A window from one that none has came
    // with all its space's windows, its display unplugged, and its workspaces
    // follow it whole: `find_orphaned_workspaces`.
    let mut listed: Option<HashSet<WorkspaceId>> = None;
    let sticky_map = guards.desktop_bridge.as_ref().map(|bridge| {
        let wids: Vec<WinID> = moved_windows
            .iter()
            .copied()
            .filter(|&entity| !guards.sticky_windows.contains(entity))
            .filter_map(|entity| ctx.windows.get_managed(entity).map(|(w, _, _)| w.id()))
            .collect();
        bridge.sticky_windows(&wids)
    });
    let (newly_sticky, moved_set) = moved_windows.iter().copied().fold(
        (Vec::new(), bevy::ecs::entity::EntityHashSet::default()),
        |(mut sticky, mut moved), entity| {
            if guards.sticky_windows.contains(entity) {
                return (sticky, moved);
            }
            if let Some((window, _, _)) = ctx.windows.get_managed(entity)
                && sticky_map
                    .as_ref()
                    .and_then(|map| map.get(&window.id()).copied())
                    == Some(true)
            {
                sticky.push(entity);
                return (sticky, moved);
            }
            if let Some((strip, _, fullscreen, _)) = workspaces
                .iter()
                .find(|(strip, _, _, _)| strip.contains(entity))
            {
                let from = strip.id();
                if fullscreen {
                    return (sticky, moved);
                }
                let listed = listed.get_or_insert_with(|| {
                    window_manager
                        .present_displays()
                        .into_iter()
                        .flat_map(|(_, spaces)| spaces)
                        .collect()
                });
                if !listed.contains(&from) {
                    debug!(
                        "Window {entity} came with space {from}, which is gone; it moves with it."
                    );
                    return (sticky, moved);
                }
            }
            moved.insert(entity);
            (sticky, moved)
        },
    );
    for entity in newly_sticky {
        for (mut strip, _, _, _) in &mut workspaces {
            if strip.contains(entity) {
                strip.remove(entity);
            }
        }
        if let Ok(mut ec) = ctx.commands.get_entity(entity) {
            ec.try_insert((crate::ecs::desktop::StickyWindowMarker, Unmanaged::Floating));
        }
    }
    if moved_set.is_empty() {
        return;
    }

    if is_batch_workspace_move(workspace_id, &moved_set, &workspaces)
        && let Some(display_entity) = target_display
    {
        ctx.commands.queue(move |world: &mut World| {
            crate::ecs::display::migrate_moved_windows_for_space(
                world,
                display_entity,
                workspace_id,
            );
        });
        return;
    }

    for entity in moved_windows {
        if !moved_set.contains(&entity) {
            continue;
        }

        // A parked tab's off-screen position can look like a move to another
        // display; don't split the group over it. A move of the active tab is
        // honored below and takes the whole group along.
        if workspaces
            .iter()
            .any(|(strip, _, _, _)| strip.is_parked_tab(entity))
        {
            continue;
        }

        debug!("Window {entity} moved to workspace {workspace_id}.");
        let group = workspaces
            .iter()
            .find_map(|(strip, _, _, _)| strip.relocation_group(entity));
        let moving_entities = group
            .as_ref()
            .map_or_else(|| vec![entity], |group| group.members().to_vec());
        for (mut strip, strip_entity, _, _) in &mut workspaces {
            if strip_entity == *activated_workspace {
                strip.append_relocation_group(entity, group.as_ref());
            } else if moving_entities.iter().any(|&m| strip.contains(m)) {
                for moving_entity in &moving_entities {
                    strip.remove(*moving_entity);
                }
            }
        }
    }
}

fn is_batch_workspace_move(
    workspace_id: WorkspaceId,
    moved_set: &bevy::ecs::entity::EntityHashSet,
    workspaces: &Query<(
        &mut LayoutStrip,
        Entity,
        Has<NativeFullscreenMarker>,
        Option<&ChildOf>,
    )>,
) -> bool {
    workspaces.iter().any(|(strip, _, fullscreen, child)| {
        if fullscreen || strip.id() == workspace_id {
            return false;
        }
        let matching: Vec<Entity> = strip
            .window_iter()
            .filter(|entity| moved_set.contains(entity))
            .collect();
        if matching.is_empty() {
            return false;
        }
        if child.is_none() {
            return true;
        }
        let first_group = strip.relocation_group(matching[0]);
        matching.iter().any(|&entity| {
            !first_group.as_ref().map_or(entity == matching[0], |group| {
                group.members().contains(&entity)
            })
        })
    })
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(crate) fn workspace_destroyed_handler(
    mut messages: MessageReader<Event>,
    mut workspaces: DestroyableStrips,
    live_windows: Query<(), With<Window>>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut focus_history: ResMut<FocusHistory>,
    mut commands: Commands,
) {
    let mut present_display_ids = None;
    for event in messages.read() {
        let Event::SpaceDestroyed { space_id } = &event else {
            continue;
        };
        focus_history.forget_workspace(*space_id);

        let matching: Vec<_> = workspaces
            .iter()
            .filter(|(strip, _, _, _)| strip.id() == *space_id)
            .map(|(strip, entity, parent, fullscreen)| {
                let window = strip.first();
                (
                    entity,
                    parent.map(ChildOf::parent),
                    window.zip(fullscreen.cloned()),
                )
            })
            .collect();
        if matching.is_empty() {
            continue;
        }

        for (entity, parent, fullscreen) in matching {
            // macOS deletes the spaces of a removed display and moves their windows later.
            // Keep the strip, so that display reconciliation can move the windows in order.
            if fullscreen.is_none()
                && let Ok((strip, _, _, _)) = workspaces.get(entity)
                && strip.len() > 0
            {
                let present_ids = present_display_ids.get_or_insert_with(|| {
                    window_manager
                        .present_displays()
                        .into_iter()
                        .map(|(present, _)| present.id())
                        .collect::<HashSet<_>>()
                });
                let display_present = parent
                    .and_then(|parent| displays.get(parent).ok())
                    .is_some_and(|display| present_ids.contains(&display.id()));
                if !display_present {
                    debug!("Workspace destroyed {space_id} with its display; keeping its windows");
                    if let Some(parent) = parent {
                        crate::ecs::display::orphan_strip(entity, parent, &mut commands);
                    }
                    continue;
                }
            }

            if let Some((
                window,
                NativeFullscreenMarker {
                    layout_strip,
                    workspace_id,
                    index,
                },
            )) = fullscreen
            {
                let mut strip = workspaces
                    .iter_mut()
                    .find_map(|(strip, entity, _, _)| (entity == layout_strip).then_some(strip));
                if strip.is_none() {
                    strip = workspaces
                        .iter_mut()
                        .find_map(|(strip, _, _, _)| (strip.id() == workspace_id).then_some(strip));
                }

                if let Some(mut strip) = strip
                    && live_windows.contains(window)
                {
                    debug!(
                        "previously fullscreened window {entity} inserted at {}",
                        index
                    );
                    strip.insert_at(index, window);
                    commands.reshuffle_around(window);
                }
            }

            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                debug!("Workspace destroyed {space_id} {entity}");
                entity_commands.try_despawn();
            }
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn workspace_created_handler(
    mut messages: MessageReader<Event>,
    displays: Query<(
        &Display,
        Entity,
        Option<&DockPosition>,
        Has<ActiveDisplayMarker>,
    )>,
    census: Option<Res<crate::ecs::desktop::DesktopCensus>>,
    window_manager: Res<WindowManager>,
    workspaces: Query<&LayoutStrip>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut spawned = HashSet::new();
    let mut present_displays = None;
    for event in messages.read() {
        let Event::SpaceCreated { space_id } = &event else {
            continue;
        };

        if !spawned.insert(*space_id) || workspaces.into_iter().any(|strip| strip.id() == *space_id)
        {
            debug!("Workspace {space_id} already exists");
            continue;
        }
        let target_display_id = census
            .as_ref()
            .and_then(|c| c.display_for_space(*space_id))
            .or_else(|| {
                present_displays
                    .get_or_insert_with(|| window_manager.present_displays())
                    .iter()
                    .find(|(_, spaces)| spaces.contains(space_id))
                    .map(|(d, _)| d.id())
            });
        let owner = target_display_id
            .and_then(|id| displays.iter().find(|(d, _, _, _)| d.id() == id))
            .or_else(|| displays.iter().find(|(_, _, _, active)| *active));
        let Some((target_disp, display_entity, dock, _)) = owner else {
            continue;
        };
        let disp_id = target_disp.id();
        debug!("Workspace create {space_id} on display {disp_id}");
        let strip = LayoutStrip::new(*space_id, 0);
        let origin = target_disp.actual_display_bounds(dock, &config).min;
        commands.spawn_layout_strip(strip, origin, display_entity, false);
    }
}

fn windows_not_in_strips<F: Fn(WinID) -> Option<Entity>>(
    workspace_id: WorkspaceId,
    find_window: F,
    strips: &[&LayoutStrip],
    window_manager: &WindowManager,
) -> Result<(Vec<Entity>, Vec<WinID>)> {
    window_manager
        .windows_in_workspace(workspace_id)
        .map(|ids| {
            let mut moved = Vec::new();
            let mut unresolved = Vec::new();
            for id in ids {
                if let Some(entity) = find_window(id) {
                    // If window exists in any of the active workspace rows.
                    if strips.iter().any(|strip| strip.contains(entity)) {
                        continue;
                    }
                    moved.push(entity);
                } else {
                    unresolved.push(id);
                }
            }
            (moved, unresolved)
        })
}

type OrphanStrips<'w, 's> = Populated<
    'w,
    's,
    (
        &'static LayoutStrip,
        Entity,
        &'static Timeout,
        Option<&'static ChildOf>,
    ),
    (With<Timeout>, Without<NativeFullscreenMarker>),
>;

#[instrument(level = Level::DEBUG, skip_all)]
fn find_orphaned_workspaces(
    orphans: OrphanStrips,
    displays: Populated<(&Display, Entity)>,
    fullscreen: Query<&LayoutStrip, With<NativeFullscreenMarker>>,
    windows: Query<&Window>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let present = window_manager.present_displays();
    let mut rehomed = false;
    // The workspaces of each space no display lists, and whether any has
    // waited its time.
    let mut gone: BTreeMap<WorkspaceId, (Vec<Entity>, bool)> = BTreeMap::new();

    for (orphan, orphan_entity, timeout, child) in &orphans {
        // Row 0 is the baseline row every space starts with, so re-parent it
        // like a populated strip rather than unexpectedly dropping workspace 1
        // across a display reconnect when empty-workspace reaping is off.
        if orphan.len() == 0 && orphan.virtual_index > 0 {
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_despawn();
            }
            info!("despawning empty orphan workspace {}", orphan.id());
            continue;
        }
        if child.is_some() {
            // Was reparented, remove timer.
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_remove::<Timeout>();
            }
            debug!(
                "layout strip {} was re-parented, removing timeout.",
                orphan.id()
            );
            continue;
        }

        // Find which display now owns this space ID.
        let target = present.iter().find_map(|(present_display, spaces)| {
            if spaces.iter().any(|&id| id == orphan.id()) {
                displays
                    .iter()
                    .find(|(d, _)| d.id() == present_display.id())
            } else {
                None
            }
        });
        let Some((target_display, target_entity)) = target else {
            let (rows, expired) = gone.entry(orphan.id()).or_default();
            rows.push(orphan_entity);
            *expired |= timeout.timer.is_finished();
            continue;
        };

        info!(
            "Re-parenting orphaned strip {} to display {}",
            orphan.id(),
            target_display.id(),
        );

        if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
            cmd.try_remove::<Timeout>().insert(ChildOf(target_entity));
            commands.queue(move |world: &mut World| {
                rescale_reparented(world, orphan_entity, target_entity);
                crate::ecs::display::refresh_reparented_strip(world, orphan_entity);
            });
            rehomed = true;
        }
    }

    if !gone.is_empty() {
        let gone: Vec<(WorkspaceId, Vec<Entity>, bool, HashSet<WinID>)> = gone
            .into_iter()
            .map(|(space, (rows, expired))| {
                let ids = rows
                    .iter()
                    .filter_map(|row| orphans.get(*row).ok())
                    .flat_map(|(strip, ..)| strip.all_windows())
                    .filter_map(|entity| windows.get(entity).ok().map(|window| window.id()))
                    .collect();
                (space, rows, expired, ids)
            })
            .collect();
        let fullscreen_ids: HashSet<WorkspaceId> = fullscreen.iter().map(LayoutStrip::id).collect();
        rehomed |= adopt_gone_spaces(
            gone,
            &present,
            &fullscreen_ids,
            &displays,
            &window_manager,
            &mut commands,
        );
    }
    if rehomed {
        commands.trigger(SendMessageTrigger(Event::DisplayChanged));
    }
}

/// A space gone for good: its display was unplugged, and macOS has put its
/// windows on a space of a display still here. Its workspaces follow them
/// there whole. Nothing is concluded from a scan still under way.
fn adopt_gone_spaces(
    gone: Vec<(WorkspaceId, Vec<Entity>, bool, HashSet<WinID>)>,
    present: &[(Display, Vec<WorkspaceId>)],
    fullscreen: &HashSet<WorkspaceId>,
    displays: &Populated<(&Display, Entity)>,
    window_manager: &WindowManager,
    commands: &mut Commands,
) -> bool {
    let settled = !present.is_empty() && present.iter().all(|(_, spaces)| !spaces.is_empty());
    if !settled || gone.is_empty() {
        return false;
    }
    let desktops = || {
        present.iter().flat_map(|(display, spaces)| {
            spaces
                .iter()
                .filter(|space| !fullscreen.contains(space))
                .map(|space| (display.id(), *space))
        })
    };
    let fallback = window_manager.active_display_id().ok().and_then(|active| {
        desktops()
            .find(|(display, _)| *display == active)
            .or_else(|| desktops().next())
    });
    let mut rehomed = false;
    for (space, rows, expired, ids) in gone {
        let landed = landing(window_manager, desktops(), &ids);
        let Some((display_id, to_space)) = landed.or(fallback.filter(|_| expired)) else {
            debug!("space {space} is gone; waiting for its windows to land");
            continue;
        };
        let Some((_, to_display)) = displays.iter().find(|(d, _)| d.id() == display_id) else {
            continue;
        };
        if landed.is_none() {
            warn!("space {space} is gone, and its windows are on no space: to the active display");
        }
        commands.queue(move |world: &mut World| {
            adopt_orphans(world, space, &rows, to_space, to_display);
        });
        rehomed = true;
    }
    rehomed
}

/// The desktop, of those given as (display, space), holding the most of `ids`.
fn landing(
    window_manager: &WindowManager,
    desktops: impl Iterator<Item = (u32, WorkspaceId)>,
    ids: &HashSet<WinID>,
) -> Option<(u32, WorkspaceId)> {
    if ids.is_empty() {
        return None;
    }
    desktops
        .filter_map(|(display, space)| {
            let count = window_manager
                .windows_in_workspace(space)
                .ok()?
                .into_iter()
                .filter(|id| ids.contains(id))
                .count();
            (count > 0).then_some((display, space, count))
        })
        .max_by_key(|(_, _, count)| *count)
        .map(|(display, space, _)| (display, space))
}

/// Moves the workspaces of `space`, gone with its display, whole to
/// `to_space` on `to_display`, where their windows are: after that space's
/// own, in order, parked, as [`move_workspace`] sends one to another display.
/// The one holding the focused window is shown; empty ones are not kept.
fn adopt_orphans(
    world: &mut World,
    space: WorkspaceId,
    rows: &[Entity],
    to_space: WorkspaceId,
    to_display: Entity,
) {
    let mut rows: Vec<_> = rows
        .iter()
        .filter_map(|&row| {
            let strip = world.get::<LayoutStrip>(row)?;
            (strip.id() == space && world.get::<ChildOf>(row).is_none()).then_some((
                row,
                strip.virtual_index,
                strip.len() == 0,
            ))
        })
        .collect();
    rows.sort_by_key(|(_, number, _)| *number);
    // A space with no window of its own, as a laptop's desktop is while a
    // monitor holds the work, takes the workspaces in its place: "1" is the
    // first of them, not an empty one before them.
    let own: Vec<_> = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
        )>()
        .iter(world)
        .filter(|(_, strip, ..)| strip.id() == to_space)
        .map(|(entity, strip, active, selected)| (entity, strip.len() == 0, active, selected))
        .collect();
    let blank = rows.iter().any(|(_, _, empty)| !empty)
        && !own.is_empty()
        && own.iter().all(|(_, empty, ..)| *empty);
    let mut replaced = (false, false);
    if blank {
        for (entity, _, active, selected) in own {
            replaced.0 |= active;
            replaced.1 |= selected;
            world.despawn(entity);
        }
    }
    let mut number = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == to_space)
        .map(|strip| strip.virtual_index + 1)
        .max()
        .unwrap_or_default();
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();

    let mut moved = Vec::new();
    let mut shown = None;
    let mut first = None;
    for (row, _, empty) in rows {
        if empty {
            world.despawn(row);
            continue;
        }
        world
            .entity_mut(row)
            .remove::<(Timeout, crate::ecs::display::OrphanedWindowWidths)>();
        let windows = rehome_row(world, row, to_space, to_display, number);
        if focused.is_some_and(|focused| windows.contains(&focused)) {
            shown = Some(row);
        }
        first.get_or_insert(row);
        moved.push(number + 1);
        number += 1;
    }
    if moved.is_empty() {
        info!("space {space} is gone, and none of its workspaces held a window");
    } else {
        info!(
            "space {space} is gone: its workspaces moved whole to space {to_space} on display {to_display}, as {moved:?}",
        );
    }
    let (was_active, was_selected) = replaced;
    if let Some(row) = shown.or(first.filter(|_| was_active)) {
        world.entity_mut(row).insert(ActiveWorkspaceMarker);
    } else if was_selected && let Some(row) = first {
        world
            .entity_mut(row)
            .remove::<PreviousStripPosition>()
            .insert(SelectedVirtualMarker);
        crate::ecs::display::refresh_reparented_strip(world, row);
    }
}

/// A workspace an orphan found its display again, not by `rehome_row`: its
/// windows take their share of the new display's width, as `rehome_row`'s do.
pub(crate) fn rescale_reparented(world: &mut World, row: Entity, to_display: Entity) {
    let _ = world
        .entity_mut(row)
        .take::<crate::ecs::display::OrphanedWindowWidths>();
    let Some(windows) = world
        .get::<LayoutStrip>(row)
        .filter(|strip| !strip.is_fullscreen())
        .map(LayoutStrip::all_windows)
    else {
        return;
    };
    convert_widths(world, &windows, to_display, "workspace found its display");
}

/// Resolves each display's active native `SkyLight` Space ID from ECS state
/// without making OS calls. Returns `(active_space_ids, all_displays_covered)`.
fn resolve_active_native_spaces(
    displays: &Query<&Display>,
    workspaces: &Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    census: Option<&crate::ecs::desktop::DesktopCensus>,
) -> (Vec<WorkspaceId>, bool) {
    let mut ids: Vec<WorkspaceId> = Vec::new();
    let mut covered = !displays.is_empty();
    for display in displays {
        if let Some(space_id) = census.and_then(|c| c.active_space(display.id())) {
            if !ids.contains(&space_id) {
                ids.push(space_id);
            }
        } else {
            covered = false;
        }
    }
    for (strip, active) in workspaces {
        if active && !ids.contains(&strip.id()) {
            ids.push(strip.id());
        }
    }
    if !covered && displays.iter().len() == 1 && !ids.is_empty() {
        covered = true;
    }
    (ids, covered)
}

/// Re-checks windows whose `Event::WindowDestroyed` arrived while the screen
/// was locked or displays were unsettled. Gated on [`Populated`] so it does not
/// even schedule when no deferred destroys are pending.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn verify_pending_destroys(
    mut pending_windows: Populated<(Entity, &Window, &mut PendingDestroyCheck)>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if window_manager.screen_locked_or_displays_unsettled() {
        return;
    }

    for (entity, window, mut pending) in &mut pending_windows {
        let window_id = window.id();
        if !window.is_alive() {
            debug!("Deferred destroy confirmed dead for window {window_id}; removing it.");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingDestroyCheck>();
            }
            commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility,
            }));
        } else if pending.consume_attempt() {
            debug!("Deferred destroy cleared for live window {window_id}.");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingDestroyCheck>();
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(crate) fn cleanup_unordered_windows(
    windows: Query<(Entity, &Window, Option<&Unmanaged>), Without<PendingDestroyCheck>>,
    workspaces: Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    displays: Query<&Display>,
    census: Option<Res<crate::ecs::desktop::DesktopCensus>>,
    bridge: Option<NonSend<crate::manager::spaces::DesktopBridge>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if window_manager.screen_locked() {
        return;
    }

    // Lazily resolve active native Space IDs from ECS (zero OS calls) and
    // display/space topology only if a window actually needs a liveness probe.
    // On macOS, `SLSWindowIsOrderedIn` returns false for live windows on
    // inactive native Spaces (other Desktops or inactive native fullscreen
    // Spaces); skipping those avoids display-space queries and synchronous
    // cross-process `is_alive()` AX IPC stalls on background apps.
    let mut active_spaces: Option<(Vec<WorkspaceId>, bool)> = None;
    let mut displays_unsettled: Option<bool> = None;

    for (entity, window, unmanaged) in &windows {
        let window_id = window.id();

        // Skip minimized/hidden windows and native-tabbed windows in the steady-state
        // sweep: macOS orders them out while alive, so probing `is_alive()` on a timer
        // would fan out AX IPC across live background windows. Any such window whose
        // destroy event was deferred while locked/unsettled is verified separately by
        // `verify_pending_destroys`.
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        if !window_manager.window_is_unordered(window_id) {
            continue;
        }

        let (known_active_spaces, all_displays_covered) = active_spaces.get_or_insert_with(|| {
            resolve_active_native_spaces(&displays, &workspaces, census.as_deref())
        });

        let eligible = if matches!(unmanaged, Some(Unmanaged::Floating)) {
            if *all_displays_covered
                && let Some(bridge) = bridge.as_deref()
                && let Ok(win_spaces) = bridge.spaces_for_window(window_id)
                && !win_spaces.is_empty()
            {
                win_spaces
                    .iter()
                    .any(|space| known_active_spaces.contains(&space.get()))
            } else {
                true
            }
        } else {
            workspaces.iter().any(|(strip, _)| {
                (!*all_displays_covered || known_active_spaces.contains(&strip.id()))
                    && strip.contains(entity)
                    && !strip.tabbed(entity)
            })
        };
        if eligible {
            if *displays_unsettled.get_or_insert_with(|| window_manager.displays_unsettled()) {
                return;
            }
            if !window.is_alive() {
                debug!("Window {window_id} is unordered; removing it.");
                commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                    window_id,
                    source: DestroySource::Accessibility,
                }));
            }
        }
    }
}

type ActiveScrollingStrips<'w, 's> =
    Query<'w, 's, (Entity, Has<Scrolling>), (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>;

/// Removes previous `ActiveWorkspaceMarker`s (and any active `Scrolling` on
/// them so cross-display focus never leaves two `Scrolling` strips behind)
/// when a new one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn cleanup_active_workspace_marker(
    trigger: On<Add<ActiveWorkspaceMarker>>,
    workspaces: ActiveScrollingStrips,
    mut commands: Commands,
) {
    debug!(
        "cleanup_active_workspace_marker: TRIGGERED for entity={:?}",
        trigger.entity
    );
    if let Ok(mut entity_commands) = commands.get_entity(trigger.entity) {
        entity_commands.try_insert(SelectedVirtualMarker);
    }
    for (entity, scrolling) in &workspaces {
        if entity != trigger.entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!(
                "cleanup_active_workspace_marker: Removing ActiveWorkspaceMarker from other={:?}",
                entity
            );
            if scrolling {
                entity_commands.try_remove::<(ActiveWorkspaceMarker, Scrolling)>();
            } else {
                entity_commands.try_remove::<ActiveWorkspaceMarker>();
            }
        }
    }
}

#[derive(SystemParam)]
struct FlashPopupContext<'w> {
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    census: Option<Res<'w, crate::ecs::desktop::DesktopCensus>>,
}

#[must_use]
pub(crate) fn format_activation_popup_label(
    virtual_index: u32,
    virtual_row_count: usize,
    display_space_count: usize,
    desktop_number: Option<u32>,
    is_fullscreen: bool,
) -> String {
    let v = virtual_index + 1;
    if display_space_count <= 1 {
        return v.to_string();
    }
    if is_fullscreen {
        return "Fullscreen".to_string();
    }
    if let Some(d) = desktop_number {
        if virtual_row_count > 1 {
            format!("{d} · {v}")
        } else {
            format!("Desktop {d}")
        }
    } else {
        v.to_string()
    }
}

fn flash_workspace_on_activation(
    active_display: Single<Entity, With<ActiveDisplayMarker>>,
    displays: Query<(Entity, &Display)>,
    strips: PopupStrips,
    ctx: FlashPopupContext,
    mut previous_by_display: Local<EntityHashMap<Entity>>,
    mut commands: Commands,
) {
    previous_by_display.retain(|display, _| displays.contains(*display));
    for (display_entity, display) in &displays {
        if previous_by_display.contains_key(&display_entity) {
            continue;
        }
        let Ok(space_id) = ctx.window_manager.active_display_space(display.id()) else {
            continue;
        };
        let selected = strips
            .iter()
            .filter(|(_, strip, parent, _, _, _)| {
                parent.parent() == display_entity && strip.id() == space_id
            })
            .min_by_key(|(_, strip, _, _, selected, _)| strip.priority_key(*selected));
        if let Some((strip_entity, _, _, _, _, _)) = selected {
            previous_by_display.insert(display_entity, strip_entity);
        }
    }

    let Some((entity, strip, display, _, _, restored)) =
        strips.iter().find(|(_, _, _, active, _, _)| *active)
    else {
        return;
    };
    if display.parent() != *active_display {
        // Focus can activate the destination strip before the OS notifies us
        // which display is active. Re-run when ActiveDisplayMarker moves so the
        // message is never rendered at the old display's coordinates.
        return;
    }

    // Compare only with the strip last active on this display. A focus move
    // between displays is not a workspace switch on either display.
    let switched = previous_by_display
        .insert(display.parent(), entity)
        .is_some_and(|old| old != entity);
    if restored {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<RestoredActivation>();
        }
        return;
    }
    if switched && ctx.config.workspace_popup_status() {
        let virtual_row_count = strips
            .iter()
            .filter(|(_, other, _, _, _, _)| other.id() == strip.id())
            .count();
        let display_id = displays.get(*active_display).ok().map(|(_, d)| d.id());
        let (display_space_count, desktop_number, is_fullscreen) = ctx
            .census
            .as_deref()
            .and_then(|census| display_id.and_then(|id| census.0.display(id)))
            .map_or((0, None, false), |disp| {
                let rec = disp.spaces.iter().find(|s| s.id.get() == strip.id());
                (
                    disp.spaces.len(),
                    rec.and_then(|s| s.desktop_number),
                    rec.is_some_and(|s| s.kind.is_fullscreen()),
                )
            });
        let label = format_activation_popup_label(
            strip.virtual_index,
            virtual_row_count,
            display_space_count,
            desktop_number,
            is_fullscreen,
        );
        commands.flash_message(label, 1.0);
    }
}

/// Removes previous `SelectedVirtualMarker`s on the same workspace when a new
/// one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn cleanup_selected_space_marker(
    trigger: On<Add<SelectedVirtualMarker>>,
    workspaces: Query<(Entity, &LayoutStrip), With<SelectedVirtualMarker>>,
    mut commands: Commands,
) {
    let Ok((_, strip)) = workspaces.get(trigger.entity) else {
        return;
    };
    let workspace_id = strip.id();

    // Remove the marker from other strips on the same workspace.
    for (entity, strip) in &workspaces {
        if entity != trigger.entity
            && strip.id() == workspace_id
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<SelectedVirtualMarker>();
        }
    }
}

#[derive(SystemParam)]
struct StripDisplays<'w, 's> {
    parents: Query<'w, 's, &'static ChildOf, With<LayoutStrip>>,
    displays: Query<'w, 's, (Entity, &'static Display, Option<&'static DockPosition>)>,
    active: Single<'w, 's, Entity, (With<ActiveDisplayMarker>, With<Display>)>,
}

impl StripDisplays<'_, '_> {
    fn for_strip(&self, strip: Entity) -> Option<(Entity, &Display, Option<&DockPosition>)> {
        self.parents
            .get(strip)
            .ok()
            .and_then(|parent| self.displays.get(parent.parent()).ok())
            .or_else(|| self.displays.get(*self.active).ok())
    }
}

#[allow(clippy::too_many_lines)]
fn handle_virtual_window_moves(
    moved_windows: Populated<(Entity, &VirtualMoveMarker), With<Window>>,
    mut workspaces: MovableStrips,
    windows: Windows,
    mut scrollings: Query<&mut Scrolling>,
    displays: StripDisplays,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some((workspace_id, source_entity)) = workspaces
        .iter()
        .find_map(|(entity, strip, _, _, active, _, _)| active.then_some((strip.id(), entity)))
    else {
        return;
    };

    // A new row goes on its workspace's display, which isn't always the one
    // with the focus.
    let Some((display_entity, display, dock)) = displays.for_strip(source_entity) else {
        return;
    };
    let viewport = display.actual_display_bounds(dock, &config);
    for (window_entity, move_marker) in &moved_windows {
        let group = workspaces
            .get(source_entity)
            .ok()
            .and_then(|(_, strip, ..)| strip.relocation_group(window_entity));
        let moving_entities = group
            .as_ref()
            .map_or_else(|| vec![window_entity], |group| group.members().to_vec());
        for moving_entity in &moving_entities {
            if let Ok(mut entity_commands) = commands.get_entity(*moving_entity) {
                entity_commands.try_remove::<VirtualMoveMarker>();
            }
        }

        let follow = matches!(move_marker.move_focus, MoveFocus::Follow);

        let target_idx = move_marker.target_virtual_index;
        let target = workspaces.iter().find_map(|(entity, strip, ..)| {
            (strip.id() == workspace_id && strip.virtual_index == target_idx).then_some(entity)
        });

        // Must be captured before strip.remove below.
        let source_neighbour = workspaces
            .get(source_entity)
            .ok()
            .and_then(|(_, strip, ..)| {
                strip
                    .left_neighbour(window_entity)
                    .or_else(|| strip.right_neighbour(window_entity))
            });
        // If source will be empty after the move, Stay becomes Follow
        // since there's nothing left to look at.
        let stay = !follow && source_neighbour.is_some();

        // With `insert_windows_mid_strip`, the window keeps its current on-screen
        // x. For an existing destination, work out the column slot nearest that x
        // and the scroll offset that lands it there; for a new strip the lone
        // window just sits at that x.
        let moved_left = config
            .insert_windows_mid_strip()
            .then(|| windows.moving_frame(window_entity).map(|frame| frame.min.x))
            .flatten();
        let mid_placement = moved_left.and_then(|moved_left| {
            let (_, strip, position, _, _, previous, _) = workspaces.get(target?).ok()?;
            let scroll_x = previous.map_or(position.0.x, |previous| previous.origin.x);
            Some(mid_strip_slot(strip, scroll_x, moved_left, &windows))
        });

        let target_entity = if let Some(entity) = target {
            entity
        } else {
            // Stay: spawn offscreen with PreviousStripPosition for later restoration.
            // Follow (or empty source): spawn visible, user is switching to it.
            let visible_origin = viewport.min;
            // mid-strip: keep the lone window at its current x.
            let shown = Origin::new(moved_left.unwrap_or(visible_origin.x), visible_origin.y);
            let parked = viewport.max - PARKED_STRIP_SLIVER;
            let origin = if stay { parked } else { shown };
            debug!(
                "Creating new virtual row {target_idx} on workspace {}",
                workspace_id
            );
            let mut new_strip = LayoutStrip::new(workspace_id, target_idx);
            new_strip.append_relocation_group(window_entity, group.as_ref());

            if stay {
                // show_active_workspace needs this to restore the strip
                // onscreen when the user later switches to this workspace.
                let parked = PreviousStripPosition {
                    origin: shown,
                    focus: Some(window_entity),
                };
                commands
                    .spawn_parked_strip(new_strip, origin, display_entity, parked)
                    .id()
            } else {
                commands
                    .spawn_layout_strip(new_strip, origin, display_entity, false)
                    .id()
            }
        };

        // Move the window before moving markers to avoid being detected as a moved window.
        let focused = windows.focused().map(|(_, focused)| focused);
        let return_focus = focused
            .filter(|f| !moving_entities.contains(f))
            .filter(|f| {
                workspaces
                    .get(source_entity)
                    .is_ok_and(|(_, strip, ..)| strip.contains(*f))
            })
            .or(source_neighbour);
        let mut source_saved_origin: Option<Origin> = None;

        for (
            entity,
            mut strip,
            mut position,
            mut reposition,
            active,
            previous,
            has_manual_offset,
        ) in &mut workspaces
        {
            if entity == target_entity {
                match mid_placement {
                    Some((slot, _)) => {
                        strip.insert_relocation_group_at(slot, window_entity, group.as_ref());
                    }
                    None => strip.append_relocation_group(window_entity, group.as_ref()),
                }
            } else {
                let compensate_focus = if stay {
                    (active && previous.is_none()).then_some(focused).flatten()
                } else if entity == source_entity {
                    return_focus
                } else {
                    None
                };
                let mut saved_origin = (entity == source_entity && !stay)
                    .then(|| reposition.as_deref().map_or(position.0, |r| r.0));
                for &moving_entity in &moving_entities {
                    if !strip.contains(moving_entity) {
                        continue;
                    }
                    if let Some(removed_width) = remove_left_column_width(
                        &mut strip,
                        moving_entity,
                        compensate_focus,
                        &windows,
                    ) {
                        if let Some(origin) = saved_origin.as_mut() {
                            let clamp_left = !config.auto_center() && !has_manual_offset;
                            origin.x = shift_origin_after_left_removal(
                                origin.x,
                                removed_width,
                                viewport.min.x,
                                clamp_left,
                            );
                        } else {
                            let mut scrolling = scrollings.get_mut(entity).ok();
                            compensate_left_removal(
                                removed_width,
                                &mut position,
                                reposition.as_deref_mut(),
                                scrolling.as_deref_mut(),
                                has_manual_offset,
                                viewport.min.x,
                                &config,
                            );
                        }
                    }
                }
                if let Some(origin) = saved_origin {
                    let adjusted = return_focus
                        .and_then(|focus| {
                            post_removal_strip_origin(
                                &strip,
                                focus,
                                origin,
                                viewport,
                                display.bounds(),
                                &windows,
                                &config,
                            )
                        })
                        .unwrap_or(viewport.min);
                    source_saved_origin = Some(adjusted);
                }
            }
        }

        // Preserve the source strip's adjusted scroll position for when the
        // user returns: the offset from before the move belonged to the moved
        // column and can otherwise strand `return_focus` off-screen.
        if !stay
            && let Some(origin) = source_saved_origin
            && let Ok(mut entity_commands) = commands.get_entity(source_entity)
        {
            entity_commands.try_insert(PreviousStripPosition {
                origin,
                focus: return_focus,
            });
        }

        // Scroll the destination so the inserted window keeps its exact x. Done
        // before the strip is shown so show_active_workspace snaps every window
        // to its final spot in one go (no horizontal slide). Resetting Scrolling
        // stops stale momentum from overriding the offset on reactivation.
        if let Some((_, desired_scroll)) = mid_placement {
            if let Ok((_, _, _, _, _, Some(mut previous), _)) = workspaces.get_mut(target_entity) {
                previous.origin.x = desired_scroll;
            }
            if let Ok(mut scroll) = scrollings.get_mut(target_entity) {
                scroll.position = f64::from(desired_scroll);
                scroll.velocity = 0.0;
            }
        }

        // Insert new markers. ActiveWorkspaceMarker switches the view.
        if let Ok(mut entity_commands) = commands.get_entity(target_entity)
            && !stay
        {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }

        if stay && let Some(neighbour) = source_neighbour {
            // Only hand off focus if the moved window/group actually held it;
            // shifting an unfocused column away must leave the focused window alone.
            if focused.is_none_or(|focused| moving_entities.contains(&focused)) {
                commands.focus_entity(neighbour, false);
            }

            // Force position change on the hidden strip, so it hides the moved window.
            if let Ok(mut position) = workspaces.get_mut(target_entity).map(|(_, _, pos, ..)| pos) {
                position.set_changed();
            }
        } else {
            let previous_position = workspaces
                .get_mut(target_entity)
                .ok()
                .and_then(|(_, _, _, _, _, previous_pos, _)| previous_pos);
            if let Some(mut previous) = previous_position {
                previous.focus = Some(window_entity);
            }
            commands.reshuffle_around(window_entity);

            if mid_placement.is_none()
                && let Ok(mut entity_commands) = commands.get_entity(window_entity)
            {
                entity_commands.try_remove::<FocusedMarker>();
                commands.focus_entity(window_entity, false);
            }
        }
        debug!(
            "Moved window {} to virtual workspace {}",
            window_entity, target_idx
        );
    }
}

/// Recomputes a source strip's saved origin for `focus` right after removing
/// a moved column, matching `reshuffle_layout_strip` so returning to the
/// workspace (or opening the overview) never leaves `focus` scrolled off-screen.
fn post_removal_strip_origin(
    strip: &LayoutStrip,
    focus: Entity,
    current_origin: Origin,
    viewport: IRect,
    raw_display_bounds: IRect,
    windows: &Windows,
    config: &Config,
) -> Option<Origin> {
    let get_frame = |entity| windows.moving_frame(entity);
    let mut focus_layout_x = None;
    let mut total_strip_width = 0;
    for (column, left_edge) in strip.column_positions(&get_frame) {
        let width = column.width(&get_frame).unwrap_or(0);
        if column.position_of(focus).is_some() {
            focus_layout_x = Some(left_edge);
        }
        total_strip_width = left_edge + width;
    }
    let layout = Origin::new(focus_layout_x?, 0);
    let size = windows.moving_frame(focus)?.size();
    let center_x = config.auto_center().then(|| raw_display_bounds.center().x);
    let edge_clamp_width =
        (!config.auto_center() && !config.continuous_swipe() && total_strip_width > 0)
            .then_some(total_strip_width);
    Some(strip_origin_for_window(
        layout,
        size,
        current_origin,
        viewport,
        center_x,
        edge_clamp_width,
    ))
}

/// Picks where in `strip` a window currently at on-screen x `moved_left` should
/// be inserted so it keeps that position. Inserting at column `i` lands the
/// window at that column's left edge, so we choose the column boundary nearest
/// `moved_left`, then return the scroll offset that makes that slot sit exactly
/// at `moved_left`. `scroll_x` is the strip's (intended) scroll offset.
///
/// Returns `(insert_index, desired_scroll)`.
fn mid_strip_slot(
    strip: &LayoutStrip,
    scroll_x: i32,
    moved_left: i32,
    windows: &Windows,
) -> (usize, i32) {
    let columns: Vec<(i32, i32)> = strip
        .all_columns()
        .into_iter()
        .filter_map(|column| {
            let layout_x = windows.layout_position(column)?.0.x;
            let width = windows
                .moving_frame(column)
                .map_or(0, |frame| frame.width());
            Some((layout_x, width))
        })
        .collect();

    let mut index = columns.len();
    let mut chosen_layout_x = columns
        .last()
        .map_or(0, |(layout_x, width)| layout_x + width);
    let mut best = (chosen_layout_x + scroll_x - moved_left).abs();
    for (i, (layout_x, _)) in columns.iter().enumerate() {
        let dist = (layout_x + scroll_x - moved_left).abs();
        if dist < best {
            best = dist;
            index = i;
            chosen_layout_x = *layout_x;
        }
    }
    (index, moved_left - chosen_layout_x)
}

/// Handles the keybinding for switching between virtual workspaces. Moving South
/// creates a new workspace if the current one is populated and auto-create is on.
#[allow(clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all)]
fn switch_virtual_workspace_bind(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::Virtual(_)
                | Operation::VirtualNumber(_)
                | Operation::VirtualAdd
                | Operation::FocusOrVirtual(_)
        )
    })
    .next() else {
        return;
    };

    // `FocusOrVirtual` is a distinct command from `Operation::Virtual` on
    // purpose: `window_virtual_north/south` must keep meaning exactly
    // "switch the virtual workspace", unconditionally, for anyone who binds
    // it that way — this new command is for callers who explicitly want
    // "focus a stack neighbor above/below first, and only switch workspace
    // once there's nothing left to focus", the same within-column traversal
    // `window_focus_north/south` uses. Only North/South are meaningful here
    // (there's no "focus" reading of East/West/First/Last/Nth to pair with
    // a workspace switch); anything else is a no-op. Once the focus check
    // doesn't apply, this reduces to a plain `Operation::Virtual(direction)`
    // and falls through to the exact same switching logic below.
    let synthesized_virtual;
    let operation = match operation {
        Operation::FocusOrVirtual(direction @ (Direction::North | Direction::South)) => {
            if let Some((_, focused_entity)) = windows.focused()
                && let Some(target) = get_window_in_direction(
                    direction,
                    focused_entity,
                    active_display.active_strip(),
                )
            {
                commands.focus_entity(target, true);
                commands.reshuffle_around(target);
                return;
            }
            synthesized_virtual = Operation::Virtual(direction.clone());
            &synthesized_virtual
        }
        Operation::FocusOrVirtual(_) => return,
        operation => operation,
    };

    let workspace_id = active_display.active_strip().id();
    let mut rows = workspaces
        .iter()
        .filter(|(_, strip, _)| strip.id() == workspace_id)
        .collect::<Vec<_>>();

    if rows.is_empty() {
        return;
    }
    rows.sort_by_key(|(_, strip, _)| strip.virtual_index);

    let current_index = rows.iter().position(|(_, _, active)| *active).unwrap_or(0);
    let visible_origin = active_display.actual_bounds(&config).min;
    let next_index = match operation {
        Operation::Virtual(Direction::South | Direction::East) => {
            if current_index + 1 < rows.len() {
                current_index + 1
            } else if active_display.active_strip().len() != 0
                && config.create_workspace_automatically()
            {
                let target_index = rows[current_index].1.virtual_index + 1;
                commands.spawn_layout_strip(
                    LayoutStrip::new(workspace_id, target_index),
                    visible_origin,
                    active_display.entity(),
                    true,
                );
                return;
            } else {
                current_index
            }
        }
        Operation::Virtual(Direction::North | Direction::West) => current_index.saturating_sub(1),
        Operation::Virtual(Direction::First) => 0,
        Operation::Virtual(Direction::Last) => rows.len().saturating_sub(1),
        Operation::VirtualNumber(target_virtual_index) => {
            let Some(index) = rows
                .iter()
                .position(|(_, strip, _)| strip.virtual_index == *target_virtual_index)
            else {
                // Renumbered, only the next number is made; one past it does
                // nothing, as ⌃N does for a Desktop there isn't.
                let next = rows
                    .last()
                    .map_or(0, |(_, strip, _)| strip.virtual_index + 1);
                if config.renumber_workspaces() && *target_virtual_index != next {
                    debug!("no workspace {} to switch to", target_virtual_index + 1);
                    return;
                }
                commands.spawn_layout_strip(
                    LayoutStrip::new(workspace_id, *target_virtual_index),
                    visible_origin,
                    active_display.entity(),
                    true,
                );

                return;
            };
            index
        }
        Operation::VirtualAdd => {
            let next_virtual_index = rows
                .iter()
                .map(|(_, strip, _)| strip.virtual_index)
                .max()
                .unwrap_or(0)
                + 1;

            commands.spawn_layout_strip(
                LayoutStrip::new(workspace_id, next_virtual_index),
                visible_origin,
                active_display.entity(),
                true,
            );

            return;
        }
        _ => return,
    };

    if next_index == current_index {
        return;
    }

    let new_entity = rows[next_index].0;
    if let Ok(mut entity_commands) = commands.get_entity(new_entity) {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
    debug!(
        "Switched virtual workspace on display {} from {} to {}",
        active_display.id(),
        rows[current_index].1.virtual_index,
        rows[next_index].1.virtual_index
    );
}

/// Handles the keybinding to move windows between virtual workspaces.
/// Missing destinations are created by `handle_virtual_window_moves`. South at
/// the last row only proceeds when `create_workspace_automatically` is on;
/// numbered targets always may create, row 0 included.
#[instrument(level = Level::DEBUG, skip_all)]
fn move_virtual_workspace_bind(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::VirtualMove(_, _) | Operation::VirtualMoveNumber(_, _)
        )
    })
    .next() else {
        return;
    };

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };

    let mut rows = workspaces
        .iter()
        .filter(|(_, strip, _)| strip.id() == active_display.active_strip().id())
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, strip, _)| strip.virtual_index);

    let current_virtual_index = active_display.active_strip().virtual_index;
    let current_index = rows.iter().position(|(_, _, active)| *active).unwrap_or(0);

    let (target_virtual_index, move_focus) = match operation {
        Operation::VirtualMove(Direction::South | Direction::East, move_focus)
            if active_display.active_strip().len() > 1 =>
        {
            if config.create_workspace_automatically() && current_index + 1 < rows.len() {
                (rows[current_index + 1].1.virtual_index, *move_focus)
            } else {
                (current_virtual_index + 1, *move_focus)
            }
        }
        Operation::VirtualMove(Direction::North | Direction::West, move_focus) => {
            let Some(prev_index) = current_index.checked_sub(1) else {
                return;
            };
            (rows[prev_index].1.virtual_index, *move_focus)
        }
        Operation::VirtualMove(Direction::First, move_focus) => {
            let first_virtual_index = rows.first().map_or(0, |(_, strip, _)| strip.virtual_index);
            if current_virtual_index == first_virtual_index {
                return;
            }
            (first_virtual_index, *move_focus)
        }
        Operation::VirtualMove(Direction::Last, move_focus) => {
            let last_virtual_index = rows.last().map_or(0, |(_, strip, _)| strip.virtual_index);
            if current_virtual_index == last_virtual_index {
                return;
            }
            (last_virtual_index, *move_focus)
        }
        Operation::VirtualMoveNumber(target_virtual_index, move_focus) => {
            if *target_virtual_index == current_virtual_index {
                return;
            }
            // Renumbered, an existing workspace or the next one; one past it
            // does nothing.
            let next = rows
                .last()
                .map_or(0, |(_, strip, _)| strip.virtual_index + 1);
            if config.renumber_workspaces() && *target_virtual_index > next {
                debug!("no workspace {} to move to", target_virtual_index + 1);
                return;
            }
            (*target_virtual_index, *move_focus)
        }
        _ => return,
    };

    if let Ok(mut entity_commands) = commands.get_entity(focused_entity) {
        entity_commands.try_insert(VirtualMoveMarker {
            target_virtual_index,
            move_focus,
        });
    }

    debug!("Moving {focused_entity} to new virtual space {target_virtual_index}");
}

/// The column of `strip` whose window sits nearest the display's horizontal
/// centre. Stands in for the focus a strip never had when it is parked, so
/// that returning to it lands on whatever the user was looking at.
fn column_closest_to_center(
    strip: &LayoutStrip,
    display: &Display,
    windows: &Windows,
) -> Option<Entity> {
    let display_center = display.bounds().center().x;
    strip
        .all_columns()
        .into_iter()
        .filter_map(|candidate| {
            let center = windows.moving_frame(candidate)?.center().x;
            Some((candidate, (center - display_center).abs()))
        })
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate)
}

fn record_user_workspace_activation(
    activated: UserActivatedStrips,
    strips: Query<(Entity, &LayoutStrip)>,
    mut session: ResMut<super::restore::SessionRestore>,
) {
    for (entity, strip) in &activated {
        let workspace_id = strip.id();
        if strips
            .iter()
            .any(|(other, other_strip)| other != entity && other_strip.id() == workspace_id)
        {
            session.mark_workspace_activated(workspace_id);
        }
    }
}

fn park_inactive_strips(
    activated: Entity,
    workspace_id: WorkspaceId,
    windows: &Windows,
    workspaces: &mut RestorableStrips,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    motion: SwitchMotion,
    commands: &mut Commands,
) {
    let current_focus = windows.focused();
    let current_workspace = workspaces
        .iter_mut()
        .filter(|(entity, _, strip, _, _, _)| strip.id() == workspace_id && *entity != activated);

    for (entity, mut position, strip, child, previous, moving) in current_workspace {
        let Ok((active_display, _)) = displays.get(child.parent()) else {
            continue;
        };
        if previous.is_none() {
            let mut focus =
                current_focus.and_then(|(_, entity)| strip.contains(entity).then_some(entity));
            if focus.is_none() {
                focus = column_closest_to_center(strip, active_display, windows);
                debug!("No previous focus, taking centered one {focus:?}.");
            }

            let origin = match &moving {
                Some(RepositionMarker(destination)) => *destination,
                None => position.0,
            };
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PreviousStripPosition { origin, focus });
            }
        }

        let bounds = active_display.bounds();

        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<Scrolling>()
                .try_remove::<RepositionMarker>()
                .try_remove::<ManualStripOffset>();
        }

        match motion {
            SwitchMotion::Animate => {
                commands.reposition_entity(entity, bounds.max - PARKED_STRIP_SLIVER);
            }
            SwitchMotion::Instant { park_guard } => {
                position.0 = bounds.max - PARKED_STRIP_SLIVER;
                if park_guard {
                    // Its windows park at once too, rather than sliding down
                    // under the workspace that was just shown.
                    spawn_snap_strip_guard(entity, commands);
                }
            }
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn show_active_workspace(
    activated: Single<(Entity, Has<SnapActivation>), Added<ActiveWorkspaceMarker>>,
    windows: Windows,
    mut workspaces: RestorableStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    focus_markers: Query<Ref<FocusedMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let (activated, snap) = *activated;
    if snap && let Ok(mut entity_commands) = commands.get_entity(activated) {
        entity_commands.try_remove::<SnapActivation>();
    }
    // A snapping switch shows the workspace at once: its caller has shown
    // the motion already.
    let animate = config.virtual_workspace_animations() && !snap;
    let motion = if animate {
        SwitchMotion::Animate
    } else {
        SwitchMotion::Instant { park_guard: snap }
    };

    let Some(workspace_id) = workspaces
        .iter()
        .find_map(|(entity, _, strip, _, _, _)| (entity == activated).then_some(strip.id()))
    else {
        return;
    };

    // Hide other strips on the current workspace.
    park_inactive_strips(
        activated,
        workspace_id,
        &windows,
        &mut workspaces,
        &displays,
        motion,
        &mut commands,
    );

    let Ok((_, mut position, strip, child, previous_position, _)) = workspaces.get_mut(activated)
    else {
        return;
    };
    debug!("showing virtual workspace {} ({activated})", strip.id());

    // If no previous strip position exists, then the workspace was not hidden.
    if let Some(PreviousStripPosition { origin, focus }) = previous_position {
        if let Ok(mut entity_commands) = commands.get_entity(activated) {
            entity_commands.try_remove::<PreviousStripPosition>();
        }
        for window_entity in strip.window_iter() {
            if let Ok(mut entity_commands) = commands.get_entity(window_entity) {
                entity_commands.try_remove::<ReparkSuppressed>();
            }
        }

        // A window of this strip already holding focus is what activated it in
        // the first place - a Cmd-Tab straight into one of its windows. The
        // remembered focus is a fallback for a plain workspace switch, so it
        // must not pull focus away from that window.
        let focused = windows
            .focused()
            .map(|(_, entity)| entity)
            .filter(|entity| strip.contains(*entity));

        // Only a focus that arrived with this activation gets the strip moved
        // for it. A window that held focus all along - switching back from an
        // empty workspace, say - keeps the offset the user left behind, even
        // if they had scrolled it out of sight.
        let arriving_focus = focused.filter(|entity| {
            focus_markers
                .get(*entity)
                .is_ok_and(|marker| marker.is_added())
        });

        // The saved origin describes where the strip sat when it was parked,
        // which says nothing about the window that just took focus: it can
        // easily land mostly off-screen. Scroll the strip the minimum amount
        // needed to expose it, the same correction `ensure_visible_in_strip`
        // makes - it cannot do it here, because it skips a strip on the frame
        // its `ActiveWorkspaceMarker` is added.
        let origin = arriving_focus
            .and_then(|focus_entity| {
                let layout = windows.layout_position(focus_entity)?.0;
                let size = windows.size(focus_entity)?;
                let (display, dock) = displays.get(child.parent()).ok()?;
                let viewport = display.actual_display_bounds(dock, &config);
                Some(origin_exposing(layout, size, *origin, viewport))
            })
            .unwrap_or(*origin);

        if animate {
            commands.reposition_entity(activated, origin);
        } else {
            position.0 = origin;
            // The strip's own offset is fixed instantly, but member windows
            // (a lower stack member especially) can still need a correction
            // on a following tick that the ordinary offscreen/parking
            // heuristic in `position_layout_windows` won't recognize as
            // restore-driven — see `SnapStripMarker`.
            spawn_snap_strip_guard(activated, &mut commands);
        }

        if let Some(focus_entity) = focused {
            // The layout of a strip that has just been unparked can still
            // settle over the next frames (widths recomputed, windows the
            // workspace picked up while it was hidden). Re-check the arriving
            // window then: `ensure_visible_in_strip` only scrolls if the slot
            // it ends up in really falls off an edge. That correction fires a
            // tick after this one (its own `is_added` guard skips the
            // activation tick), so it must snap rather than animate when
            // `virtual_workspace_animations` is off — otherwise the strip
            // (and everything in it) visibly slides on top of the restore
            // this function just did instantly.
            if let Some(arriving) = arriving_focus {
                commands.ensure_visible_snap(arriving, !animate);
            }
            commands.trigger(RaiseWindow {
                entity: focus_entity,
                with_strip: true,
            });
            return;
        }

        // Focus on the previous window
        if let Some(focus) = *focus
            && strip.contains(focus)
        {
            let focus = strip.active_tab(focus).unwrap_or(focus);
            spawn_restore_focus_guard(focus, &mut commands);

            commands.focus_entity(focus, false);
            commands.trigger(RaiseWindow {
                entity: focus,
                with_strip: true,
            });
        }
    }
}

/// Resolves duplicate `virtual_index` values by reassigning each
/// duplicate to the lowest unused index on its workspace. Triggered by
/// `Added<LayoutStrip>` — the only event that can introduce a duplicate
/// (despawning a strip can leave a gap but never collides). Runs
/// independently of `reap_empty_workspaces` because without it, duplicate
/// indices silently break navigation: `switch_virtual_workspace_bind`
/// sorts rows by `virtual_index`, so two rows both at 0 mean South moves
/// between them while the OSD stays at "1" and North no-ops at the bottom
/// of the saturating sub.
///
/// Sources of duplicate creation we have to defend against:
/// - `LayoutStrip::fullscreen` pins `virtual_index` to 0 unconditionally.
/// - Restoration trusts whatever the saved state contained.
/// - Races in `handle_virtual_window_moves` between checking the target
///   and spawning a new strip for it.
///
/// Gaps in the index sequence are preserved — only duplicates get
/// renumbered. Single-strip configurations at non-zero indices stay
/// where they are.
fn renumber_virtual_indexes(mut set: RenumberStrips) {
    let affected: HashSet<WorkspaceId> = set.p0().iter().map(LayoutStrip::id).collect();
    if affected.is_empty() {
        return;
    }

    let mut strips = set.p1();
    for workspace_id in affected {
        let mut rows = strips
            .iter_mut()
            .filter(|(_, strip)| strip.id() == workspace_id)
            .collect::<Vec<_>>();
        rows.sort_by_key(|(_, strip)| strip.virtual_index);

        let mut taken: HashSet<u32> = HashSet::new();
        let mut dups: Vec<usize> = Vec::new();
        for (i, (_, strip)) in rows.iter().enumerate() {
            if !taken.insert(strip.virtual_index) {
                dups.push(i);
            }
        }
        if dups.is_empty() {
            continue;
        }

        // Reassign each dup to the lowest free index, growing `taken` as
        // we go so the next dup doesn't pick the same slot.
        for i in dups {
            let mut probe = 0u32;
            while !taken.insert(probe) {
                probe += 1;
            }
            rows[i].1.virtual_index = probe;
        }
    }
}

/// Removes a workspace as its last window leaves it, while another is shown:
/// otherwise it lingers, empty, until the active workspace next changes, and
/// next/previous step into it. Only one that has had windows goes: one made
/// empty (`default_workspaces`, a restore's place, a switch to a new number)
/// is somewhere to go, and stays until it's left, as `reap_empty_virtual_workspaces`
/// has it. Never one a display shows, and never the last strip on its space.
fn reap_emptied_virtual_workspaces(
    drag: Res<WindowDrag>,
    changed_strips: ChangedStrips,
    all_strips: Query<(Entity, &LayoutStrip)>,
    mut lengths: Local<EntityHashMap<usize>>,
    mut commands: Commands,
) {
    lengths.retain(|&entity, _| all_strips.contains(entity));
    let mut despawned = HashSet::new();
    for (entity, strip, active, selected) in &changed_strips {
        if drag.keeps_strip(entity) {
            continue;
        }
        let len = strip.len();
        let had = lengths.get(&entity).copied().unwrap_or(0);
        let has_sibling = || {
            all_strips.iter().any(|(other, other_strip)| {
                other != entity && !despawned.contains(&other) && other_strip.id() == strip.id()
            })
        };
        if had > 0
            && len == 0
            && !active
            && !selected
            && has_sibling()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!(
                "reaping virtual workspace {} of space {}, emptied",
                strip.virtual_index,
                strip.id()
            );
            lengths.remove(&entity);
            despawned.insert(entity);
            entity_commands.try_despawn();
            continue;
        }
        lengths.insert(entity, len);
    }
}

fn reap_empty_virtual_workspaces(
    drag: Res<WindowDrag>,
    changed: Single<Entity, Added<ActiveWorkspaceMarker>>,
    strips: Populated<(Entity, &LayoutStrip)>,
    mut commands: Commands,
) {
    let changed_entity = *changed;
    let Some(workspace_id) = strips.get(changed_entity).ok().map(|(_, strip)| strip.id()) else {
        return;
    };
    debug!("cleaning up virtual workspaces on space {workspace_id}");
    let mut rows = strips
        .iter()
        .filter(|(_, strip)| strip.id() == workspace_id)
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, strip)| strip.virtual_index);

    if rows.is_empty() {
        return;
    }

    // Do not reap the strip that just became active. Switching/creating onto an
    // empty virtual workspace is intentional (e.g. South auto-create); only
    // empty rows left behind should be removed.
    for (entity, strip) in rows {
        if entity != changed_entity
            && !drag.keeps_strip(entity)
            && strip.len() == 0
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_despawn();
        }
    }
}

struct WorkspaceRow {
    entity: Entity,
    space: WorkspaceId,
    number: u32,
    display: Option<Entity>,
    active: bool,
    shown: bool,
    fullscreen: bool,
}

fn collect_workspace_rows(world: &mut World) -> Vec<WorkspaceRow> {
    world
        .query::<(
            Entity,
            &LayoutStrip,
            Option<&ChildOf>,
            Has<ActiveWorkspaceMarker>,
            Has<PreviousStripPosition>,
        )>()
        .iter(world)
        .map(|(entity, strip, child, active, parked)| WorkspaceRow {
            entity,
            space: strip.id(),
            number: strip.virtual_index,
            display: child.map(ChildOf::parent),
            active,
            shown: !parked,
            fullscreen: strip.is_fullscreen(),
        })
        .collect()
}

/// Applies all renumberings at once, since one workspace's new number may be
/// another's old one.
fn renumber_world_space(
    world: &mut World,
    rows: &[WorkspaceRow],
    space: WorkspaceId,
    changes: &[(u32, u32)],
) {
    let renumbered: Vec<(Entity, u32)> = changes
        .iter()
        .filter_map(|(old, new)| {
            rows.iter()
                .find(|row| row.space == space && row.number == *old)
                .map(|row| (row.entity, *new))
        })
        .collect();
    for (entity, number) in renumbered {
        if let Some(mut strip) = world.get_mut::<LayoutStrip>(entity) {
            strip.virtual_index = number;
        }
    }
}

fn pick_neighbour(
    rows: &[WorkspaceRow],
    space: WorkspaceId,
    moved: Entity,
    from: u32,
) -> Option<Entity> {
    let others = || {
        rows.iter()
            .filter(|row| row.space == space && row.entity != moved)
    };
    others()
        .filter(|row| row.number < from)
        .max_by_key(|row| row.number)
        .or_else(|| {
            others()
                .filter(|row| row.number > from)
                .min_by_key(|row| row.number)
        })
        .map(|row| row.entity)
}

/// Moves virtual workspace `from` of `space`, windows, stacks and widths and
/// all, to number `to` of `to_space`, both counted from zero, renumbering as
/// [`workspace_move`] says: `LayoutOp::MoveWorkspace`.
///
/// To another space, on another display, it arrives parked, as its display's
/// other workspaces are, its windows sized to the new display's width. If it
/// was the one shown on its old display, that display shows the workspace
/// before it instead, else the one after, else a new empty one; and if it
/// was the active one, so is that.
pub(crate) fn move_workspace(
    world: &mut World,
    space: WorkspaceId,
    from: u32,
    to_space: WorkspaceId,
    to: u32,
) {
    let rows = collect_workspace_rows(world);
    let numbers = |space: WorkspaceId| -> Vec<u32> {
        rows.iter()
            .filter(|row| row.space == space)
            .map(|row| row.number)
            .collect()
    };
    let Some(moving) = rows
        .iter()
        .find(|row| row.space == space && row.number == from)
    else {
        debug!("not moving workspace {from} of space {space}: it's gone");
        return;
    };
    if moving.fullscreen
        || rows
            .iter()
            .any(|row| row.space == to_space && row.fullscreen)
    {
        debug!("not moving workspace {from} of space {space}: fullscreen strip");
        return;
    }
    let (Some(from_display), Some(to_display)) = (
        moving.display,
        rows.iter()
            .find(|row| row.space == to_space)
            .and_then(|row| row.display),
    ) else {
        debug!("not moving workspace {from} of space {space}: no display for space {to_space}");
        return;
    };
    if to_space != space {
        if from_display == to_display {
            debug!(
                "not moving workspace {from} of space {space}: cannot change native Spaces on the same display"
            );
            return;
        }
        let shown = |display_entity: Entity, expected: WorkspaceId| {
            let Some(display) = world.get::<Display>(display_entity) else {
                return false;
            };
            world
                .resource::<WindowManager>()
                .active_display_space(display.id())
                .is_ok_and(|active| active == expected)
        };
        if !shown(from_display, space) || !shown(to_display, to_space) {
            debug!(
                "not moving workspace {from} of space {space} to {to_space}: native Space is not shown"
            );
            return;
        }
    }
    let target = (to_space != space).then(|| numbers(to_space));
    let Some(plan) = workspace_move(&numbers(space), from, target.as_deref(), to) else {
        debug!("not moving workspace {from} of space {space} to {to}: nowhere to go");
        return;
    };
    debug!("moving workspace {from} of space {space} to {to} of space {to_space}: {plan:?}");

    if target.is_none() {
        renumber_world_space(world, &rows, space, &plan.source);
        return;
    }
    renumber_world_space(world, &rows, to_space, &plan.target);

    let (moved, was_active, was_shown) = (moving.entity, moving.active, moving.shown);
    let windows = rehome_row(world, moved, to_space, to_display, plan.moved);
    ColumnInTransit::spawn(windows, &mut world.commands());

    let neighbour = was_shown
        .then(|| pick_neighbour(&rows, space, moved, from))
        .flatten();
    if plan.refill_first {
        let shown = was_shown && neighbour.is_none();
        spawn_first_workspace(world, space, from_display, shown.then_some(was_active));
    }
    let Some(neighbour) = neighbour else {
        return;
    };
    if was_active {
        // Shown, and focused, by `show_active_workspace`.
        world.entity_mut(neighbour).insert(ActiveWorkspaceMarker);
    } else {
        world
            .entity_mut(neighbour)
            .remove::<PreviousStripPosition>()
            .insert(SelectedVirtualMarker);
        crate::ecs::display::refresh_reparented_strip(world, neighbour);
    }
}

/// Shows workspace `index` of space `space` on the display its workspaces
/// are on, as `virtualnum` shows one of the active space's: made there if the
/// space has none by that number, and left as it is if it's the one shown.
/// Otherwise it becomes the active workspace. With `renumber_workspaces`, a
/// number past the next does nothing.
pub(crate) fn view_workspace(world: &mut World, space: WorkspaceId, index: u32, snap: bool) {
    let rows: Vec<(Entity, u32, bool, Option<Entity>, bool)> = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
            Option<&ChildOf>,
        )>()
        .iter(world)
        .filter(|(_, strip, _, _, _)| strip.id() == space)
        .map(|(entity, strip, active, selected, parent)| {
            (
                entity,
                strip.virtual_index,
                active || selected,
                parent.map(ChildOf::parent),
                strip.is_fullscreen(),
            )
        })
        .collect();
    if rows.iter().any(|row| row.4) {
        debug!("view: space {space} is fullscreen");
        return;
    }
    let Some(display) = rows
        .iter()
        .find(|row| row.2)
        .or(rows.first())
        .and_then(|row| row.3)
    else {
        debug!("view: space {space} has no workspace on a display");
        return;
    };
    let next = rows.iter().map(|row| row.1 + 1).max().unwrap_or(0);
    if world.resource::<Config>().renumber_workspaces() && index > next {
        debug!("view: space {space} has no workspace {}", index + 1);
        return;
    }
    match rows.iter().find(|row| row.1 == index) {
        Some(&(_, _, true, _, _)) => return,
        Some(&(entity, ..)) => {
            let mut row = world.entity_mut(entity);
            row.insert(ActiveWorkspaceMarker);
            if snap {
                row.insert(SnapActivation);
            }
        }
        None => {
            let Some(origin) = world.get::<Display>(display).map(|d| {
                d.actual_display_bounds(
                    world.get::<DockPosition>(display),
                    world.resource::<Config>(),
                )
                .min
            }) else {
                return;
            };
            let mut cmds = world.commands();
            let mut spawned =
                cmds.spawn_layout_strip(LayoutStrip::new(space, index), origin, display, true);
            if snap {
                spawned.insert(SnapActivation);
            }
        }
    }
    if world.resource::<Config>().workspace_popup_status() {
        world
            .commands()
            .flash_message(format!("{}", index + 1), 1.0);
    }
    world.flush();
}

/// Re-parents workspace `row` to number `number` of `to_space`, on
/// `to_display`: what a workspace's move to another display does to the
/// workspace itself, whole.
///
/// It arrives parked, as its display's other workspaces are, its windows
/// taking their share of the new display's width. Returns its windows, for a
/// [`ColumnInTransit`] guard.
pub(crate) fn rehome_row(
    world: &mut World,
    row: Entity,
    to_space: WorkspaceId,
    to_display: Entity,
    number: u32,
) -> Vec<Entity> {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    let mut entity = world.entity_mut(row);
    let crossing = entity
        .get::<ChildOf>()
        .is_none_or(|parent| parent.parent() != to_display);
    entity.remove::<(
        ActiveWorkspaceMarker,
        SelectedVirtualMarker,
        RepositionMarker,
        Scrolling,
        ManualStripOffset,
    )>();
    entity.insert(ChildOf(to_display));
    let windows = entity
        .get_mut::<LayoutStrip>()
        .map(|mut strip| {
            strip.set_id(to_space);
            strip.virtual_index = number;
            strip.all_windows()
        })
        .unwrap_or_default();
    if !entity.contains::<PreviousStripPosition>() {
        // Parked, to show from the new display's edge with the window it
        // had focused: the refresh below sets the origin.
        entity.insert(PreviousStripPosition {
            origin: Origin::default(),
            focus: focused.filter(|focused| windows.contains(focused)),
        });
    }
    if crossing {
        convert_widths(world, &windows, to_display, "workspace moved");
    }
    crate::ecs::display::refresh_reparented_strip(world, row);
    // Parked, it isn't to scroll into view for its focused window.
    for &window in &windows {
        world.entity_mut(window).remove::<EnsureVisibleMarker>();
    }
    windows
}

/// Spawns an empty workspace 0 on `space` in place of one moved away: shown,
/// and active if `shown` says so, else parked.
fn spawn_first_workspace(
    world: &mut World,
    space: WorkspaceId,
    display: Entity,
    shown: Option<bool>,
) {
    let Some(bounds) = world.get::<Display>(display).map(Display::bounds) else {
        return;
    };
    let origin = if shown.is_some() {
        bounds.min
    } else {
        bounds.max - PARKED_STRIP_SLIVER
    };
    let mut first = world.spawn((
        LayoutStrip::new(space, 0),
        Position(origin),
        ChildOf(display),
    ));
    match shown {
        Some(true) => first.insert(ActiveWorkspaceMarker),
        Some(false) => first.insert(SelectedVirtualMarker),
        None => first.insert(PreviousStripPosition {
            origin: bounds.min,
            focus: None,
        }),
    };
}

/// What a session restore leaves behind, once it's over: the rows its windows
/// were taken from, empty and not shown. A restore only makes rows that have
/// windows, so these are all the empty ones a display doesn't show. A space
/// keeps its last row.
fn reap_restored_leftovers(
    strips: Query<(
        Entity,
        &LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    )>,
    mut commands: Commands,
) {
    let mut rows: HashMap<WorkspaceId, usize> = HashMap::new();
    for (_, strip, _, _) in &strips {
        *rows.entry(strip.id()).or_default() += 1;
    }
    for (entity, strip, active, selected) in &strips {
        if strip.len() == 0
            && !active
            && !selected
            && let Some(left) = rows.get_mut(&strip.id())
            && *left > 1
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            *left -= 1;
            info!(
                "reaping virtual workspace {} of space {}, left empty by the restore",
                strip.virtual_index + 1,
                strip.id()
            );
            entity_commands.try_despawn();
        }
    }
}

fn strips_need_compacting(
    changed: Query<(), Changed<LayoutStrip>>,
    mut removed: RemovedComponents<LayoutStrip>,
) -> bool {
    let any_removed = removed.read().next().is_some();
    !changed.is_empty() || any_removed
}

/// With `renumber_workspaces`, keeps each space's workspaces numbered 1, 2,
/// 3… in order, as Desktops are: one reaped, or moved away, and those after it
/// move down a number.
fn compact_virtual_indexes(
    mut strips: Query<(Entity, &mut LayoutStrip), Without<NativeFullscreenMarker>>,
) {
    let mut spaces: HashMap<WorkspaceId, Vec<(u32, Entity)>> = HashMap::new();
    for (entity, strip) in &strips {
        spaces
            .entry(strip.id())
            .or_default()
            .push((strip.virtual_index, entity));
    }
    for (space, mut rows) in spaces {
        rows.sort_unstable();
        for (number, (old, entity)) in (0u32..).zip(rows) {
            if old == number {
                continue;
            }
            info!(
                "workspace {} of space {space} is now {}",
                old + 1,
                number + 1
            );
            if let Ok((_, mut strip)) = strips.get_mut(entity) {
                strip.virtual_index = number;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activating_another_strip_clears_scrolling_on_previous_active_strip() {
        let mut world = World::new();
        world.add_observer(cleanup_active_workspace_marker);

        let first = world
            .spawn((
                LayoutStrip::new(1, 0),
                ActiveWorkspaceMarker,
                Scrolling {
                    velocity: 0.5,
                    position: 0.0,
                    is_user_swiping: false,
                    last_event: Duration::ZERO,
                    rubber_band: true,
                    ends: None,
                },
            ))
            .id();
        let second = world.spawn(LayoutStrip::new(2, 0)).id();

        world.entity_mut(second).insert(ActiveWorkspaceMarker);
        world.flush();

        assert!(world.get::<ActiveWorkspaceMarker>(first).is_none());
        assert!(
            world.get::<Scrolling>(first).is_none(),
            "previous active strip must drop Scrolling so cross-display Single queries stay unique"
        );
        assert!(world.get::<ActiveWorkspaceMarker>(second).is_some());
    }
}

use bevy::app::{App, Plugin, PreUpdate};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With};
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::schedule::common_conditions::{not, resource_exists};
use bevy::ecs::system::{Commands, NonSend, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::platform::collections::HashSet;
use bevy::time::{Time, Timer, TimerMode};
use objc2_app_kit::NSScreen;
use objc2_core_graphics::CGDirectDisplayID;
use std::collections::HashMap;
use std::pin::Pin;
use std::time::Duration;
use tracing::{Level, debug, error, info, instrument, warn};

use crate::config::Config;
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, AwaitResize, Bounds, DockPosition, DroppedResize,
    EnsureVisibleMarker, FocusedMarker, Initializing, LayoutPosition, ManualStripOffset,
    NativeFullscreenMarker, Position, ReadDisplayProperties, ReparkSuppressed, RepositionMarker,
    ResizeMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, Timeout,
    Unmanaged, VerifyWindowPosition, VerifyWindowSize, WidthRatio,
};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager, irect_from};
use crate::platform::{PlatformCallbacks, WinID, WorkspaceId};
use crate::util::{read_screen_property, round_px};
use bevy::ecs::entity::EntityHashSet;
use bevy::ecs::resource::Resource;

const ORPHANED_SPACES_TIMEOUT_SEC: u64 = 30;
const DISPLAY_SETTLE_DELAY: Duration = Duration::from_millis(350);
const DISPLAY_VERIFY_DELAY: Duration = Duration::from_secs(1);
/// Bounded backoff schedule for incomplete or empty display scans (~8s total)
/// to tolerate slow Thunderbolt/USB-C dock re-enumeration without polling forever.
const DISPLAY_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Marks a non-fullscreen orphaned strip whose wait [`Timeout`] has finished.
/// Removing `Timeout` on expiry keeps `timeout_ticker` idle while
/// `find_orphaned_workspaces` (1 Hz) still sees that fallback adoption is due.
#[derive(Component)]
pub(crate) struct OrphanTimeoutExpired;

enum InFlightResizePolicy {
    /// Keep any active `ResizeMarker` and adjust its target width in place
    /// (same-display viewport width change, e.g. Dock auto-hide).
    UpdateInPlace,
    /// Drop any active `ResizeMarker` (marking `DroppedResize`) and cancel
    /// `AwaitResize` because their target belongs to a previous display,
    /// then write the new width directly into `Bounds`.
    DropAndApplyBounds,
}

fn rescale_window_widths(
    world: &mut World,
    windows: &[Entity],
    viewport_width: i32,
    policy: InFlightResizePolicy,
    log_context: Option<(CGDirectDisplayID, &str)>,
) {
    if windows.is_empty() || viewport_width <= 0 {
        return;
    }
    for &window in windows {
        let Ok(mut entity) = world.get_entity_mut(window) else {
            continue;
        };
        if entity.contains::<Unmanaged>() {
            continue;
        }
        let Some(share) = entity
            .get::<WidthRatio>()
            .map(|share| share.0)
            .filter(|share| share.is_finite() && *share > 0.0)
        else {
            continue;
        };
        let width = round_px(share * f64::from(viewport_width)).max(1);
        match policy {
            InFlightResizePolicy::UpdateInPlace => {
                if let Some(mut resize) = entity.get_mut::<ResizeMarker>() {
                    if resize.0.x != width {
                        resize.0.x = width;
                    }
                    continue;
                }
            }
            InFlightResizePolicy::DropAndApplyBounds => {
                if entity.take::<ResizeMarker>().is_some() {
                    entity.insert(DroppedResize);
                }
                entity.remove::<AwaitResize>();
            }
        }
        let id = entity.get::<Window>().map(|window| window.id());
        if let Some(mut bounds) = entity.get_mut::<Bounds>()
            && bounds.0.x != width
        {
            bounds.0.x = width;
        }
        if let Some((display_id, path)) = log_context {
            info!(
                "width: window {id:?} share {share:.3} -> {width} px on display {display_id} ({path})"
            );
        }
    }
}

/// Gives `windows`, arriving on `display` from another, their width there for
/// their [`WidthRatio`], at once: their height is the new display's layout's
/// to set, and a `ResizeMarker` would fight it with a height of its own. A
/// resize under way is dropped, its target being of the display they left.
/// `path` names what moved them, for the log.
pub(crate) fn convert_widths(world: &mut World, windows: &[Entity], display: Entity, path: &str) {
    if windows.is_empty() {
        return;
    }
    let Some(found) = world.get::<Display>(display) else {
        return;
    };
    let display_id = found.id();
    let display_width = found
        .actual_display_bounds(
            world.get::<DockPosition>(display),
            world.resource::<Config>(),
        )
        .width();
    rescale_window_widths(
        world,
        windows,
        display_width,
        InFlightResizePolicy::DropAndApplyBounds,
        Some((display_id, path)),
    );
}

#[derive(Default, Resource)]
pub(crate) struct DisplayReconcileState {
    pending: Option<Timer>,
    retry_index: usize,
    verify_again: bool,
}

impl DisplayReconcileState {
    pub(crate) fn is_settling(&self) -> bool {
        self.pending.is_some() && self.verify_again
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_none()
    }

    /// Defers applying an empty or incomplete display scan. Returns `true` when
    /// the caller should skip this scan — either because another bounded retry
    /// was scheduled, or because the scan is still empty after retries and the
    /// current layout should be preserved until a display returns.
    fn defer_incomplete_scan(&mut self, empty: bool) -> bool {
        if let Some(&delay) = DISPLAY_RETRY_DELAYS.get(self.retry_index) {
            self.retry_index += 1;
            warn!("Display list is incomplete; retrying in {delay:?}");
            self.pending = Some(Timer::new(delay, TimerMode::Once));
            return true;
        }
        if empty {
            warn!(
                "Display list is still empty after retries; keeping current layout until a display returns"
            );
            self.verify_again = false;
            return true;
        }
        warn!("Display list is still incomplete after retries; applying the latest scan");
        false
    }
}

/// Bounded retry state for refreshing display viewport properties (`DockPosition`,
/// system menu bar height) after Dock or menu bar notifications that can race
/// ahead of `NSScreen.visibleFrame`. Exists only while a retry is pending.
#[derive(Resource)]
pub(crate) struct PendingViewportRefresh {
    timer: Timer,
    verify_again: bool,
}

impl PendingViewportRefresh {
    fn new() -> Self {
        Self {
            timer: Timer::new(DISPLAY_SETTLE_DELAY, TimerMode::Once),
            verify_again: true,
        }
    }

    pub(crate) fn remaining_ms(&self) -> u32 {
        u32::try_from(self.timer.remaining().as_millis())
            .unwrap_or(u32::MAX)
            .max(1)
    }
}

fn is_reconcile_event(event: &Event) -> bool {
    matches!(
        event,
        Event::SystemWoke { .. }
            | Event::ScreenUnlocked
            | Event::DisplayAdded { .. }
            | Event::DisplayRemoved { .. }
            | Event::DisplayMoved { .. }
            | Event::DisplayResized { .. }
            | Event::DisplayConfigured { .. }
    )
}

fn is_viewport_event(event: &Event) -> bool {
    matches!(
        event,
        Event::ScreenParametersChanged
            | Event::DockDidChangePref { .. }
            | Event::DockDidRestart { .. }
            | Event::MenuBarHiddenChanged { .. }
    )
}

pub struct DisplayEventsPlugin;

impl Plugin for DisplayEventsPlugin {
    fn build(&self, app: &mut App) {
        let has_display_changed = |mut events: MessageReader<Event>| {
            crate::ecs::drain_any_message(&mut events, |event| {
                matches!(event, Event::DisplayChanged)
            })
        };
        let needs_reconcile = |mut events: MessageReader<Event>,
                               state: Res<DisplayReconcileState>| {
            let has_event = crate::ecs::drain_any_message(&mut events, is_reconcile_event);
            has_event || !state.is_idle()
        };
        let has_viewport_event = |mut events: MessageReader<Event>| {
            crate::ecs::drain_any_message(&mut events, is_viewport_event)
        };

        app.init_resource::<DisplayReconcileState>()
            .add_systems(
                PreUpdate,
                (
                    display_change_handler.run_if(has_display_changed),
                    reconcile_displays.run_if(needs_reconcile),
                    tick_pending_viewport_refresh
                        .run_if(resource_exists::<PendingViewportRefresh>)
                        .run_if(not(resource_exists::<Initializing>)),
                    handle_viewport_events
                        .run_if(has_viewport_event)
                        .run_if(not(resource_exists::<Initializing>)),
                )
                    .chain()
                    .in_set(super::PreUpdateSet::Dispatch),
            )
            .add_observer(read_display_properties_trigger)
            .add_observer(cleanup_active_display_marker);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn cleanup_active_display_marker(
    trigger: On<Add<ActiveDisplayMarker>>,
    displays: Query<(Entity, Has<ActiveDisplayMarker>), With<Display>>,
    mut commands: Commands,
) {
    for (entity, active) in displays {
        if active
            && entity != trigger.entity
            && let Ok(mut cmd) = commands.get_entity(entity)
        {
            debug!("Display id {entity} lost active marker.");
            cmd.try_remove::<ActiveDisplayMarker>();
        }
    }
}

/// Handles display change events.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn display_change_handler(
    mut messages: MessageReader<Event>,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    windows: Query<Entity, With<Window>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if !messages
        .read()
        .any(|event| matches!(event, Event::DisplayChanged))
    {
        return;
    }

    for window in windows {
        if let Ok(mut cmd) = commands.get_entity(window) {
            cmd.try_insert(VerifyWindowSize);
        }
    }

    let Ok(active_id) = window_manager.active_display_id() else {
        error!("Unable to get active display id!");
        return;
    };

    for (display, entity, focused) in displays {
        let display_id = display.id();
        if !focused
            && display_id == active_id
            && let Ok(mut cmd) = commands.get_entity(entity)
        {
            debug!("Display id {display_id} is active");
            cmd.try_insert(ActiveDisplayMarker);
        }
    }
    commands.trigger(SendMessageTrigger(Event::SpaceChanged));
}

/// Raw display bounds (for off-screen parking) paired with the padded,
/// dock-inset viewport (for visible and restorable strip origins).
pub(crate) fn display_bounds_and_viewport(
    world: &World,
    display_entity: Entity,
) -> Option<(IRect, IRect)> {
    let display = world.get::<Display>(display_entity)?;
    let raw = display.bounds();
    let viewport = world.get_resource::<Config>().map_or(raw, |config| {
        display.actual_display_bounds(world.get::<DockPosition>(display_entity), config)
    });
    Some((raw, viewport))
}

#[derive(SystemParam)]
pub(crate) struct ReconcileContext<'w, 's> {
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    state: ResMut<'w, DisplayReconcileState>,
    commands: Commands<'w, 's>,
}

type ReconcileDisplays<'w, 's> =
    Query<'w, 's, (&'static mut Display, Entity, Option<&'static DockPosition>)>;

fn snapshot_strip_viewports_from(
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    display_viewports: &HashMap<Entity, IRect>,
) -> HashMap<Entity, IRect> {
    workspaces
        .iter()
        .filter_map(|(_, entity, child)| {
            let viewport = display_viewports.get(&child?.parent())?;
            Some((entity, *viewport))
        })
        .collect()
}

fn snapshot_strip_viewports(
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    displays: &ReconcileDisplays,
    config: &Config,
) -> HashMap<Entity, IRect> {
    let display_viewports: HashMap<Entity, IRect> = displays
        .iter()
        .map(|(display, entity, dock)| (entity, display.actual_display_bounds(dock, config)))
        .collect();
    snapshot_strip_viewports_from(workspaces, &display_viewports)
}

/// Full reconciliation of the ECS display set against the OS truth.
///
/// Runs after a brief quiet period following wake or a display notification.
/// macOS may report an empty or incomplete display list during reconfiguration;
/// applying that transient list would orphan every workspace. A successful
/// scan refreshes both display ownership and the positions of its strips.
pub(crate) fn reconcile_displays(
    mut messages: MessageReader<Event>,
    workspaces: Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    mut displays: ReconcileDisplays,
    mut ctx: ReconcileContext,
) {
    let needs_reconcile = messages
        .read()
        .fold(false, |changed, event| changed | is_reconcile_event(event));
    if needs_reconcile {
        ctx.state.pending = Some(Timer::new(DISPLAY_SETTLE_DELAY, TimerMode::Once));
        ctx.state.retry_index = 0;
        ctx.state.verify_again = true;
        return;
    }

    // Guard before `pending.as_mut()` so idle ticks never trigger `DerefMut`
    // and mark `DisplayReconcileState` changed.
    if ctx.state.is_idle() {
        return;
    }
    let Some(timer) = ctx.state.pending.as_mut() else {
        return;
    };
    timer.tick(ctx.time.delta());
    if !timer.is_finished() {
        return;
    }
    ctx.state.pending = None;

    debug!("Reconciling displays against OS after wake / resize / configure");

    let mut present_displays: HashMap<CGDirectDisplayID, _> = ctx
        .window_manager
        .0
        .present_displays()
        .into_iter()
        .map(|(display, workspaces)| (display.id(), (display, workspaces)))
        .collect();
    let incomplete = present_displays.is_empty()
        || present_displays
            .values()
            .any(|(_, spaces)| spaces.is_empty());
    if incomplete && ctx.state.defer_incomplete_scan(present_displays.is_empty()) {
        return;
    }

    let mut previous_parents = snapshot_strip_viewports(&workspaces, &displays, &ctx.config);

    let existing_displays: HashMap<CGDirectDisplayID, _> = displays
        .iter()
        .map(|(display, entity, _)| (display.id(), (display, entity)))
        .collect();

    let present_ids = present_displays.keys().copied().collect::<HashSet<_>>();
    let existing_ids = existing_displays.keys().copied().collect::<HashSet<_>>();

    // Displays that vanished while we were away (e.g. unplugged during sleep).
    for display_id in existing_ids.difference(&present_ids) {
        let Some(&(display, display_entity)) = existing_displays.get(display_id) else {
            error!("Unable to find removed display: {display_id}");
            continue;
        };
        remove_display(display.id(), display_entity, &workspaces, &mut ctx.commands);
    }

    // Displays that appeared while we were away.
    for display_id in present_ids.difference(&existing_ids) {
        let Some((display, workspace_ids)) = present_displays.remove(display_id) else {
            error!("Unable to find added display: {display_id}");
            continue;
        };
        add_display(
            display,
            &workspace_ids,
            &workspaces,
            &ctx.config,
            &mut ctx.commands,
        );
    }

    // Displays that are still present: refresh their bounds (resolution or
    // menubar may have changed) and re-home any workspaces that drifted.
    for display_id in present_ids.intersection(&existing_ids) {
        let Some((display, workspace_ids)) = present_displays.remove(display_id) else {
            continue;
        };
        move_display(
            display,
            &workspace_ids,
            &mut displays,
            &workspaces,
            &ctx.config,
            &mut ctx.commands,
        );
    }

    ctx.commands.queue(move |world: &mut World| {
        let mut reset_origins = EntityHashSet::default();
        migrate_moved_windows_across_displays_inner(world, &mut reset_origins);
        for entity in reset_origins {
            previous_parents.remove(&entity);
        }
        refresh_display_layout(world, &previous_parents);
    });
    ctx.commands
        .trigger(SendMessageTrigger(Event::DisplayChanged));
    if ctx.state.verify_again {
        // A begin-configuration callback can precede the final macOS space
        // assignment even after a quiet period. Verify once more without
        // requiring a second notification from Core Graphics.
        ctx.state.verify_again = false;
        ctx.state.retry_index = 0;
        ctx.state.pending = Some(Timer::new(DISPLAY_VERIFY_DELAY, TimerMode::Once));
    } else {
        ctx.commands.trigger(crate::ecs::setups::DisplaysSettled);
    }
}

/// Reconciles virtual workspaces when displays are added or removed:
/// Windows that macOS moved to a display's space are grouped by their
/// previous virtual workspace strip and placed together into a strip on
/// that display (populating its empty first workspace, or appending new
/// virtual workspaces if multiple source workspaces moved or the target
/// display already has windows).
#[cfg(test)]
pub(crate) fn migrate_moved_windows_across_displays(world: &mut World) {
    let mut reset_origins = EntityHashSet::default();
    migrate_moved_windows_across_displays_inner(world, &mut reset_origins);
}

fn migrate_moved_windows_across_displays_inner(
    world: &mut World,
    reset_origins: &mut EntityHashSet,
) {
    let mut seen = HashSet::new();
    let targets: Vec<(Entity, WorkspaceId)> = world
        .query::<(&LayoutStrip, &ChildOf, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter_map(|(strip, child, fullscreen)| {
            (!fullscreen && seen.insert((child.parent(), strip.id())))
                .then_some((child.parent(), strip.id()))
        })
        .collect();

    let mut affected_source_spaces = HashSet::new();
    let mut listed = None;
    for (display_entity, target_space_id) in targets {
        migrate_moved_windows_to_space(
            world,
            display_entity,
            target_space_id,
            &mut affected_source_spaces,
            reset_origins,
            &mut listed,
        );
    }

    for source_space_id in affected_source_spaces {
        compact_workspace_strips_inner(world, source_space_id, Some(reset_origins));
    }
}

pub(crate) fn migrate_moved_windows_for_space(
    world: &mut World,
    display_entity: Entity,
    target_space_id: WorkspaceId,
) {
    let mut affected_source_spaces = HashSet::new();
    let mut reset_origins = EntityHashSet::default();
    let mut listed = None;
    migrate_moved_windows_to_space(
        world,
        display_entity,
        target_space_id,
        &mut affected_source_spaces,
        &mut reset_origins,
        &mut listed,
    );
    for source_space_id in affected_source_spaces {
        compact_workspace_strips(world, source_space_id);
    }
}

pub(crate) fn listed_spaces(window_manager: &WindowManager) -> HashSet<WorkspaceId> {
    window_manager
        .present_displays()
        .into_iter()
        .flat_map(|(_, spaces)| spaces)
        .collect()
}

fn migrate_moved_windows_to_space(
    world: &mut World,
    display_entity: Entity,
    target_space_id: WorkspaceId,
    affected_source_spaces: &mut HashSet<WorkspaceId>,
    reset_origins: &mut EntityHashSet,
    listed: &mut Option<HashSet<WorkspaceId>>,
) {
    let Some((display_bounds, viewport)) = display_bounds_and_viewport(world, display_entity)
    else {
        return;
    };
    let Ok(win_ids) = world
        .resource::<WindowManager>()
        .windows_in_workspace(target_space_id)
    else {
        return;
    };

    let managed_windows: HashMap<WinID, Entity> = world
        .query::<(&Window, Entity, Has<Unmanaged>)>()
        .iter(world)
        .filter_map(|(window, entity, unmanaged)| (!unmanaged).then_some((window.id(), entity)))
        .collect();
    if managed_windows.is_empty() {
        return;
    }

    let moved_entities: EntityHashSet = {
        let mut strip_query = world.query::<(&LayoutStrip, Has<NativeFullscreenMarker>)>();
        let strips_in_space: Vec<&LayoutStrip> = strip_query
            .iter(world)
            .filter_map(|(strip, _)| (strip.id() == target_space_id).then_some(strip))
            .collect();
        let fullscreen_strips: Vec<&LayoutStrip> = strip_query
            .iter(world)
            .filter_map(|(strip, fullscreen)| fullscreen.then_some(strip))
            .collect();

        win_ids
            .into_iter()
            .filter_map(|id| managed_windows.get(&id).copied())
            .filter(|&entity| {
                !strips_in_space.iter().any(|strip| strip.contains(entity))
                    && !fullscreen_strips.iter().any(|strip| strip.contains(entity))
            })
            .collect()
    };
    if moved_entities.is_empty() {
        return;
    }

    // The workspaces of a space no display lists, gone with its display, are
    // moved whole by `find_orphaned_workspaces`, not window by window here.
    let listed = listed.get_or_insert_with(|| listed_spaces(world.resource::<WindowManager>()));
    let mut source_strips = world.query::<(
        Entity,
        &LayoutStrip,
        Has<NativeFullscreenMarker>,
        Has<ChildOf>,
    )>();
    let mut transit = world.query::<&super::drag::ColumnInTransit>();
    let in_transit: Vec<_> = transit.iter(world).collect();
    let drag = world.get_resource::<super::drag::WindowDrag>();
    let mut source_groups: Vec<(Entity, WorkspaceId, u32, EntityHashSet)> = source_strips
        .iter(world)
        .filter_map(|(src_entity, src_strip, fullscreen, attached)| {
            if fullscreen || src_strip.id() == target_space_id || !listed.contains(&src_strip.id())
            {
                return None;
            }
            let matching: EntityHashSet = src_strip
                .all_windows()
                .into_iter()
                .filter(|&entity| {
                    moved_entities.contains(&entity)
                        && (!attached
                            || !(drag.is_some_and(|drag| drag.carries(entity))
                                || in_transit.iter().any(|column| column.contains(entity))))
                })
                .flat_map(|entity| src_strip.tab_group(entity).unwrap_or_else(|| vec![entity]))
                .collect();
            (!matching.is_empty()).then_some((
                src_entity,
                src_strip.id(),
                src_strip.virtual_index,
                matching,
            ))
        })
        .collect();
    source_groups.sort_by_key(|(_, space_id, v_idx, _)| (*space_id, *v_idx));

    if !source_groups.is_empty() {
        compact_workspace_strips_inner(world, target_space_id, Some(reset_origins));
    }

    for (src_entity, src_space_id, _, moved_in_src) in source_groups {
        affected_source_spaces.insert(src_space_id);
        migrate_source_group(
            world,
            src_entity,
            &moved_in_src,
            display_entity,
            display_bounds,
            viewport,
            target_space_id,
            reset_origins,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn migrate_source_group(
    world: &mut World,
    src_entity: Entity,
    moved_in_src: &EntityHashSet,
    display_entity: Entity,
    display_bounds: IRect,
    viewport: IRect,
    target_space_id: WorkspaceId,
    reset_origins: &mut EntityHashSet,
) {
    let crossing = world
        .get::<ChildOf>(src_entity)
        .is_none_or(|parent| parent.parent() != display_entity);
    let src_fullscreen = world
        .get::<LayoutStrip>(src_entity)
        .is_some_and(LayoutStrip::is_fullscreen);
    let mut extracted = LayoutStrip::new(target_space_id, 0);
    if let Some(mut src_strip) = world.get_mut::<LayoutStrip>(src_entity) {
        src_strip.extract_windows_into(moved_in_src, &mut extracted);
    }
    if extracted.len() == 0 {
        return;
    }
    let extracted_windows = extracted.all_windows();
    place_extracted_strip(
        world,
        display_entity,
        display_bounds,
        viewport,
        target_space_id,
        extracted,
        reset_origins,
    );
    if crossing && !src_fullscreen {
        convert_widths(
            world,
            &extracted_windows,
            display_entity,
            "windows migrated",
        );
    }
}

fn place_extracted_strip(
    world: &mut World,
    display_entity: Entity,
    display_bounds: IRect,
    viewport: IRect,
    target_space_id: WorkspaceId,
    mut extracted: LayoutStrip,
    reset_origins: &mut EntityHashSet,
) {
    // The strip that receives the focused window becomes the active one.
    // Otherwise the old row stays shown and the focused window is scrolled into
    // view on top of it.
    let holds_focus = extracted
        .all_windows()
        .into_iter()
        .any(|entity| world.get::<FocusedMarker>(entity).is_some());
    let empty_row_0 = world
        .query::<(Entity, &LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .find_map(|(entity, strip, fullscreen)| {
            (!fullscreen
                && strip.id() == target_space_id
                && strip.virtual_index == 0
                && strip.len() == 0)
                .then_some(entity)
        });

    if let Some(dst_entity) = empty_row_0 {
        if let Some(mut dst_strip) = world.get_mut::<LayoutStrip>(dst_entity) {
            dst_strip.append_strip(&mut extracted);
        }
        let any_selected = world
            .query::<(&LayoutStrip, Has<SelectedVirtualMarker>)>()
            .iter(world)
            .any(|(strip, selected)| strip.id() == target_space_id && selected);
        if !any_selected && let Ok(mut entity) = world.get_entity_mut(dst_entity) {
            entity
                .remove::<PreviousStripPosition>()
                .insert((Position(viewport.min), SelectedVirtualMarker));
            reset_origins.insert(dst_entity);
        }
        if holds_focus && let Ok(mut entity) = world.get_entity_mut(dst_entity) {
            entity.insert(ActiveWorkspaceMarker);
        }
        return;
    }

    let next_virtual_index = world
        .query::<(&LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter(|(strip, fullscreen)| !fullscreen && strip.id() == target_space_id)
        .map(|(strip, _)| strip.virtual_index)
        .max()
        .map_or(0, |max_idx| max_idx + 1);

    extracted.virtual_index = next_virtual_index;
    let focus = extracted.first();
    let mut spawned = if next_virtual_index == 0 {
        world.spawn((
            Position(viewport.min),
            extracted,
            ChildOf(display_entity),
            SelectedVirtualMarker,
        ))
    } else {
        world.spawn((
            Position(display_bounds.max - PARKED_STRIP_SLIVER),
            PreviousStripPosition {
                origin: viewport.min,
                focus,
            },
            extracted,
            ChildOf(display_entity),
        ))
    };
    if holds_focus {
        spawned.insert(ActiveWorkspaceMarker);
    }
}

/// Removes emptied virtual workspace strips on `workspace_id` and compacts the
/// remaining `virtual_index` sequence from `0` so that a workspace with
/// remaining windows never ends up with an empty first workspace (`virtual_index = 0`).
pub(crate) fn compact_workspace_strips(world: &mut World, workspace_id: WorkspaceId) {
    compact_workspace_strips_inner(world, workspace_id, None);
}

fn compact_workspace_strips_inner(
    world: &mut World,
    workspace_id: WorkspaceId,
    mut reset_origins: Option<&mut EntityHashSet>,
) {
    let mut rows: Vec<(Entity, u32, usize, bool, bool, Option<Entity>)> = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
            Option<&ChildOf>,
            Has<NativeFullscreenMarker>,
        )>()
        .iter(world)
        .filter_map(|(entity, strip, active, selected, child, fullscreen)| {
            (!fullscreen && strip.id() == workspace_id).then_some((
                entity,
                strip.virtual_index,
                strip.len(),
                active,
                selected,
                child.map(ChildOf::parent),
            ))
        })
        .collect();

    if rows.is_empty() {
        return;
    }
    rows.sort_by_key(|(_, v_idx, _, _, _, _)| *v_idx);

    let has_populated = rows.iter().any(|(_, _, len, _, _, _)| *len > 0);
    let space_has_display = rows.iter().any(|(_, _, _, _, _, parent)| parent.is_some());

    if has_populated {
        let mut had_active = false;
        let mut had_selected = false;
        let mut populated_rows = Vec::new();

        for (entity, _, len, active, selected, parent) in rows {
            if len == 0 {
                had_active |= active;
                had_selected |= selected;
                world.despawn(entity);
            } else {
                populated_rows.push((entity, active, selected, parent));
            }
        }

        for (idx, (entity, _, _, _)) in populated_rows.iter().enumerate() {
            let new_index = u32::try_from(idx).unwrap_or(0);
            if let Some(mut strip) = world.get_mut::<LayoutStrip>(*entity)
                && strip.virtual_index != new_index
            {
                strip.virtual_index = new_index;
            }
        }

        let any_selected = populated_rows.iter().any(|(_, _, selected, _)| *selected);
        if (had_active || had_selected || !any_selected)
            && let Some(&(first_entity, _, _, parent)) = populated_rows.first()
        {
            promote_strip_to_first(
                world,
                first_entity,
                parent,
                true,
                had_active,
                reset_origins.as_deref_mut(),
            );
        }
    } else if !space_has_display {
        for (entity, _, _, _, _, _) in rows {
            world.despawn(entity);
        }
    } else {
        let (first_entity, _, _, _, _, parent) = rows[0];
        let mut had_active = false;
        let mut had_selected = false;
        for &(entity, _, _, active, selected, _) in &rows[1..] {
            had_active |= active;
            had_selected |= selected;
            world.despawn(entity);
        }
        if let Some(mut strip) = world.get_mut::<LayoutStrip>(first_entity)
            && strip.virtual_index != 0
        {
            strip.virtual_index = 0;
        }
        promote_strip_to_first(
            world,
            first_entity,
            parent,
            had_selected,
            had_active,
            reset_origins,
        );
    }
}

fn promote_strip_to_first(
    world: &mut World,
    strip_entity: Entity,
    parent: Option<Entity>,
    make_selected: bool,
    make_active: bool,
    reset_origins: Option<&mut EntityHashSet>,
) {
    let Ok(mut entity) = world.get_entity_mut(strip_entity) else {
        return;
    };
    let prev = entity.take::<PreviousStripPosition>();
    if let Some(prev) = prev {
        if let Some(mut pos) = world.get_mut::<Position>(strip_entity)
            && pos.0 != prev.origin
        {
            pos.0 = prev.origin;
        }
    } else if let Some(display_entity) = parent
        && let Some((_, viewport)) = display_bounds_and_viewport(world, display_entity)
        && let Some(mut pos) = world.get_mut::<Position>(strip_entity)
    {
        if pos.0 != viewport.min {
            pos.0 = viewport.min;
        }
        if let Some(reset_origins) = reset_origins {
            reset_origins.insert(strip_entity);
        }
    }
    if let Ok(mut entity) = world.get_entity_mut(strip_entity) {
        if make_selected {
            entity.insert(SelectedVirtualMarker);
        }
        if make_active {
            entity.insert(ActiveWorkspaceMarker);
        }
    }
}

/// Rebase each strip onto its current display and ask the layout and OS writers
/// to replay window frames. This also covers wakeups where macOS moved windows
/// without changing the reported display geometry.
fn refresh_display_layout(world: &mut World, previous_parents: &HashMap<Entity, IRect>) {
    let strips = world
        .query_filtered::<Entity, With<LayoutStrip>>()
        .iter(world)
        .collect::<Vec<_>>();
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();

    for strip_entity in strips {
        refresh_strip_layout(
            world,
            strip_entity,
            previous_parents.get(&strip_entity).copied(),
            focused,
        );
    }
}

/// Replays a strip that acquired a display after the initial reconciliation.
/// macOS may publish the space ownership later than the display itself.
pub(crate) fn refresh_reparented_strip(world: &mut World, strip_entity: Entity) {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    refresh_strip_layout(world, strip_entity, None, focused);
}

fn refresh_strip_layout(
    world: &mut World,
    strip_entity: Entity,
    previous_viewport: Option<IRect>,
    focused: Option<Entity>,
) {
    let Some(display_entity) = world.get::<ChildOf>(strip_entity).map(ChildOf::parent) else {
        return;
    };
    let Some((display_bounds, viewport)) = display_bounds_and_viewport(world, display_entity)
    else {
        return;
    };
    if previous_viewport.is_none()
        && let Ok(mut entity) = world.get_entity_mut(strip_entity)
    {
        // A rescued orphan has no usable display-relative scroll offset.
        entity.remove::<ManualStripOffset>();
    }
    let hidden = world.get::<PreviousStripPosition>(strip_entity).is_some();
    let scrolling = !hidden && world.get::<Scrolling>(strip_entity).is_some();
    // With animations on, a guard would also make the strip's windows jump
    // when the workspace is shown within its lifetime, instead of sliding.
    if hidden
        && world
            .get_resource::<Config>()
            .is_some_and(|config| !config.virtual_workspace_animations())
    {
        let mut commands = world.commands();
        crate::ecs::workspace::spawn_snap_strip_guard(strip_entity, &mut commands);
    }
    let parked = display_bounds.max - PARKED_STRIP_SLIVER;
    if let Some(mut position) = world.get_mut::<Position>(strip_entity) {
        let origin = if hidden {
            parked
        } else if let Some(previous_viewport) = previous_viewport {
            position.0 + viewport.min - previous_viewport.min
        } else {
            viewport.min
        };
        if position.0 != origin {
            position.0 = origin;
        }
    }
    if let Some(mut previous) = world.get_mut::<PreviousStripPosition>(strip_entity) {
        previous.origin = previous_viewport.map_or(viewport.min, |prev| {
            previous.origin + viewport.min - prev.min
        });
    }
    if let Some(mut target) = world.get_mut::<RepositionMarker>(strip_entity) {
        target.0 = if hidden {
            parked
        } else {
            previous_viewport.map_or(viewport.min, |prev| target.0 + viewport.min - prev.min)
        };
    }

    let Some(mut strip) = world.get_mut::<LayoutStrip>(strip_entity) else {
        return;
    };
    let fullscreen = strip.is_fullscreen();
    let windows = strip.all_windows();
    strip.set_changed();

    // When a display's usable width changes (e.g., Left/Right Dock hidden or
    // shown), its tiled windows keep their share of it.
    if !fullscreen
        && viewport.width() > 0
        && previous_viewport.is_some_and(|prev| prev.width() != viewport.width())
    {
        resize_to_shares(world, &windows, viewport.width());
    }
    if !hidden
        && !scrolling
        && let Some(focused) = focused.filter(|focused| windows.contains(focused))
        && let Ok(mut entity) = world.get_entity_mut(focused)
    {
        entity.insert(EnsureVisibleMarker { snap: true });
    }
    for window in windows {
        if let Some(mut layout) = world.get_mut::<LayoutPosition>(window) {
            layout.set_changed();
        }
        if let Some(mut position) = world.get_mut::<Position>(window) {
            position.set_changed();
        }
        if !scrolling
            && world.get::<Unmanaged>(window).is_none()
            && let Ok(mut entity) = world.get_entity_mut(window)
        {
            entity
                .remove::<ReparkSuppressed>()
                .insert(VerifyWindowPosition::after_slide());
        }
    }
}

fn resize_to_shares(world: &mut World, windows: &[Entity], viewport_width: i32) {
    rescale_window_widths(
        world,
        windows,
        viewport_width,
        InFlightResizePolicy::UpdateInPlace,
        None,
    );
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id))]
fn add_display(
    display: Display,
    workspace_ids: &[WorkspaceId],
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    config: &Config,
    commands: &mut Commands,
) {
    let display_id = display.id();
    debug!("Display Added: {display_id}");

    // Dock/notch properties arrive via `ReadDisplayProperties` immediately
    // afterwards, and `refresh_display_layout` rebases newly spawned strips
    // onto the final viewport origin.
    let initial_viewport = display.actual_display_bounds(None, config);
    let display_entity = commands.spawn(display).id();
    commands.trigger(ReadDisplayProperties(display_entity));

    reparent_existing_workspaces(
        workspace_ids,
        display_entity,
        &initial_viewport,
        existing_strips,
        commands,
    );
}

/// Detaches workspace `entity` from `display_entity`, gone or no longer
/// showing its space, until `find_orphaned_workspaces` finds it a home.
///
/// Fullscreen strips despawn on timeout (they are macOS-managed and ignored by
/// `find_orphaned_workspaces`). Regular strips transition `Timeout` into
/// [`OrphanTimeoutExpired`] on expiry so `timeout_ticker` stops ticking while
/// fallback adoption still runs without ever dropping tiled windows.
pub(crate) fn orphan_strip(
    entity: Entity,
    display_entity: Entity,
    fullscreen: bool,
    commands: &mut Commands,
) {
    let on_expire: Option<fn(&mut bevy::ecs::system::EntityCommands<'_>)> = if fullscreen {
        None
    } else {
        Some(|ec| {
            ec.try_remove::<Timeout>().try_insert(OrphanTimeoutExpired);
        })
    };
    let timeout = Timeout {
        timer: Timer::new(
            Duration::from_secs(ORPHANED_SPACES_TIMEOUT_SEC),
            TimerMode::Once,
        ),
        system_id: None,
        on_expire,
    };
    if let Ok(mut commands) = commands.get_entity(entity) {
        commands.try_remove::<OrphanTimeoutExpired>();
        commands.try_insert(timeout);
    }
    if let Ok(mut commands) = commands.get_entity(display_entity) {
        commands.detach_child(entity);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id))]
fn remove_display(
    display_id: CGDirectDisplayID,
    display_entity: Entity,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    commands: &mut Commands,
) {
    debug!("Display Removed: {display_id:?}");

    for (strip, entity, _) in workspaces
        .into_iter()
        .filter(|(_, _, child)| child.is_some_and(|child| child.parent() == display_entity))
    {
        info!(
            "orphaning strip {} after removal of display {display_id}.",
            strip.id(),
        );
        orphan_strip(entity, display_entity, strip.is_fullscreen(), commands);
    }

    if let Ok(mut commands) = commands.get_entity(display_entity) {
        commands.try_despawn();
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id))]
fn move_display(
    moved_display: Display,
    workspace_ids: &[WorkspaceId],
    displays: &mut ReconcileDisplays,
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    config: &Config,
    commands: &mut Commands,
) {
    let display_id = moved_display.id();
    debug!("Display Moved: {display_id:?}");
    let Some((mut display, display_entity, dock)) = displays
        .iter_mut()
        .find(|(display, _, _)| display.id() == display_id)
    else {
        error!("Unable to find moved display!");
        return;
    };
    *display = moved_display;
    commands.trigger(ReadDisplayProperties(display_entity));

    let viewport = display.actual_display_bounds(dock, config);
    reparent_existing_workspaces(
        workspace_ids,
        display_entity,
        &viewport,
        existing_strips,
        commands,
    );
}

fn reparent_existing_workspaces(
    workspace_ids: &[WorkspaceId],
    display_entity: Entity,
    viewport: &IRect,
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    commands: &mut Commands,
) {
    // Verifies that a moved display has all the workspaces which it owns.
    for &id in workspace_ids {
        let mut found = false;
        for (strip, entity, child) in existing_strips {
            if strip.id() == id {
                found = true;
                if child.is_none_or(|child| child.parent() != display_entity) {
                    // Re-parent this workspace
                    if let Ok(mut cmd) = commands.get_entity(entity) {
                        info!(
                            "workspace {} of space {id} moves from display {:?} to {display_entity}",
                            strip.virtual_index + 1,
                            child.map(ChildOf::parent),
                        );
                        // Its windows take their share of this display's width.
                        cmd.commands().queue(move |world: &mut World| {
                            crate::ecs::workspace::rescale_reparented(
                                world,
                                entity,
                                display_entity,
                            );
                        });
                        cmd.try_remove::<(Timeout, OrphanTimeoutExpired)>()
                            .try_remove::<ChildOf>()
                            .try_insert(ChildOf(display_entity));
                    }
                }
            }
        }

        if !found {
            // New workspace.
            let origin = viewport.min;
            debug!("new workspace {id} on display {display_entity}");
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin, display_entity, false);
        }
    }
}

type ViewportDisplays<'w, 's> =
    Query<'w, 's, (Entity, &'static Display, Option<&'static DockPosition>)>;

fn queue_viewport_refresh(
    displays: &ViewportDisplays,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    config: &Config,
    arm_retry_if_unchanged: bool,
    commands: &mut Commands,
) {
    let previous_display_viewports: HashMap<Entity, IRect> = displays
        .iter()
        .map(|(entity, display, dock)| (entity, display.actual_display_bounds(dock, config)))
        .collect();
    let previous_strip_viewports =
        snapshot_strip_viewports_from(workspaces, &previous_display_viewports);

    for (display_entity, _, _) in displays {
        commands.trigger(ReadDisplayProperties(display_entity));
    }

    commands.queue(move |world: &mut World| {
        let changed_displays: EntityHashSet = previous_display_viewports
            .into_iter()
            .filter_map(|(display_entity, old_viewport)| {
                let (_, new_viewport) = display_bounds_and_viewport(world, display_entity)?;
                (new_viewport != old_viewport).then_some(display_entity)
            })
            .collect();

        if changed_displays.is_empty() {
            if arm_retry_if_unchanged {
                world.insert_resource(PendingViewportRefresh::new());
            }
            return;
        }

        world.remove_resource::<PendingViewportRefresh>();

        let strips: Vec<Entity> = world
            .query_filtered::<(Entity, &ChildOf), With<LayoutStrip>>()
            .iter(world)
            .filter_map(|(strip_entity, child)| {
                changed_displays
                    .contains(&child.parent())
                    .then_some(strip_entity)
            })
            .collect();
        let focused = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next();

        for strip_entity in strips {
            refresh_strip_layout(
                world,
                strip_entity,
                previous_strip_viewports.get(&strip_entity).copied(),
                focused,
            );
        }
    });
}

fn handle_viewport_events(
    mut messages: MessageReader<Event>,
    displays: ViewportDisplays,
    workspaces: Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    reconcile: Res<DisplayReconcileState>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut immediate = false;
    let mut may_lag = false;
    for event in messages.read() {
        match event {
            Event::ScreenParametersChanged => immediate = true,
            Event::DockDidChangePref { .. }
            | Event::DockDidRestart { .. }
            | Event::MenuBarHiddenChanged { .. } => {
                immediate = true;
                may_lag = true;
            }
            _ => {}
        }
    }
    if !immediate {
        return;
    }
    if !reconcile.is_idle() {
        commands.remove_resource::<PendingViewportRefresh>();
        return;
    }
    queue_viewport_refresh(&displays, &workspaces, &config, may_lag, &mut commands);
}

fn tick_pending_viewport_refresh(
    mut pending: ResMut<PendingViewportRefresh>,
    displays: ViewportDisplays,
    workspaces: Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    reconcile: Res<DisplayReconcileState>,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    if !reconcile.is_idle() {
        commands.remove_resource::<PendingViewportRefresh>();
        return;
    }
    pending.timer.tick(time.delta());
    if !pending.timer.is_finished() {
        return;
    }
    if pending.verify_again {
        pending.verify_again = false;
        pending.timer = Timer::new(DISPLAY_VERIFY_DELAY, TimerMode::Once);
    } else {
        commands.remove_resource::<PendingViewportRefresh>();
    }
    queue_viewport_refresh(&displays, &workspaces, &config, false, &mut commands);
}

fn read_display_properties_trigger(
    trigger: On<ReadDisplayProperties>,
    mut displays: Query<(&mut Display, Entity, Option<&DockPosition>)>,
    platform: Option<NonSend<Pin<Box<PlatformCallbacks>>>>,
    config: Option<Res<Config>>,
    mut commands: Commands,
) {
    let Ok((mut display, entity, current_dock)) = displays.get_mut(trigger.event().0) else {
        return;
    };
    let display_id = display.id();

    // NSScreen::screen needs to run in the main thread, thus we run it in a NonSend trigger.
    let Some(screens) = platform.map(|platform| NSScreen::screens(platform.main_thread_marker))
    else {
        return;
    };

    let menubar_height = Display::system_menubar_height(display_id);
    if display.raw_menubar_height() != menubar_height {
        display.set_menubar_height(menubar_height);
    }

    let notch = read_screen_property(&screens, display_id, |screen| {
        let insets = screen.safeAreaInsets();
        debug!("notch on display {display_id}: {insets:?}");
        round_px(insets.top)
    });
    if let Some(height) = notch
        && display.notch_height() != height
    {
        display.set_notch_height(height);
    }

    let dock = read_screen_property(&screens, display_id, |screen| {
        let visible_frame = irect_from(screen.visibleFrame());
        display.locate_dock(&visible_frame)
    });
    if let Some(dock) = dock
        && current_dock != Some(&dock)
    {
        debug!("dock on display {display_id}: {:?}", dock);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(dock);
        }
    }

    if let Some(config) = config {
        let height = config.menubar_height();
        if display.menubar_height_override() != height {
            display.set_menubar_height_override(height);
        }
    }
}

use std::collections::HashMap;
use std::time::Duration;

use bevy::app::{App, Plugin, PostUpdate, Update};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Add, Remove};
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{on_message, resource_exists};
use bevy::ecs::system::{Commands, NonSend, Populated, Query, Res, ResMut, Single};
use bevy::math::IRect;
use bevy::prelude::Event as BevyEvent;
use bevy::time::Time;
use bevy::time::common_conditions::on_timer;
use bevy::time::{Timer, TimerMode};
use std::pin::Pin;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    ClickFocusMarker, FocusedMarker, MouseHeldMarker, OpenedFrom, SystemTheme, Timeout, Unmanaged,
    VerifyFocus,
};
use crate::commands::visible_floating_entities;
use crate::config::Config;
use crate::ecs::layout::{Column, DisplayViewports, LayoutStrip};
use crate::ecs::overview::OverviewKeyboard;
use crate::ecs::params::{ActiveDisplay, GlobalState, Windows};
use crate::ecs::scroll::{PageGestureState, PageInFlight};
use crate::ecs::workspace::RestoreFocusMarker;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, LayoutPosition, PendingPositionWrite, PendingSizeVerify,
    Position, RaiseWindow, RepositionMarker, ReshuffleAroundMarker, ResizeMarker, Scrolling,
    SendMessageTrigger, SpawnCommandsExt, StrayFocusEvent, VerifyWindowSize,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::{ProcessSerialNumber, WinID, WorkspaceId};

const REFRESH_WINDOW_CHECK_FREQ_MS: u64 = 1000;
pub(crate) const VERIFY_FOCUS_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a busy application gets to answer the repeated focus request.
const VERIFY_FOCUS_AGAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Gap between deactivating the previous window and activating the next window
/// of the same application without raising. Some apps misbehave if both
/// `SkyLight` focus events arrive back-to-back.
pub(crate) const SAME_APP_FOCUS_DELAY: Duration = Duration::from_millis(20);

/// Pending second half of a same-app `focus_without_raise` switch.
///
/// Kept in ECS state so the 20 ms wait runs via `pump_events`'s timeout clamp
/// instead of `thread::sleep` on the main thread, keeping `CGEventTap` live
/// and allowing clicks, app switches, or newer focus requests to cancel it.
#[derive(Resource, Debug, Clone, Copy)]
pub(crate) struct PendingSameAppFocus {
    entity: Entity,
    window_id: WinID,
    from_window_id: WinID,
    psn: ProcessSerialNumber,
    due: Duration,
}

impl PendingSameAppFocus {
    /// Milliseconds remaining until this activation is due (`0` once elapsed),
    /// rounded up to at least `1` while any sub-millisecond remainder is left
    /// so `pump_events` does not busy-spin.
    #[must_use]
    pub(crate) fn remaining_ms(&self, now: Duration) -> u32 {
        let remaining = self.due.saturating_sub(now);
        u32::try_from(remaining.as_micros().div_ceil(1000)).unwrap_or(u32::MAX)
    }
}

type MouseFocusStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static Scrolling>,
        Has<ActiveWorkspaceMarker>,
        &'static Position,
        Option<&'static RepositionMarker>,
    ),
>;

pub struct TierMemory {
    pub last_managed: Option<Entity>,
    pub last_floating: Option<Entity>,
    /// Whether floating windows on this workspace sit above tiled ones in OS
    /// z-order. Defaults to `true` (floats above tiles).
    pub floating_front: bool,
}

impl Default for TierMemory {
    fn default() -> Self {
        Self {
            last_managed: None,
            last_floating: None,
            floating_front: true,
        }
    }
}

/// Keyed by `WorkspaceId` so toggling on one Space can't reach a window last
/// focused on another. Cleared on entity despawn (`forget`) so recycled
/// Entity IDs can't resolve to the wrong window, and on workspace despawn
/// (`forget_workspace`) to bound the map.
#[derive(Default, Resource)]
pub struct FocusHistory {
    by_workspace: HashMap<WorkspaceId, TierMemory>,
    /// The record count at each managed window's latest focus, so a jump into
    /// a column can return to the window in it that had focus last.
    managed_recency: EntityHashMap<u64>,
    records: u64,
}

impl FocusHistory {
    pub fn record(
        &mut self,
        workspace: WorkspaceId,
        entity: Entity,
        unmanaged: Option<&Unmanaged>,
    ) {
        let slot = self.by_workspace.entry(workspace).or_default();
        match unmanaged {
            None => {
                slot.last_managed = Some(entity);
                self.records += 1;
                self.managed_recency.insert(entity, self.records);
            }
            Some(Unmanaged::Floating) => slot.last_floating = Some(entity),
            Some(_) => {}
        }
    }

    pub fn last_managed(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_managed)
    }

    pub fn last_floating(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_floating)
    }

    pub fn floating_front(&self, workspace: WorkspaceId) -> bool {
        self.by_workspace
            .get(&workspace)
            .is_none_or(|t| t.floating_front)
    }

    pub fn set_floating_front(&mut self, workspace: WorkspaceId, front: bool) {
        self.by_workspace
            .entry(workspace)
            .or_default()
            .floating_front = front;
    }

    pub fn toggle_floating_front(&mut self, workspace: WorkspaceId, desired: Option<bool>) -> bool {
        let slot = self.by_workspace.entry(workspace).or_default();
        slot.floating_front = desired.unwrap_or(!slot.floating_front);
        slot.floating_front
    }

    /// The window in `column` that had focus most recently, or its top window
    /// when none of them has had focus.
    pub fn last_focused_in(&self, column: &Column) -> Option<Entity> {
        column
            .window_iter()
            .filter_map(|entity| Some((entity, *self.managed_recency.get(&entity)?)))
            .max_by_key(|(_, recency)| *recency)
            .map(|(entity, _)| entity)
            .or_else(|| column.top())
    }

    pub fn forget(&mut self, entity: Entity) {
        self.managed_recency.remove(&entity);
        for slot in self.by_workspace.values_mut() {
            if slot.last_managed == Some(entity) {
                slot.last_managed = None;
            }
            if slot.last_floating == Some(entity) {
                slot.last_floating = None;
            }
        }
    }

    pub fn forget_workspace(&mut self, workspace: WorkspaceId) {
        self.by_workspace.remove(&workspace);
    }
}

pub struct FocusEventsPlugin;

#[derive(Message)]
pub(crate) struct PageHapticRequest;

impl Plugin for FocusEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<FocusHistory>();
        app.add_message::<PageHapticRequest>();
        app.add_systems(
            Update,
            (
                detect_focus_rejection.in_set(super::UpdateSet::Events),
                cancel_pending_same_app_focus
                    .in_set(super::UpdateSet::Events)
                    .run_if(resource_exists::<PendingSameAppFocus>)
                    .run_if(on_message::<Event>),
                handle_tab_indicator_click
                    .in_set(super::UpdateSet::Events)
                    .run_if(on_message::<Event>),
                complete_pending_same_app_focus
                    .in_set(super::UpdateSet::Focus)
                    .run_if(resource_exists::<PendingSameAppFocus>),
                fix_window_size_on_focus.in_set(super::UpdateSet::Focus),
                finish_deferred_size_verify.in_set(super::UpdateSet::Focus),
                autocenter_window_on_focus
                    .in_set(super::UpdateSet::Layout)
                    .after(super::layout::layout_strip_changed)
                    .before(super::layout::reshuffle_layout_strip),
            ),
        );
        app.add_systems(
            PostUpdate,
            (
                complete_page_focus
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(|paging: Res<PageGestureState>| paging.in_flight.is_some()),
                play_page_haptic
                    .in_set(super::PostUpdateSet::Ui)
                    .after(complete_page_focus)
                    .run_if(
                        bevy::ecs::schedule::common_conditions::on_message::<PageHapticRequest>,
                    ),
                clear_pending_focus_layout.in_set(super::PostUpdateSet::Bookkeeping),
                mouse_follows_focus.in_set(super::PostUpdateSet::Ui),
                recover_lost_focus
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .run_if(on_timer(Duration::from_millis(
                        REFRESH_WINDOW_CHECK_FREQ_MS,
                    ))),
            ),
        );
        app.add_observer(dim_remove_window_trigger)
            .add_observer(dim_window_trigger)
            .add_observer(maintain_focus_singleton)
            .add_observer(forget_openers)
            .add_observer(maintain_verify_focus_singleton)
            .add_observer(virtual_strip_activated)
            .add_observer(update_tabbed_active_on_focus)
            .add_observer(stray_focus_observer)
            .add_observer(focus_window_trigger)
            .add_observer(promote_floating_layer)
            .add_observer(raise_window_trigger);
    }
}

fn complete_page_focus(
    focused: Query<Entity, Added<FocusedMarker>>,
    mut paging: ResMut<PageGestureState>,
    time: Res<Time>,
    config: Res<Config>,
    mut haptics: MessageWriter<PageHapticRequest>,
) {
    let Some(PageInFlight::AwaitingFocus { target, deadline }) = paging.in_flight else {
        return;
    };
    if focused.iter().any(|entity| entity == target) {
        paging.in_flight = None;
        if config.swipe_gesture_haptics() {
            haptics.write(PageHapticRequest);
        }
    } else if let Some(deadline) = deadline {
        if time.elapsed() >= deadline {
            paging.reset();
        }
    } else {
        paging.in_flight = Some(PageInFlight::AwaitingFocus {
            target,
            deadline: Some(time.elapsed() + VERIFY_FOCUS_TIMEOUT),
        });
    }
}

fn play_page_haptic(
    mut requests: MessageReader<PageHapticRequest>,
    platform: Option<NonSend<Pin<Box<crate::platform::PlatformCallbacks>>>>,
) {
    for _ in requests.read() {
        if let Some(platform) = &platform {
            crate::platform::haptics::page_changed(platform.main_thread_marker);
        }
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use bevy::MinimalPlugins;
    use bevy::ecs::message::{MessageCursor, Messages};

    #[test]
    fn delayed_page_confirmation_requests_one_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::from_secs(1)),
            });
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_some()
        );

        app.world_mut().entity_mut(target).insert(FocusedMarker);
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            1
        );
        app.update();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }

    #[test]
    fn timed_out_page_confirmation_requests_no_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::ZERO),
            });
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }
}

#[derive(BevyEvent)]
pub(super) struct FocusWindow {
    pub entity: Entity,
    pub raise: bool,
}

/// Marks a workspace's floating layer as in front after a floating window is
/// deliberately raised (click, Cmd-Tab, `focus unmanaged`, `raise floating`).
#[derive(BevyEvent)]
pub(crate) struct PromoteFloatingLayer(pub(crate) Option<WorkspaceId>);

/// Protects command focus until its pending layout has queued movement targets.
#[derive(Component)]
pub(super) struct PendingFocusLayout;

fn clear_pending_focus_layout(
    pending: Populated<Entity, (With<PendingFocusLayout>, Without<ReshuffleAroundMarker>)>,
    mut commands: Commands,
) {
    for entity in pending {
        commands.entity(entity).try_remove::<PendingFocusLayout>();
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn maintain_focus_singleton(
    trigger: On<Add<FocusedMarker>>,
    windows: Query<Entity, (With<Window>, With<FocusedMarker>)>,
    restore_guards: Query<(Entity, &RestoreFocusMarker)>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    let focused_entity = trigger.event().entity;

    for entity in windows {
        if entity != focused_entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!("window {entity} lost focus.");
            entity_commands.try_remove::<FocusedMarker>();
        }
    }

    for (guard_entity, guard) in &restore_guards {
        if guard.entity != focused_entity
            && let Ok(mut entity_commands) = commands.get_entity(guard_entity)
        {
            entity_commands.try_despawn();
        }
    }

    // Check if the reshuffle was caused by a keyboard switch or mouse move.
    // Skip reshuffle if caused by mouse - because then it won't center.
    if config.ffm_flag().is_none() {
        config.set_skip_reshuffle(false);
        commands
            .entity(focused_entity)
            .try_insert(PendingFocusLayout);
    }
    config.set_ffm_flag(None);
}

/// Focus reaching another column of a strip forgets where that strip's windows
/// were opened from, as niri does.
fn forget_openers(
    trigger: On<Add<FocusedMarker>>,
    openers: Populated<Entity, With<OpenedFrom>>,
    workspaces: Query<&LayoutStrip>,
    mut commands: Commands,
) {
    let focused = trigger.event().entity;
    let Some(strip) = workspaces.iter().find(|strip| strip.contains(focused)) else {
        return;
    };
    let column = strip.index_of(focused).ok();
    for entity in &openers {
        if strip.contains(entity)
            && strip.index_of(entity).ok() != column
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<OpenedFrom>();
        }
    }
}

/// Whether two windows are members of one native tab group: the app shows one
/// of them at a time, and focusing any of them can leave the focus on the one
/// the app decided to show.
///
/// The strip knows the ones it has already grouped. The rest are recognised the
/// same way [`super::systems::detect_tabbed_windows`] recognises them in the
/// first place: same app, same frame.
fn shares_a_tab_group(
    workspaces: &Query<(Entity, &mut LayoutStrip)>,
    windows: &Windows,
    target: Entity,
    actual: Entity,
) -> bool {
    if workspaces.iter().any(|(_, strip)| {
        strip
            .tab_group(target)
            .is_some_and(|group| group.contains(&actual))
    }) {
        return true;
    }

    let (Some(target_app), Some(actual_app)) = (windows.parent(target), windows.parent(actual))
    else {
        return false;
    };
    if target_app != actual_app {
        return false;
    }

    windows
        .frame(target)
        .zip(windows.frame(actual))
        .is_some_and(|(target_frame, actual_frame)| {
            target_frame.min.chebyshev_distance(actual_frame.min) <= 1
                && target_frame.size().chebyshev_distance(actual_frame.size()) <= 1
        })
}

fn verify_window_size_from_ax(
    window: &mut Window,
    expected: crate::manager::Size,
    resizing: bool,
    unmanaged: Option<&Unmanaged>,
) -> Option<crate::manager::Size> {
    if resizing || matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
        return None;
    }
    let frame = window.update_frame().ok()?;
    (frame.size() != expected).then(|| {
        debug!("fixing window {} size!", window.id());
        frame.size()
    })
}

type FocusSizeCheckWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        &'static mut Bounds,
        Has<ResizeMarker>,
        Has<PendingPositionWrite>,
        Option<&'static Unmanaged>,
    ),
>;

#[instrument(level = Level::DEBUG, skip_all, fields(focused))]
pub(super) fn fix_window_size_on_focus(
    // Keep `Has<VerifyWindowSize>` in the item instead of `With<VerifyWindowSize>`
    // in the filter: if `Single` skips ordinary focus ticks, Bevy leaves this
    // system's `last_run` tick behind and an old `Added<FocusedMarker>` would
    // retroactively match as soon as `DisplayChanged` attaches `VerifyWindowSize`.
    focused: Single<(Entity, Has<VerifyWindowSize>), Added<FocusedMarker>>,
    mut windows: FocusSizeCheckWindows,
    mut commands: Commands,
) {
    let (entity, verify_size) = *focused;
    if !verify_size {
        return;
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<VerifyWindowSize>();
    }
    let Ok((mut window, mut bounds, resizing, writing, unmanaged)) = windows.get_mut(entity) else {
        return;
    };
    if resizing || matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
        return;
    }
    if writing {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(PendingSizeVerify);
        }
        return;
    }
    if let Some(size) = verify_window_size_from_ax(&mut window, bounds.0, resizing, unmanaged) {
        bounds.0 = size;
    }
}

type DeferredSizeChecks<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Bounds,
        Has<ResizeMarker>,
        Option<&'static Unmanaged>,
    ),
    (With<PendingSizeVerify>, Without<PendingPositionWrite>),
>;

/// Completes [`VerifyWindowSize`] checks deferred by [`fix_window_size_on_focus`]
/// once the window's pending position write has landed.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn finish_deferred_size_verify(mut windows: DeferredSizeChecks, mut commands: Commands) {
    for (entity, mut window, mut bounds, resizing, unmanaged) in &mut windows {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<PendingSizeVerify>();
        }
        if let Some(size) = verify_window_size_from_ax(&mut window, bounds.0, resizing, unmanaged) {
            bounds.0 = size;
        }
    }
}

fn cancel_other_verify_focus(
    target: Entity,
    verifying: &Query<Entity, With<VerifyFocus>>,
    commands: &mut Commands,
) {
    for entity in verifying {
        if entity != target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<(Timeout, VerifyFocus)>();
        }
    }
}

/// Ensures at most one window entity carries [`VerifyFocus`] at any time, so
/// rapid focus switching cancels verification on intermediate windows.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn maintain_verify_focus_singleton(
    trigger: On<Add<VerifyFocus>>,
    verifying: Query<Entity, With<VerifyFocus>>,
    mut commands: Commands,
) {
    cancel_other_verify_focus(trigger.event().entity, &verifying, &mut commands);
}

#[instrument(level = Level::DEBUG, skip_all)]
fn detect_focus_rejection(
    mut pending: Populated<(Entity, &Window, &ChildOf, &mut Timeout, &mut VerifyFocus)>,
    apps: Query<&Application>,
    mut workspaces: Query<(Entity, &mut LayoutStrip)>,
    windows: Windows,
    mut commands: Commands,
) {
    for (target_entity, target_window, child_of, mut timeout, mut verify) in &mut pending {
        if !timeout.timer.is_finished() {
            continue;
        }
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        // Only treat as a rejection if the target window's application is
        // currently frontmost and reports a different window of the same app
        // as focused.
        if !app.is_frontmost() {
            continue;
        }
        let Ok(actual_window_id) = app.focused_window_id() else {
            continue;
        };
        if actual_window_id == target_window.id() {
            continue;
        }
        let Some((actual_window, actual_entity, actual_parent)) =
            windows.find_parent(actual_window_id)
        else {
            continue;
        };
        if actual_parent != child_of.parent() {
            continue;
        }
        // If focus in the ECS world has already moved to a third window (neither
        // `target_entity` nor `actual_entity`), do not treat it as a rejection.
        if windows
            .focused()
            .is_some_and(|(_, focused)| focused != target_entity && focused != actual_entity)
        {
            continue;
        }

        // Native tabs share one slot: asking for a background tab makes the app
        // select it, and the focus notification names whichever tab of the group
        // the app ended up showing. That is the app doing what was asked, not
        // refusing it — floating the window here is how a tabbed terminal ends up
        // scattered across the layout as windows nothing tiles.
        if shares_a_tab_group(&workspaces, &windows, target_entity, actual_entity) {
            debug!(
                "focus landed on tab sibling {actual_entity} of {target_entity}; not a rejection.",
            );
            continue;
        }

        // A busy application, such as a browser playing video, can take longer
        // than the first wait to act on the request, and then still reports the
        // window it had focused before. Ask once more and wait longer, so only
        // an application that keeps refusing gets its window floated.
        if !verify.asked_again {
            debug!(
                "app focused window {} instead of {}; asking again.",
                actual_window.id(),
                target_window.id(),
            );
            verify.asked_again = true;
            timeout.timer = Timer::new(VERIFY_FOCUS_AGAIN_TIMEOUT, TimerMode::Once);
            commands.focus_entity(target_entity, true);
            continue;
        }

        info!(
            "focus rejection detected: requested window {} ({target_entity}), app focused window {} ({actual_entity}) instead; floating {target_entity}.",
            target_window.id(),
            actual_window.id(),
        );
        if let Ok(mut entity_commands) = commands.get_entity(target_entity) {
            entity_commands
                .try_remove::<(Timeout, VerifyFocus)>()
                .try_insert(Unmanaged::Floating);
        }
        for (_, mut strip) in &mut workspaces {
            if strip.contains(target_entity) {
                strip.remove(target_entity);
            }
        }
        commands.focus_entity(actual_entity, false);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn autocenter_window_on_focus(
    focused: Single<Entity, Added<FocusedMarker>>,
    mouse_held: Query<(), With<MouseHeldMarker>>,
    restored: Query<&RestoreFocusMarker>,
    global_state: GlobalState,
    active_display: ActiveDisplay,
    mut commands: Commands,
) {
    let entity = *focused;

    // Skip auto-centering when this focus came from a workspace restore, since
    // the strip is already at its saved origin. window_focused_trigger and
    // timeout_ticker are responsible for clearing the marker.
    if restored.iter().any(|marker| marker.entity == entity) {
        return;
    }

    if global_state.skip_reshuffle() || global_state.initializing() || !mouse_held.is_empty() {
        return;
    }
    if active_display.active_strip().tabbed(entity) {
        return;
    }
    commands.reshuffle_around(entity);
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
#[allow(clippy::too_many_arguments)]
fn mouse_follows_focus(
    focused: Single<Entity, Added<FocusedMarker>>,
    windows: Windows,
    global_state: GlobalState,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    displays: Query<&Display>,
    workspaces: MouseFocusStrips,
    restored: Query<&RestoreFocusMarker>,
    clicked: Query<(Entity, &ClickFocusMarker)>,
    overview: OverviewKeyboard,
    mut commands: Commands,
) {
    let entity = *focused;
    let mut click_focused = false;
    for (marker_entity, marker) in &clicked {
        if marker.0 == entity {
            click_focused = true;
        }
        if let Ok(mut entity_commands) = commands.get_entity(marker_entity) {
            entity_commands.try_despawn();
        }
    }
    let Some(window) = windows.get(entity) else {
        return;
    };
    if click_focused {
        debug!("Suppressing center mouse after a click");
        return;
    }
    if !config.mouse_follows_focus()
        || global_state.skip_reshuffle()
        || overview.holds_key_focus()
        || global_state.ffm_flag().is_some_and(|id| id == window.id())
    {
        return;
    }
    if workspaces
        .iter()
        .find_map(|(_, _, scrolling, active, _, _)| if active { scrolling } else { None })
        .is_some_and(|scrolling| scrolling.is_user_swiping)
    {
        debug!("Suppressing center mouse due to a swipe");
        return;
    }

    trace!(
        "window {}, skip_reshuffle {}, ffm flag {:?}.",
        window.id(),
        global_state.skip_reshuffle(),
        global_state.ffm_flag()
    );
    if let Some(frame) = windows.moving_frame(entity)
        && let Some((_, child, _, _, position, reposition)) = workspaces
            .into_iter()
            .find(|(strip, _, _, _, _, _)| strip.contains(entity))
        && let Ok(display) = displays.get(child.parent())
    {
        // Project the window's slot onto the strip destination when the window
        // does not carry its own auto-center target (workspace restore or
        // auto-center disabled), since the strip moves before its members are
        // laid out on a following tick.
        let frame = if (restored.iter().any(|marker| marker.entity == entity)
            || !config.auto_center())
            && let Some(layout) = windows.layout_position(entity)
        {
            let origin = layout.0 + reposition.map_or(position.0, |target| target.0);
            IRect::from_corners(origin, origin + frame.size())
        } else {
            frame
        };
        let visible = display.bounds().intersect(frame);
        if visible.size().length_squared() > 5000 {
            let origin = visible.center();
            debug!("centering on {} {origin}", window.id());
            window_manager.warp_mouse(origin);
        }
    }
}

fn dim_window_trigger(
    trigger: On<Add<FocusedMarker>>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
) {
    let Some(window) = windows.get(trigger.event().entity) else {
        return;
    };

    let dark = theme.is_some_and(|theme| theme.is_dark);
    if config.window_dim_ratio(dark).is_some() {
        window_manager.dim_windows(&[window.id()], 0.0);
    }
}

fn dim_remove_window_trigger(
    trigger: On<Remove<FocusedMarker>>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
) {
    let Some((window, _, None)) = windows.get_managed(trigger.event().entity) else {
        return;
    };

    let same_display = active_display
        .active_strip()
        .contains(trigger.event().entity);
    if !same_display {
        // Do not dim the window loosing focus on another display.
        return;
    }

    let dark = theme.is_some_and(|theme| theme.is_dark);
    if let Some(dim_ratio) = config.window_dim_ratio(dark) {
        window_manager.dim_windows(&[window.id()], dim_ratio);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn virtual_strip_activated(
    trigger: On<Add<FocusedMarker>>,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut commands: Commands,
) {
    let owner_strip = workspaces.into_iter().find_map(|(entity, strip, active)| {
        (strip.contains(trigger.entity) && !active).then_some(entity)
    });
    if let Some(entity) = owner_strip
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

/// Marks a newly-focused tabbed-display member as its group's active tab.
/// Observes `FocusedMarker` rather than `WindowFocused` so it fires without
/// waiting for the OS round-trip.
#[allow(clippy::needless_pass_by_value)]
fn update_tabbed_active_on_focus(
    trigger: On<Add<FocusedMarker>>,
    mut workspaces: Query<&mut LayoutStrip>,
    mut positions: Query<&mut LayoutPosition>,
) {
    let entity = trigger.entity;
    for mut strip in &mut workspaces {
        // Check via `&self` first so untouched strips aren't marked changed.
        if strip.is_parked_tab(entity) && strip.set_active_tab(entity) {
            // All members share one `LayoutPosition`, so a tab switch alone
            // changes nothing and `position_layout_windows` (gated on
            // `Changed<LayoutPosition>`) wouldn't swap the tabs, e.g. when a
            // `ManualStripOffset` pins the strip. Force the mark.
            if let Ok(index) = strip.index_of(entity)
                && let Ok(column) = strip.get(index)
            {
                for member in column.window_iter() {
                    if let Ok(mut layout_position) = positions.get_mut(member) {
                        layout_position.set_changed();
                    }
                }
            }
        }
    }
}

/// Focuses the tab clicked in the tab indicator
/// (`Event::TabIndicatorClicked`), keeping the pointer in place like a normal
/// window click.
fn handle_tab_indicator_click(
    mut messages: MessageReader<Event>,
    windows: Windows,
    stale_markers: super::mouse::StaleClickMarkers,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::TabIndicatorClicked { window_id } = &event else {
            continue;
        };
        let Some((_, entity)) = windows.find(*window_id) else {
            continue;
        };
        let focused_changed = windows
            .focused()
            .is_none_or(|(_, focused)| focused != entity);
        super::mouse::replace_click_markers(&stale_markers, entity, focused_changed, &mut commands);
        commands.focus_entity(entity, true);
    }
}

#[allow(clippy::too_many_arguments)]
fn focus_window_trigger(
    trigger: On<FocusWindow>,
    windows: Windows,
    apps: Query<&Application>,
    verifying: Query<Entity, With<VerifyFocus>>,
    pending: Option<ResMut<PendingSameAppFocus>>,
    time: Res<Time>,
    overview: OverviewKeyboard,
    mut commands: Commands,
) {
    let FocusWindow { entity, raise } = *trigger.event();
    cancel_other_verify_focus(entity, &verifying, &mut commands);
    if overview.holds_key_focus() {
        // Keep the overview panel as macOS key window while rearranging or
        // running scripts behind the overview; ECS `FocusedMarker` still
        // updates and closing the overview restores real key focus.
        if pending.is_some() {
            commands.remove_resource::<PendingSameAppFocus>();
        }
        return;
    }
    let Some(window) = windows.get(entity) else {
        return;
    };
    let Some(psn) = windows.psn_of(entity, &apps) else {
        return;
    };
    if !raise
        && let Some((focused_window, focused_entity)) = windows.focused()
        && let Some(focused_psn) = windows.psn_of(focused_entity, &apps)
    {
        if focused_psn == psn && focused_window.id() != window.id() {
            // If we already deactivated a window of this app and are still
            // waiting out the delay, redirect the pending activation instead
            // of posting a bogus deactivate for an unactivated intermediate
            // window.
            if let Some(mut pending) = pending.filter(|p| p.psn == psn) {
                pending.entity = entity;
                pending.window_id = window.id();
            } else {
                focused_window.deactivate_window(focused_psn);
                commands.insert_resource(PendingSameAppFocus {
                    entity,
                    window_id: window.id(),
                    from_window_id: focused_window.id(),
                    psn,
                    due: time.elapsed() + SAME_APP_FOCUS_DELAY,
                });
            }
            return;
        }
        // Re-focusing the same target while its delayed activation is still
        // pending keeps the remaining gap after deactivate.
        if pending.as_ref().is_some_and(|p| p.entity == entity) {
            return;
        }
        if pending.is_some() {
            commands.remove_resource::<PendingSameAppFocus>();
        }
        window.focus_without_raise(psn, false);
    } else {
        if pending.is_some() {
            commands.remove_resource::<PendingSameAppFocus>();
        }
        window.focus_with_raise(psn);
        if matches!(
            windows.get_managed(entity),
            Some((_, _, Some(Unmanaged::Floating)))
        ) {
            commands.trigger(PromoteFloatingLayer(None));
        }
    }
}

fn cancel_pending_same_app_focus(
    mut messages: MessageReader<Event>,
    pending: Res<PendingSameAppFocus>,
    windows: Windows,
    apps: Query<&Application>,
    mut commands: Commands,
) {
    let should_cancel = messages.read().any(|event| match event {
        Event::MouseDown { .. } => true,
        Event::ApplicationFrontSwitched { psn } => *psn != pending.psn,
        Event::WindowDestroyed {
            window_id,
            source: crate::events::DestroySource::Accessibility,
        } => *window_id == pending.window_id,
        Event::WindowFocused { window_id }
            if *window_id != pending.from_window_id && *window_id != pending.window_id =>
        {
            windows
                .find(*window_id)
                .and_then(|(_, entity)| windows.psn_of(entity, &apps))
                .is_some_and(|psn| psn == pending.psn)
        }
        _ => false,
    });
    if should_cancel {
        debug!(
            "cancelling pending same-app focus for window {}",
            pending.window_id
        );
        commands.remove_resource::<PendingSameAppFocus>();
    }
}

fn complete_pending_same_app_focus(
    pending: Res<PendingSameAppFocus>,
    time: Res<Time>,
    windows: Windows,
    overview: OverviewKeyboard,
    mut commands: Commands,
) {
    if time.elapsed() < pending.due {
        return;
    }
    commands.remove_resource::<PendingSameAppFocus>();
    if overview.holds_key_focus() {
        return;
    }
    if let Some((window, _, unmanaged)) = windows.get_managed(pending.entity)
        && !matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden))
    {
        window.focus_without_raise(pending.psn, true);
    }
}

fn promote_floating_layer(
    trigger: On<PromoteFloatingLayer>,
    mut focus_history: ResMut<FocusHistory>,
    active_strip: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
) {
    let Some(workspace_id) = trigger
        .event()
        .0
        .or_else(|| active_strip.single().ok().map(LayoutStrip::id))
    else {
        return;
    };
    if !focus_history.floating_front(workspace_id) {
        focus_history.set_floating_front(workspace_id, true);
    }
}

type ActiveStripPlacement<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static ChildOf,
    ),
    With<ActiveWorkspaceMarker>,
>;

fn raise_window_trigger(
    trigger: On<RaiseWindow>,
    windows: Windows,
    active_strip: ActiveStripPlacement,
    displays: DisplayViewports,
    focus_history: Res<FocusHistory>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
) {
    let RaiseWindow { entity, with_strip } = *trigger.event();

    let Some(window) = windows.get(entity) else {
        return;
    };

    if with_strip
        && let Ok((strip, strip_position, strip_reposition, child)) = active_strip.single()
    {
        let strip_target = strip_reposition.map_or(strip_position.0, |target| target.0);
        if let Some((display_bounds, viewport)) =
            displays.bounds_and_viewport(child.parent(), &config)
        {
            // Project each window's frame from the strip's target origin +
            // `LayoutPosition` rather than reading its `Position`: when a
            // virtual workspace is shown in `UpdateSet::Workspace`, window
            // `Position`s are still parked until `UpdateSet::Layout` runs.
            strip
                .window_iter()
                .filter(|&member| member != entity && !strip.is_parked_tab(member))
                .filter_map(|member| {
                    let win = windows.get(member)?;
                    let layout_pos = windows.layout_position(member)?.0;
                    let size = windows.moving_frame(member)?.size();
                    let origin = strip_target + layout_pos;
                    let frame = IRect::from_corners(origin, origin + size);
                    (viewport.intersect(frame).width() > 50).then_some(win)
                })
                .for_each(|win| win.raise_without_focus());

            // Raising the strip buried the floats, which a workspace switch would
            // otherwise leave behind every tile. They go back over the other
            // tiles, still under the focused window, unless the workspace has
            // sent them behind on purpose.
            let workspace_id = strip.id();
            if focus_history.floating_front(workspace_id) {
                visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
                    .into_iter()
                    .filter(|&float| float != entity && !strip.contains(float))
                    .filter_map(|float| windows.get(float))
                    .for_each(|win| win.raise_without_focus());
            }
        }
    }

    // Raise the focused window last, because raised windows get OS focus events.
    window.raise_without_focus();
}

#[instrument(level = Level::DEBUG, skip_all)]
fn recover_lost_focus(
    windows: Windows,
    active_workspace: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    mut commands: Commands,
) {
    if windows.focused().is_some() {
        return;
    }
    if let Ok(strip) = active_workspace
        .single()
        .inspect_err(|err| error!("Unable to get current workspace: {err}"))
        && let Some(entity) = strip.first()
    {
        error!("Lost focus marker, recovering!");
        commands.focus_entity(entity, false);
    }
}

pub(super) fn stray_focus_observer(
    trigger: On<Add<Window>>,
    focus_events: Populated<(Entity, &StrayFocusEvent)>,
    windows: Windows,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    let Some(window_id) = windows.get(entity).map(|window| window.id()) else {
        return;
    };

    focus_events
        .iter()
        .filter(|(_, stray_focus)| stray_focus.0 == window_id)
        .for_each(|(timeout_entity, _)| {
            debug!("Re-queueing lost focus event for window id {window_id}.");
            commands.trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
            if let Ok(mut entity_commands) = commands.get_entity(timeout_entity) {
                entity_commands.try_despawn();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::MockWindowApi;
    use crate::manager::app::MockApplicationApi;
    use crate::platform::WinID;
    use bevy::ecs::world::World;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};

    fn spawn_app(world: &mut World, frontmost: bool, focused_id: WinID) -> Entity {
        let mut api = MockApplicationApi::new();
        api.expect_is_frontmost().returning(move || frontmost);
        api.expect_focused_window_id()
            .returning(move || Ok(focused_id));
        world.spawn(Application::new(Box::new(api))).id()
    }

    /// An app whose focused window the test can change between frames.
    fn spawn_app_with_focus(world: &mut World, focused_id: Arc<AtomicI32>) -> Entity {
        let mut api = MockApplicationApi::new();
        api.expect_is_frontmost().returning(|| true);
        api.expect_focused_window_id()
            .returning(move || Ok(focused_id.load(Ordering::SeqCst)));
        world.spawn(Application::new(Box::new(api))).id()
    }

    /// Lets the verify timer run out again, as the next frames would.
    fn expire_verify_timer(world: &mut World, entity: Entity) {
        let mut timeout = world.get_mut::<Timeout>(entity).expect("verify timer");
        let remaining = timeout.timer.remaining();
        timeout.timer.tick(remaining);
    }

    /// Two windows of one app side by side in a strip, the target asked for focus.
    fn two_columns_verifying(world: &mut World, app: Entity) -> (Entity, Entity) {
        let target = spawn_window(world, app, 1);
        let actual = spawn_window(world, app, 2);
        // Move actual so it does not share a frame with target (not a tab group).
        world
            .entity_mut(actual)
            .insert(Position(bevy::math::IVec2::new(800, 0)));
        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip.append(actual);
        world.spawn(strip);
        world.entity_mut(target).insert((
            FocusedMarker,
            VerifyFocus::default(),
            expired_verify_timeout(),
        ));
        (target, actual)
    }

    fn in_strip(world: &mut World, entity: Entity) -> bool {
        let mut strips = world.query::<&LayoutStrip>();
        strips.single(world).expect("one strip").contains(entity)
    }

    fn spawn_window(world: &mut World, app: Entity, id: WinID) -> Entity {
        let mut api = MockWindowApi::new();
        api.expect_id().returning(move || id);
        world
            .spawn((
                Window::new(Box::new(api)),
                Position(bevy::math::IVec2::ZERO),
                Bounds(bevy::math::IVec2::new(800, 600)),
                ChildOf(app),
            ))
            .id()
    }

    fn expired_verify_timeout() -> Timeout {
        let mut timeout = Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_TIMEOUT);
        timeout.timer.tick(VERIFY_FOCUS_TIMEOUT);
        timeout
    }

    #[test]
    fn record_and_read_per_tier() {
        let mut world = World::new();
        let managed = world.spawn(()).id();
        let floating = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, managed, None);
        history.record(1, floating, Some(&Unmanaged::Floating));

        assert_eq!(history.last_managed(1), Some(managed));
        assert_eq!(history.last_floating(1), Some(floating));
    }

    #[test]
    fn record_ignores_minimized_and_hidden() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, Some(&Unmanaged::Minimized));
        history.record(1, entity, Some(&Unmanaged::Hidden));

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(1), None);
    }

    #[test]
    fn per_workspace_isolation() {
        let mut world = World::new();
        let a = world.spawn(()).id();
        let b = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, a, None);
        history.record(2, b, None);

        assert_eq!(history.last_managed(1), Some(a));
        assert_eq!(history.last_managed(2), Some(b));
    }

    #[test]
    fn forget_clears_entity_across_workspaces() {
        let mut world = World::new();
        let target = world.spawn(()).id();
        let other = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, target, None);
        history.record(2, target, Some(&Unmanaged::Floating));
        history.record(2, other, None);

        history.forget(target);

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(2), None);
        assert_eq!(history.last_managed(2), Some(other));
    }

    #[test]
    fn last_focused_in_prefers_the_most_recent_window_then_the_top() {
        use crate::ecs::layout::StackItem;

        let mut world = World::new();
        let top = world.spawn(()).id();
        let bottom = world.spawn(()).id();
        let column = Column::Stack(vec![StackItem::Single(top), StackItem::Single(bottom)]);
        let mut history = FocusHistory::default();

        assert_eq!(history.last_focused_in(&column), Some(top));

        history.record(1, top, None);
        history.record(2, bottom, None);
        assert_eq!(history.last_focused_in(&column), Some(bottom));

        history.record(1, top, Some(&Unmanaged::Floating));
        assert_eq!(
            history.last_focused_in(&column),
            Some(bottom),
            "focus while floating does not count as focus in the column"
        );

        history.forget(bottom);
        assert_eq!(history.last_focused_in(&column), Some(top));
    }

    #[test]
    fn application_exit_forgets_its_windows() {
        use crate::ecs::BProcess;
        use crate::events::Event;
        use crate::manager::Window;
        use crate::tests::{TEST_WORKSPACE_ID, TestHarness};

        let mut harness = TestHarness::new().with_windows(1);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        let world = harness.world();
        let window = world
            .query_filtered::<Entity, With<Window>>()
            .single(world)
            .expect("one window");
        world
            .resource_mut::<FocusHistory>()
            .record(TEST_WORKSPACE_ID, window, None);
        let psn = world
            .query::<&BProcess>()
            .single(world)
            .expect("one process")
            .0
            .psn();

        world.write_message(Event::ApplicationTerminated { psn });
        harness.advance(Duration::from_millis(100));

        let world = harness.world();
        assert!(world.get_entity(window).is_err(), "the window is despawned");
        let history = world.resource::<FocusHistory>();
        assert_eq!(history.last_managed(TEST_WORKSPACE_ID), None);
        assert!(history.managed_recency.is_empty());
    }

    #[test]
    fn forget_workspace_drops_entry() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, None);
        history.forget_workspace(1);

        assert_eq!(history.last_managed(1), None);
    }

    /// Native tabs share a slot: the app answering with a sibling of the tab
    /// group is it doing what was asked, so the requested window must keep its
    /// place in the layout.
    #[test]
    fn focus_landing_on_a_tab_sibling_is_not_a_rejection() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let target = spawn_window(&mut world, app, 1);
        let sibling = spawn_window(&mut world, app, 2);

        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip
            .convert_to_tabs(target, sibling)
            .expect("target is in the strip");
        world.spawn(strip);

        world.entity_mut(target).insert((
            FocusedMarker,
            VerifyFocus::default(),
            expired_verify_timeout(),
        ));

        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);

        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "a tab sibling taking the focus must not float the requested tab"
        );
        let mut strips = world.query::<&LayoutStrip>();
        assert!(
            strips.single(&world).expect("one strip").contains(target),
            "and must not take it out of the layout"
        );
    }

    /// An app that is still busy when the first wait ends reports the window it
    /// had focused before. That is not a refusal yet: the request is repeated
    /// and the window keeps its place in the layout.
    #[test]
    fn a_slow_app_is_asked_again_instead_of_floating_the_window() {
        let mut world = World::new();
        let asked = Arc::new(AtomicI32::new(0));
        let counter = asked.clone();
        world.add_observer(move |trigger: On<FocusWindow>| {
            assert!(trigger.event().raise);
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);

        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);

        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
        assert_eq!(asked.load(Ordering::SeqCst), 1, "focus is requested again");
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again)
        );
        let timeout = world.get::<Timeout>(target).expect("still verifying");
        assert_eq!(timeout.timer.remaining(), VERIFY_FOCUS_AGAIN_TIMEOUT);
    }

    /// The case from the field: a browser playing video answers late, then
    /// focuses the requested window. It must stay tiled.
    #[test]
    fn a_slow_app_that_answers_late_keeps_the_window_tiled() {
        let mut world = World::new();
        let focused = Arc::new(AtomicI32::new(2));
        let app = spawn_app_with_focus(&mut world, focused.clone());
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);
        focused.store(1, Ordering::SeqCst);
        expire_verify_timer(&mut world, target);
        _ = world.run_system(system_id);

        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
    }

    /// Runs the detector and the timer system in their production order, one
    /// frame after `ms` milliseconds.
    fn run_frame(world: &mut World, schedule: &mut bevy::ecs::schedule::Schedule, ms: u64) {
        world
            .resource_mut::<bevy::time::Time>()
            .advance_by(Duration::from_millis(ms));
        schedule.run(world);
    }

    fn verify_schedule(world: &mut World) -> bevy::ecs::schedule::Schedule {
        world.insert_resource(bevy::time::Time::<()>::default());
        world.add_observer(|_: On<FocusWindow>| {});
        let mut schedule = bevy::ecs::schedule::Schedule::default();
        schedule.add_systems(
            (
                detect_focus_rejection,
                super::super::systems::timeout_ticker,
            )
                .chain(),
        );
        schedule
    }

    fn arm_fresh_verify(world: &mut World, target: Entity) {
        world.entity_mut(target).insert((
            VerifyFocus::default(),
            Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_TIMEOUT),
        ));
    }

    /// With the real timer system, the repeated request keeps the verification
    /// alive through the retry frame, and a late answer ends it cleanly.
    #[test]
    fn a_late_answer_ends_the_verification_with_the_timer_system() {
        let mut world = World::new();
        let focused = Arc::new(AtomicI32::new(2));
        let app = spawn_app_with_focus(&mut world, focused.clone());
        let (target, _) = two_columns_verifying(&mut world, app);
        arm_fresh_verify(&mut world, target);
        let mut schedule = verify_schedule(&mut world);

        run_frame(&mut world, &mut schedule, 350);
        run_frame(&mut world, &mut schedule, 16);
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again),
            "the retry frame must not expire the verification"
        );

        focused.store(1, Ordering::SeqCst);
        run_frame(&mut world, &mut schedule, 1100);
        run_frame(&mut world, &mut schedule, 16);

        assert!(
            world.get_entity(target).is_ok(),
            "the window entity survives"
        );
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
    }

    /// With the real timer system, an app that keeps refusing gets the window
    /// floated after the second wait, and the verification is cleared.
    #[test]
    fn a_repeated_refusal_floats_the_window_with_the_timer_system() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        arm_fresh_verify(&mut world, target);
        let mut schedule = verify_schedule(&mut world);

        run_frame(&mut world, &mut schedule, 350);
        run_frame(&mut world, &mut schedule, 16);
        run_frame(&mut world, &mut schedule, 500);
        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "the second wait has not ended yet"
        );
        run_frame(&mut world, &mut schedule, 600);
        run_frame(&mut world, &mut schedule, 16);

        assert!(matches!(
            world.get::<Unmanaged>(target),
            Some(Unmanaged::Floating)
        ));
        assert!(!in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
    }

    /// A new focus request on the same window replaces the old verification,
    /// so the retry flag from an earlier request does not carry over.
    #[test]
    fn a_new_request_starts_a_fresh_verification() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again)
        );

        let rearm = world.register_system(move |mut commands: Commands| {
            crate::commands::focus_with_verification(target, None, None, &mut commands);
        });
        world.add_observer(|_: On<FocusWindow>| {});
        _ = world.run_system(rearm);

        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| !v.asked_again)
        );
        let timeout = world.get::<Timeout>(target).expect("verifying");
        assert_eq!(timeout.timer.remaining(), VERIFY_FOCUS_TIMEOUT);
    }

    #[test]
    fn focus_rejection_floats_target_and_clears_verify_focus() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);
        expire_verify_timer(&mut world, target);
        _ = world.run_system(system_id);

        assert!(
            world
                .get::<Unmanaged>(target)
                .is_some_and(|u| matches!(u, Unmanaged::Floating))
        );
        assert!(!in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
    }

    #[test]
    fn rapid_switching_cancels_verify_focus_on_previous_window() {
        let mut world = World::new();
        world.add_observer(maintain_verify_focus_singleton);

        let app = spawn_app(&mut world, true, 2);
        let first = spawn_window(&mut world, app, 1);
        let second = spawn_window(&mut world, app, 2);

        world
            .entity_mut(first)
            .insert((VerifyFocus::default(), expired_verify_timeout()));
        world
            .entity_mut(second)
            .insert((VerifyFocus::default(), expired_verify_timeout()));
        world.flush();

        assert!(
            world.get::<VerifyFocus>(first).is_none(),
            "arming VerifyFocus on a new window must cancel it on the previous window"
        );
        assert!(world.get::<Timeout>(first).is_none());
        assert!(world.get::<VerifyFocus>(second).is_some());
    }

    #[test]
    fn fix_window_size_on_focus_does_not_mark_bounds_changed_when_size_matches() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 1);
        let mut api = MockWindowApi::new();
        api.expect_id().return_const(1);
        api.expect_update_frame()
            .returning(|| Ok(IRect::new(0, 0, 800, 600)));
        let target = world
            .spawn((
                Window::new(Box::new(api)),
                Position(bevy::math::IVec2::ZERO),
                Bounds(bevy::math::IVec2::new(800, 600)),
                ChildOf(app),
            ))
            .id();
        let initial_size = world.get::<Bounds>(target).unwrap().0;
        let system_id = world.register_system(fix_window_size_on_focus);

        // Advance world change tick past spawn so `Bounds` starts unchanged.
        world.clear_trackers();
        world
            .entity_mut(target)
            .insert((FocusedMarker, VerifyWindowSize));
        let changed_before = world
            .query_filtered::<Entity, bevy::ecs::query::Changed<Bounds>>()
            .iter(&world)
            .count();
        assert_eq!(changed_before, 0);

        _ = world.run_system(system_id);

        assert_eq!(world.get::<Bounds>(target).unwrap().0, initial_size);
        assert!(world.get::<VerifyWindowSize>(target).is_none());
        let changed_after = world
            .query_filtered::<Entity, bevy::ecs::query::Changed<Bounds>>()
            .iter(&world)
            .count();
        assert_eq!(
            changed_after, 0,
            "matching AX size must not mark Bounds as Changed"
        );
    }

    #[test]
    fn focus_history_floating_front_defaults_toggles_and_clears_on_forget_workspace() {
        let mut history = FocusHistory::default();
        let ws: WorkspaceId = 7;

        assert!(history.floating_front(ws), "floats default to front");
        assert!(!history.toggle_floating_front(ws, None));
        assert!(!history.floating_front(ws));

        history.set_floating_front(ws, true);
        assert!(history.floating_front(ws));
        assert!(!history.toggle_floating_front(ws, Some(false)));
        assert!(!history.floating_front(ws));

        history.forget_workspace(ws);
        assert!(
            history.floating_front(ws),
            "destroyed workspace must not retain stale floating-layer state"
        );
    }
}

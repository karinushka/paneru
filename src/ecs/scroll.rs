use bevy::app::{App, Plugin, PreUpdate, Update};
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Insert, Remove};
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::SystemCondition as _;
use bevy::ecs::system::{Commands, Local, Populated, Query, Res, ResMut, Single};
use bevy::math::IRect;
use bevy::time::Time;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tracing::{Level, debug, instrument};

use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::config::swipe::{SwipeGestureDirection, focus_direction};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::params::{ActiveDisplay, Windows};
use crate::ecs::workspace::{PreviousStripPosition, spawn_restore_focus_guard};
use crate::ecs::{
    ActiveWorkspaceMarker, ManualStripOffset, MissionControlActive, Position, PreUpdateSet,
    RepositionMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt as _,
    UpdateSet,
};
use bevy::ecs::schedule::common_conditions::on_message;

use crate::events::{Event, InputEvent};
use crate::manager::{Display, Window, WindowManager, origin_from};
use crate::platform::Modifiers;
use crate::util::round_px;

pub struct ScrollEventsPlugin;

const PAGE_GESTURE_TIMEOUT: Duration = Duration::from_millis(150);
// AppKit can emit a touch-phase update tens of microseconds after the prior
// event while reporting millimeters of older finger motion. Such an interval
// is useful for position but cannot estimate a sustained release velocity.
const MIN_VELOCITY_SAMPLE_SECS: f64 = 0.004;

fn swipe_direction_modifier(direction: SwipeGestureDirection) -> f64 {
    match direction {
        SwipeGestureDirection::Natural => -1.0,
        SwipeGestureDirection::Reversed => 1.0,
    }
}

fn scroll_wheel_scale(swipe_sensitivity: f64) -> f64 {
    const SCROLL_SCALE_UPPER: f64 = 0.15;
    const SCROLL_SCALE_LOWER: f64 = 0.005;
    const SCROLL_FULL_RANGE: f64 = 2.0 * crate::config::SWIPE_SENSITIVITY_CALIBRATION;
    (SCROLL_SCALE_LOWER
        + ((SCROLL_SCALE_UPPER - SCROLL_SCALE_LOWER) / SCROLL_FULL_RANGE) * swipe_sensitivity)
        / crate::config::SWIPE_SENSITIVITY_CALIBRATION
}

struct VelocitySamples {
    delta: f64,
    elapsed_secs: Option<f64>,
    count: usize,
}

impl Default for VelocitySamples {
    fn default() -> Self {
        Self {
            delta: 0.0,
            elapsed_secs: Some(0.0),
            count: 0,
        }
    }
}

impl VelocitySamples {
    fn add(&mut self, delta: f64, elapsed_secs: Option<f64>) {
        let elapsed_secs = elapsed_secs.filter(|elapsed| elapsed.is_finite() && *elapsed > 0.0);
        if elapsed_secs.is_some_and(|elapsed| elapsed < MIN_VELOCITY_SAMPLE_SECS) {
            return;
        }
        self.delta += delta;
        self.count += 1;
        self.elapsed_secs = self
            .elapsed_secs
            .and_then(|total| elapsed_secs.map(|elapsed| total + elapsed));
    }
}

/// One gesture-earned focus step, routed to [`crate::commands::command_move_focus`].
#[derive(Message, Debug, Clone)]
pub(crate) struct PageFocusRequest {
    pub(crate) direction: Direction,
    pub(crate) generation: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PageInFlight {
    Dispatched,
    AwaitingFocus {
        target: Entity,
        deadline: Option<Duration>,
    },
}

#[derive(Default, Resource)]
pub(crate) struct PageGestureState {
    accumulated_cm: f64,
    pending: VecDeque<(Direction, u64)>,
    pub(crate) in_flight: Option<PageInFlight>,
    last_event: Option<Duration>,
    active: bool,
    config: Option<(bool, Option<usize>, SwipeGestureDirection, f64, bool)>,
    pub(crate) generation: u64,
}

impl PageGestureState {
    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.accumulated_cm = 0.0;
        self.pending.clear();
        self.in_flight = None;
        self.last_event = None;
        self.active = false;
    }

    fn has_work(&self) -> bool {
        self.active || !self.pending.is_empty() || self.in_flight.is_some()
    }

    pub(crate) fn await_focus(&mut self, target: Entity) {
        self.in_flight = Some(PageInFlight::AwaitingFocus {
            target,
            deadline: None,
        });
    }

    fn earn_steps(&mut self, threshold_cm: f64, gesture_direction: SwipeGestureDirection) {
        let travel = self.accumulated_cm.abs();
        if travel < threshold_cm {
            return;
        }
        let direction = focus_direction(gesture_direction, self.accumulated_cm);
        // Saturating float-to-integer conversion bounds an implausibly large
        // gesture while preserving the earned count for normal device input.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let steps = (travel / threshold_cm).floor() as u64;
        let remainder = travel % threshold_cm;
        self.accumulated_cm = self.accumulated_cm.signum() * remainder;
        if let Some((last_direction, count)) = self.pending.back_mut()
            && *last_direction == direction
            && let Some(merged) = count.checked_add(steps)
        {
            *count = merged;
            return;
        }
        self.pending.push_back((direction, steps));
    }

    fn next_step(&mut self) -> Option<Direction> {
        let (direction, count) = self.pending.front_mut()?;
        let direction = direction.clone();
        *count -= 1;
        if *count == 0 {
            self.pending.pop_front();
        }
        Some(direction)
    }
}

fn paging_enabled(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    config.swipe_gesture_paging() || state.has_work() || state.config.as_ref().is_some_and(|c| c.0)
}

fn paging_active(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    state.has_work()
        || (!config.swipe_gesture_paging() && state.config.as_ref().is_some_and(|c| c.0))
}

#[cfg(test)]
mod paging_tests {
    use super::*;

    #[test]
    fn large_swipe_preserves_every_earned_step_without_expanding_the_queue() {
        let mut state = PageGestureState {
            accumulated_cm: 80.5,
            ..Default::default()
        };
        state.earn_steps(2.0, SwipeGestureDirection::Natural);
        assert_eq!(state.pending.len(), 1);
        assert!((state.accumulated_cm - 0.5).abs() < f64::EPSILON);

        let expected = focus_direction(SwipeGestureDirection::Natural, 1.0);
        for _ in 0..40 {
            assert_eq!(state.next_step(), Some(expected.clone()));
        }
        assert_eq!(state.next_step(), None);
    }

    #[test]
    fn in_flight_focus_keeps_paging_system_active_after_finger_lift() {
        let state = PageGestureState {
            in_flight: Some(PageInFlight::Dispatched),
            ..Default::default()
        };
        assert!(state.has_work());
    }
}

/// Upper bound on the timestep used to *advance* the strip.
///
/// `Time::<Virtual>` is deliberately given a 10s `max_delta` (see [`crate::ecs`])
/// so `elapsed()` keeps tracking wall-clock across a stalled frame — the
/// finger-lift timeout below depends on that. It is the wrong bound for
/// integration: a frame delayed by a blocking AX round trip would otherwise
/// advance the strip by `velocity * dt * viewport_width` in one step and slam
/// it into the far clamp bound.
///
/// Loose on purpose, for the same reason as `MAX_ANIMATION_STEP_SECS`: a bound
/// near the frame period turns every overrunning frame into an under-advance,
/// and the glide visibly decelerates instead of catching up. This only needs to
/// catch a stall, not a slow frame.
const MAX_STEP_SECS: f64 = 1.0 / 8.0;

/// Lower bound on the timestep used to *derive* a velocity from a gesture delta.
///
/// Here the true delta is what we want — a backlog drained after a stall really
/// does represent that much finger travel over that much time. The hazard is
/// the opposite one: on a catch-up frame `dt` approaches zero, and
/// `gesture_delta / dt` diverges.
///
/// Floored at one refresh interval of the fastest panel we pace to (240Hz)
/// rather than at a millisecond. No display delivers a real frame faster than
/// that, so a shorter `dt` is a catch-up artefact, and at 1ms it inflated the
/// velocity estimate by up to an order of magnitude — a spike the EMA below
/// then carried into the launch velocity.
const MIN_STEP_SECS: f64 = 1.0 / 240.0;

/// The on-screen strip and active scroll state, for refreshing strip bounds.
type BoundedScrollingStrip<'w, 's> = Single<
    'w,
    's,
    (&'static LayoutStrip, &'static mut Scrolling),
    (With<ActiveWorkspaceMarker>, Without<Window>),
>;

/// How long an inactive touch may persist before its stale state is discarded.
const FINGER_LIFT_THRESHOLD: Duration = Duration::from_millis(50);
const STRETCHED_GESTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// The on-screen strip, its origin, where it is being animated to, and the
/// scroll state being applied to it.
type ScrollingStrip<'w, 's> = Single<
    'w,
    's,
    (
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        &'static mut Scrolling,
    ),
    (
        With<LayoutStrip>,
        With<ActiveWorkspaceMarker>,
        Without<Window>,
    ),
>;

/// A strip whose scroll is stopping: where it was, where it shows, where it
/// is on its way to, and where a workspace switch keeps it to come back to.
type StoppedStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static Scrolling,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Option<&'static mut PreviousStripPosition>,
    ),
    With<LayoutStrip>,
>;

impl Plugin for ScrollEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PageGestureState>();
        app.add_observer(reposition_stops_scroll);
        app.add_message::<PageFocusRequest>();
        // The overview owns the trackpad while it is up, like Mission Control.
        let mission_control_inactive =
            |mission_control: Option<Res<MissionControlActive>>,
             overview: Option<Res<crate::ecs::overview::OverviewPhase>>| {
                mission_control.is_none_or(|active| !active.0)
                    && overview.is_none_or(|phase| !phase.is_active())
            };

        app.add_systems(
            PreUpdate,
            paging_gesture
                .in_set(PreUpdateSet::Demux)
                .after(super::systems::demux_input_events)
                .run_if(mission_control_inactive)
                .run_if(paging_enabled)
                .run_if(on_message::<InputEvent>.or_else(paging_active)),
        );

        // Only the two gesture systems are gated on an input event. The rest of
        // the chain (bounds, inertia, snap force, integrator) must keep running
        // after the fingers stop sending events, since that's when they take over.
        app.add_systems(
            Update,
            (
                vertical_swipe_gesture
                    .run_if(mission_control_inactive)
                    .run_if(on_message::<InputEvent>),
                (
                    swipe_follows_pointer
                        .run_if(mission_control_inactive)
                        .run_if(on_message::<InputEvent>),
                    swipe_gesture
                        .run_if(mission_control_inactive)
                        .run_if(on_message::<InputEvent>),
                    update_scrolling_bounds,
                    apply_inertia,
                    scrolling_integrator,
                    apply_scrolling_constraints,
                    swiping_timeout,
                )
                    .chain(),
            )
                .in_set(UpdateSet::Input),
        )
        .add_observer(scroll_stopped);
    }
}

fn paging_gesture(
    mut messages: MessageReader<InputEvent>,
    active_workspace: Single<Entity, With<ActiveWorkspaceMarker>>,
    config: Res<Config>,
    time: Res<Time>,
    mut state: ResMut<PageGestureState>,
    mut events: MessageWriter<PageFocusRequest>,
    mut commands: Commands,
) {
    let current_config = config.swipe_paging_config();
    if state.config.as_ref() != Some(&current_config) {
        state.reset();
        state.config = Some(current_config.clone());
    }
    if !current_config.0 {
        return;
    }

    if state
        .last_event
        .is_some_and(|last| time.elapsed().abs_diff(last) > PAGE_GESTURE_TIMEOUT)
    {
        state.accumulated_cm = 0.0;
        state.last_event = None;
        state.active = false;
    }

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => {
                state.reset();
                state.active = true;
            }
            Event::TouchpadUp => {
                state.accumulated_cm = 0.0;
                state.last_event = None;
                state.active = false;
            }
            Event::Swipe {
                distance_cm,
                fingers,
                ..
            } if Some(*fingers) == current_config.1 => {
                state.last_event = Some(time.elapsed());
                state.active = true;
                if !distance_cm.is_finite() {
                    continue;
                }
                state.accumulated_cm += *distance_cm;
                if !state.accumulated_cm.is_finite() {
                    state.accumulated_cm = 0.0;
                    continue;
                }
                commands.entity(*active_workspace).try_remove::<Scrolling>();
                state.earn_steps(current_config.3, current_config.2.clone());
            }
            Event::Swipe { .. } => state.reset(),
            _ => {}
        }
    }

    if state.in_flight.is_none()
        && let Some(direction) = state.next_step()
    {
        state.in_flight = Some(PageInFlight::Dispatched);
        events.write(PageFocusRequest {
            direction,
            generation: state.generation,
        });
    }
}

/// A swipe scrolls the display under the pointer, as macOS's own do: as it
/// starts to move, the workspace that display shows becomes the active one,
/// for the scroll to act on. Decided once, as it starts; the fingers keep it
/// till they lift, wherever the pointer is.
#[instrument(level = Level::TRACE, skip_all)]
#[allow(clippy::too_many_arguments)]
fn swipe_follows_pointer(
    mut messages: MessageReader<InputEvent>,
    active: Single<(Entity, Option<&Scrolling>), With<ActiveWorkspaceMarker>>,
    rows: Query<(Entity, &LayoutStrip, &ChildOf, Has<SelectedVirtualMarker>)>,
    displays: Query<(Entity, &Display)>,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
    mut started: Local<(bool, Option<Duration>)>,
) {
    let (fresh, last_moved) = &mut *started;
    let mut moved = false;
    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => *fresh = true,
            Event::Scroll { .. } => moved = true,
            Event::Swipe { fingers, .. } | Event::SwipeWithVelocity { fingers, .. }
                if config.swipe_gesture_fingers() == Some(*fingers) =>
            {
                moved = true;
            }
            _ => (),
        }
    }
    if !moved {
        return;
    }
    let now = time.elapsed();
    let starts = std::mem::take(fresh)
        || last_moved.is_none_or(|last| now.abs_diff(last) > FINGER_LIFT_THRESHOLD);
    *last_moved = Some(now);
    // With one display there's nothing to choose.
    if !starts || displays.iter().nth(1).is_none() {
        return;
    }

    let Some(point) = window_manager.cursor_position().map(origin_from) else {
        return;
    };
    let Some((display_entity, display)) = displays.iter().find(|(_, display)| {
        let bounds = display.bounds();
        bounds.min.cmple(point).all() && point.cmplt(bounds.max).all()
    }) else {
        return;
    };
    let Ok(space) = window_manager.active_display_space(display.id()) else {
        return;
    };
    let (active_entity, scrolling) = *active;
    let Some(row) = rows
        .iter()
        .filter(|(_, strip, parent, _)| strip.id() == space && parent.parent() == display_entity)
        .find(|(entity, _, _, selected)| *selected || *entity == active_entity)
        .map(|(entity, ..)| entity)
    else {
        return;
    };
    if row == active_entity {
        return;
    }
    let display_id = display.id();
    debug!("a swipe on display {display_id}: its workspace is the active one");
    if scrolling.is_some()
        && let Ok(mut entity_commands) = commands.get_entity(active_entity)
    {
        // The last swipe's glide stops where it is: one strip scrolls at a time.
        entity_commands.try_remove::<Scrolling>();
    }
    if let Ok(mut entity_commands) = commands.get_entity(row) {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

#[instrument(level = Level::TRACE, skip_all)]
#[allow(clippy::too_many_lines)]
fn swipe_gesture(
    mut messages: MessageReader<InputEvent>,
    active_display: ActiveDisplay,
    mut active_workspace: Single<
        (Entity, &Position, Option<&mut Scrolling>),
        With<ActiveWorkspaceMarker>,
    >,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut swipe_sensitivity = config.swipe_sensitivity();
    let mut total_delta = 0.0;
    let mut velocity_samples = VelocitySamples::default();
    let mut touchpad_down = false;
    let mut touchpad_up = false;
    let mut has_scroll_event = false;
    let mut has_gesture_event = false;
    // A client's own speed for the strip, and its glide's decay once lifted.
    let mut given: Option<(f64, Option<f64>)> = None;

    // Normalization: Touchpad deltas are typically small fractions.
    // Scroll wheel deltas can be larger. We scale it down slightly
    // to match the "feel" of a finger swipe.
    let scroll_scale = scroll_wheel_scale(swipe_sensitivity);

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => {
                touchpad_down = true;
                touchpad_up = false;
                total_delta = 0.0;
            }
            Event::TouchpadUp => {
                touchpad_up = true;
            }
            Event::Scroll { delta } if delta.is_finite() => {
                total_delta += *delta * scroll_scale;
                has_scroll_event = true;
            }
            Event::Swipe {
                delta,
                fingers,
                elapsed_secs,
                ..
            } if delta.is_finite()
                && config
                    .swipe_gesture_fingers()
                    .is_some_and(|fingers_configured| fingers_configured == *fingers)
                && !config.swipe_gesture_paging() =>
            {
                touchpad_up = false;
                total_delta += delta;
                velocity_samples.add(*delta, *elapsed_secs);
                has_scroll_event = true;
                has_gesture_event = true;
            }
            Event::SwipeWithVelocity {
                delta,
                fingers,
                velocity,
                decay,
            } if config
                .swipe_gesture_fingers()
                .is_some_and(|fingers_configured| fingers_configured == *fingers) =>
            {
                total_delta += delta;
                has_scroll_event = true;
                has_gesture_event = true;
                given = Some((*velocity, *decay));
            }
            _ => (),
        }
    }

    if !touchpad_down && !touchpad_up && !has_scroll_event {
        return;
    }

    // Client deltas are viewport travel, not raw touchpad samples.
    if given.is_some() {
        swipe_sensitivity /= crate::config::SWIPE_SENSITIVITY_CALIBRATION;
    }

    let (entity, position, scrolling) = &mut *active_workspace;

    // The user is driving the strip by hand now, so an earlier deliberate
    // placement (center, snap) no longer describes where they want it.
    if (touchpad_down || has_scroll_event)
        && let Ok(mut entity_commands) = commands.get_entity(*entity)
    {
        entity_commands.try_remove::<ManualStripOffset>();
    }

    if touchpad_down && let Some(scrolling) = scrolling.as_mut() {
        // A replacement finger can report Began before the gesture ends.
        // Only a new touch after coasting has started should cancel inertia.
        if !scrolling.is_user_swiping {
            scrolling.velocity = 0.0;
        }
        scrolling.is_user_swiping = true;
        scrolling.last_event = time.elapsed();
    }

    if has_scroll_event {
        let viewport_width = f64::from(active_display.bounds().width());
        let direction_modifier = swipe_direction_modifier(config.swipe_gesture_direction());

        // Gesture samples carry the time spanned by their finger displacement.
        // An ECS frame can process them much sooner (or later) than that span.
        let dt = velocity_samples
            .elapsed_secs
            .unwrap_or_else(|| time.delta_secs_f64().max(MIN_STEP_SECS));
        let velocity_sample_valid = velocity_samples.count > 0 && dt > 0.0;
        let new_velocity = if let Some((velocity, _)) = given {
            velocity * swipe_sensitivity
        } else if velocity_sample_valid {
            velocity_samples.delta * swipe_sensitivity / dt
        } else {
            0.0
        };
        // Lifted from a client's swipe: its glide starts now, not once the
        // steps have stopped for the lift threshold.
        let decay = given.and_then(|(_, decay)| decay);

        if let Some(scrolling) = scrolling.as_mut() {
            // Native modifier-scroll events already include macOS momentum.
            // Add synthetic inertia only for raw multi-finger gestures.
            scrolling.velocity = if given.is_some() {
                new_velocity
            } else if velocity_sample_valid {
                // Smoothen gesture velocity changes using EMA.
                0.3 * new_velocity + 0.7 * scrolling.velocity
            } else if has_gesture_event {
                scrolling.velocity
            } else {
                0.0
            };
            scrolling.is_user_swiping = decay.is_none();
            scrolling.last_event = time.elapsed();
            scrolling.swiped = has_gesture_event;
            scrolling.decay = decay;
            scrolling.position +=
                total_delta * viewport_width * direction_modifier * swipe_sensitivity;
        } else if let Ok(mut entity_commands) = commands.get_entity(*entity) {
            entity_commands.try_insert(Scrolling {
                velocity: new_velocity,
                position: f64::from(position.0.x)
                    + total_delta * viewport_width * direction_modifier * swipe_sensitivity,
                is_user_swiping: !touchpad_up && decay.is_none(),
                last_event: time.elapsed(),
                swiped: has_gesture_event,
                decay,
                ends: None,
            });
        }
    }
    if touchpad_up && let Some(scrolling) = scrolling.as_mut() {
        if scrolling.past_end().is_some()
            && time.elapsed().abs_diff(scrolling.last_event) > FINGER_LIFT_THRESHOLD
        {
            scrolling.velocity = 0.0;
        }
        scrolling.is_user_swiping = false;
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn swiping_timeout(
    strips: Populated<(Entity, &LayoutStrip, &Position, &Scrolling)>,
    active_display: ActiveDisplay,
    windows: Windows,
    time: Res<Time>,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    const MIN_VELOCITY_PX: f64 = 5.0;
    const MIN_GLIDE_PX_PER_SEC: f64 = 20.0;
    let viewport_width = f64::from(active_display.bounds().width());

    for (entity, strip, position, scroll) in strips {
        let since_last_event = time.elapsed().abs_diff(scroll.last_event);
        if since_last_event <= FINGER_LIFT_THRESHOLD {
            continue;
        }
        if scroll.is_user_swiping {
            if scroll.past_end().is_some() && since_last_event < STRETCHED_GESTURE_TIMEOUT {
                continue;
            }
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<Scrolling>();
            }
            continue;
        }

        // Past its end, it is still springing back.
        let moving = scroll.past_end().is_some()
            || match scroll.decay {
                _ if !scroll.velocity.is_finite() => false,
                Some(_) => scroll.velocity.abs() * viewport_width >= MIN_GLIDE_PX_PER_SEC,
                None => {
                    scroll.velocity.abs() * viewport_width / config.swipe_deceleration()
                        >= MIN_VELOCITY_PX
                }
            };
        if moving {
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<Scrolling>();
        }
        // A swipe that has come to rest hands focus to the window it left in
        // the middle, where the strip stopped: focus follows the swipe, and
        // the strip doesn't move to centre or expose that window.
        if scroll.swiped
            && !config.focus_follows_mouse()
            && strip.id() == active_display.active_strip().id()
            && let Some(column) = column_in_middle(
                strip,
                position.0.x,
                active_display.actual_bounds(&config),
                &windows,
            )
        {
            focus_in_place(column, &windows, &mut commands);
            continue;
        }
        // The strip has come to rest, so re-run focus-follows-mouse against the
        // layout the user is now actually looking at. Probing on every frame of
        // the coast instead costs a `SLSGetCurrentCursorLocation` plus, through
        // the synthetic event, a throttled `find_window_at_point` round trip
        // twenty times a second, and resolves focus against window positions
        // that are still moving.
        if let Some(point) = window_manager.cursor_position() {
            commands.trigger(SendMessageTrigger(Event::MouseMoved {
                point,
                modifiers: Modifiers::empty(),
            }));
        }
    }
}

/// A strip whose scroll is stopped while past its end, by a click, a
/// workspace switch, Mission Control or a swipe on another display, goes back
/// to the end at once: one at rest is never left past it.
fn scroll_stopped(trigger: On<Remove<Scrolling>>, mut strips: StoppedStrips) {
    let Ok((scroll, mut position, moving, previous)) = strips.get_mut(trigger.event().entity)
    else {
        return;
    };
    let Some(end) = scroll.past_end().map(round_px) else {
        return;
    };
    debug!("a scroll stopped past the strip's end: back to it");
    // A parked strip keeps its off-screen coordinates. Clamp the saved
    // position so it returns to the edge when it is shown again.
    if let Some(mut previous) = previous {
        previous.origin.x = end;
    } else if let Some(mut moving) = moving {
        // A move whose target is not where the scroll left the strip is a
        // programmatic one that took over: leave `Position` for it to ease
        // from the stretched spot to its own target.
        if moving.0.x == position.x {
            moving.0.x = end;
            position.x = end;
        }
    } else {
        position.x = end;
    }
}

/// The column in the middle of `viewport` with the strip at `offset`: the one
/// across its centre, or else the one nearest it.
fn column_in_middle<'a>(
    strip: &'a LayoutStrip,
    offset: i32,
    viewport: IRect,
    windows: &Windows,
) -> Option<&'a Column> {
    let center = viewport.center().x;
    strip
        .columns()
        .filter_map(|column| {
            let top = column.top()?;
            let min = offset + windows.layout_position(top)?.0.x;
            let max = min + windows.moving_frame(top)?.width();
            Some((column, (min - center).max(center - max).max(0)))
        })
        .min_by_key(|(_, gap)| *gap)
        .map(|(column, _)| column)
}

/// Focuses `column`, unless focus is in it already, leaving the strip where it
/// is: the guard a restored workspace's focus has keeps `auto_center`, and the
/// OS acknowledging the focus, from moving it.
fn focus_in_place(column: &Column, windows: &Windows, commands: &mut Commands) {
    if windows
        .focused()
        .is_some_and(|(_, focused)| column.window_iter().any(|entity| entity == focused))
    {
        return;
    }
    if let Some(entity) = column.top() {
        spawn_restore_focus_guard(entity, commands);
        commands.focus_entity(entity, true);
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn apply_inertia(
    mut strips: Populated<(Entity, &mut Scrolling), With<LayoutStrip>>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64();
    for (_, mut scroll) in &mut strips {
        // Past its end, the spring slows it instead.
        if scroll.is_user_swiping || scroll.past_end().is_some() {
            continue;
        }

        if scroll.velocity.abs() > 0.001 {
            // Unbounded on purpose: decay is monotonic toward zero, so a long
            // frame can only shed more momentum, never overshoot. After a stall
            // that is what we want.
            let decay_rate = scroll.decay.unwrap_or_else(|| config.swipe_deceleration());
            scroll.velocity *= (-decay_rate * dt).exp();
        } else {
            scroll.velocity = 0.0;
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
#[instrument(level = Level::TRACE, skip_all)]
fn update_scrolling_bounds(
    mut strip: BoundedScrollingStrip,
    active_display: ActiveDisplay,
    windows: Windows,
    config: Res<Config>,
) {
    let viewport = active_display.actual_bounds(&config);
    let (strip, ref mut scroll) = *strip;

    let get_window_frame = |entity| windows.moving_frame(entity);
    let Some((min, max)) = strip_ends(strip, &windows, &get_window_frame, &viewport, &config)
    else {
        scroll.velocity = 0.0;
        scroll.ends = None;
        return;
    };
    scroll.ends = Some((f64::from(min.min(max)), f64::from(max.max(min))));
}

#[instrument(level = Level::TRACE, skip_all)]
fn scrolling_integrator(
    mut strip: Single<&mut Scrolling, With<LayoutStrip>>,
    time: Res<Time>,
    active_display: ActiveDisplay,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64().min(MAX_STEP_SECS);
    let viewport = active_display.actual_bounds(&config);
    let viewport_width = f64::from(viewport.width());

    // Direction modifier: Natural moves strip left (negative offset) for positive delta (finger left)
    let direction_modifier = swipe_direction_modifier(config.swipe_gesture_direction());

    let scroll = &mut *strip;
    let speed = scroll.velocity * viewport_width * direction_modifier;
    if !scroll.is_user_swiping
        && scroll.swiped
        && viewport_width > 0.0
        && let Some(ends) = scroll.ends
    {
        let (position, speed) = coast(scroll.position, speed, dt, ends);
        scroll.position = position;
        scroll.velocity = speed / (viewport_width * direction_modifier);
    } else if !scroll.is_user_swiping && scroll.velocity.abs() > 0.0001 {
        scroll.position += speed * dt;
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn apply_scrolling_constraints(
    mut strip: ScrollingStrip,
    active_display: ActiveDisplay,
    config: Res<Config>,
) {
    let viewport = active_display.actual_bounds(&config);
    let (ref mut position, ref mut moving, ref mut scroll) = *strip;
    let Some(ends) = scroll.ends else {
        return;
    };
    // Kept to the fraction of a pixel, and shown rounded: rounded each frame,
    // a slow glide moves by whole pixels a frame, its speed in steps, and
    // stops while it still has speed to go.
    let shown = if scroll.swiped {
        scroll.past_end().map_or(scroll.position, |end| {
            end + rubber_band(scroll.position - end, f64::from(viewport.width().max(1)))
        })
    } else {
        scroll.position = scroll.position.clamp(ends.0, ends.1);
        scroll.position
    };
    let shown = round_px(shown);
    position.x = shown;
    // A strip still on its way somewhere (a centring, a settle, a workspace
    // coming in) is laid out where it is going, and that move would undo the
    // scroll as soon as it ends. The scroll takes its x; the move keeps its y,
    // so a workspace still rises into place.
    if let Some(moving) = moving.as_mut() {
        moving.0.x = shown;
    }
}

/// Programmatic strip moves (`Center`, `Snap`, reshuffles) replace any active
/// touchpad scroll instead of fighting it for `Position.x`.
fn reposition_stops_scroll(
    trigger: On<Insert<RepositionMarker>>,
    strips: Query<(), (With<LayoutStrip>, With<Scrolling>)>,
    mut commands: Commands,
) {
    if strips.contains(trigger.entity)
        && let Ok(mut entity_commands) = commands.get_entity(trigger.entity)
    {
        entity_commands.try_remove::<Scrolling>();
    }
}

/// How far a pull of the strip shows past an end: half as far as the fingers
/// pull it at first, and less the further they do, never as far as the
/// display is `wide`, as macOS's rubber band.
const RUBBER_BAND: f64 = 0.55;

/// How fast a strip let go past its end springs back, critically damped, in
/// radians a second: back from a pull in 0.3 s, settled in 0.6; a glide into
/// the end goes on past it for 60 ms, as far as its speed over 44.
const SPRING: f64 = 16.0;

/// The speed a glide goes past an end at most, in pixels a second: past it
/// 230 pixels, shown 120 on a 1800-pixel display. A quick flick reaches the end
/// at 80,000, and went most of a display past it.
const MAX_SPEED_PAST_END: f64 = 10_000.0;

impl Scrolling {
    /// The end the strip is past, if it is.
    pub(crate) fn past_end(&self) -> Option<f64> {
        self.ends
            .filter(|_| self.swiped)
            .and_then(|ends| end_past(self.position, ends))
    }
}

fn end_past(position: f64, (min, max): (f64, f64)) -> Option<f64> {
    if position < min {
        Some(min)
    } else if position > max {
        Some(max)
    } else {
        None
    }
}

/// How far the strip shows past an end, pulled `past` it on a display `wide`.
fn rubber_band(past: f64, wide: f64) -> f64 {
    let pulled = past.abs() * RUBBER_BAND / wide;
    pulled / (pulled + 1.0) * wide * past.signum()
}

/// A frame, `dt` long, of a strip let go at `position` going at `speed`, in
/// pixels and pixels a second: it goes on, and past one of its `ends` springs
/// back to it, from the end if it reaches it in the frame.
fn coast(position: f64, speed: f64, dt: f64, ends: (f64, f64)) -> (f64, f64) {
    if dt <= 0.0 {
        return (position, speed);
    }
    let Some(end) = end_past(position, ends) else {
        return coast_inside(position, speed, dt, ends);
    };
    let past = position - end;
    let carried = speed + SPRING * past;
    if past * carried < 0.0 {
        // Critically damped motion crosses `end` at `t_zero = -past / carried`
        // with exit speed `carried * exp(-SPRING * t_zero)`. Hand off to
        // interior coasting there so we neither damp interior motion nor
        // overshoot the opposite end uncapped.
        let t_zero = -past / carried;
        if t_zero < dt {
            let exit_speed = carried * (-SPRING * t_zero).exp();
            return coast_inside(end, exit_speed, (dt - t_zero).max(0.0), ends);
        }
    }
    let (past, speed) = spring(past, speed, dt);
    (end + past, speed)
}

fn coast_inside(position: f64, speed: f64, dt: f64, ends: (f64, f64)) -> (f64, f64) {
    let Some(end) = end_past(position + speed * dt, ends) else {
        return (position + speed * dt, speed);
    };
    let rem = (dt - (end - position) / speed).max(0.0);
    let (past, speed) = spring(0.0, speed, rem);
    (end + past, speed)
}

/// A frame, `dt` long, of a strip let go `past` its end at `speed`: it springs
/// back, critically damped, and comes to rest on the end once nearly there.
fn spring(past: f64, speed: f64, dt: f64) -> (f64, f64) {
    const REST_PX: f64 = 0.5;
    const REST_PX_PER_SEC: f64 = 20.0;
    let speed = if past * speed >= 0.0 {
        speed.clamp(-MAX_SPEED_PAST_END, MAX_SPEED_PAST_END)
    } else {
        speed
    };
    let carried = speed + SPRING * past;
    let fading = (-SPRING * dt).exp();
    let past = (past + carried * dt) * fading;
    let speed = (speed - SPRING * carried * dt) * fading;
    if past.abs() < REST_PX && speed.abs() < REST_PX_PER_SEC {
        (0.0, 0.0)
    } else {
        (past, speed)
    }
}

/// The offsets the strip goes between on `viewport`, without being pulled past
/// its ends: as far as its last column's left edge at the display's left edge,
/// and its first column's right edge at the right, with continuous swipes;
/// else its edges at the display's edges, or a strip narrower than the display
/// within it.
#[instrument(level = Level::TRACE, skip_all)]
fn strip_ends<W>(
    layout_strip: &LayoutStrip,
    windows: &Windows,
    get_window_frame: &W,
    viewport: &IRect,
    config: &Config,
) -> Option<(i32, i32)>
where
    W: Fn(Entity) -> Option<IRect>,
{
    let geometry = |entity| {
        windows
            .layout_position(entity)
            .zip(get_window_frame(entity))
            .map(|(position, frame)| (position.x, position.x + frame.width()))
    };
    let column_span = |column| layout_strip.resolve_column(column, geometry);
    let (last_left, total_strip_width) = layout_strip.columns().rev().find_map(column_span)?;

    Some(
        if config.continuous_swipe()
            && let Some((_, first_right)) = layout_strip.columns().find_map(column_span)
        {
            // Scrolls away until the last or the first window is all that is
            // left on the display, at its far edge. A lone window wider than
            // the display pans across it.
            let (left, right) = (viewport.min.x - last_left, viewport.max.x - first_right);
            (left.min(right), left.max(right))
        } else if viewport.width() < total_strip_width {
            // Snap the strip directly to the edges.
            (viewport.max.x - total_strip_width, viewport.min.x)
        } else {
            // Snap the strip directly to the edges.
            (viewport.min.x, viewport.max.x - total_strip_width)
        },
    )
}

#[derive(Default)]
struct VerticalGestureState {
    accumulated: f64,
    last_event: Option<Instant>,
    fired: bool,
}

#[instrument(level = Level::TRACE, skip_all)]
fn vertical_swipe_gesture(
    mut messages: MessageReader<InputEvent>,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
    mut state: Local<VerticalGestureState>,
) {
    const GESTURE_TIMEOUT: Duration = Duration::from_millis(150);

    if active_display.fullscreen().is_some() {
        return;
    }

    // Reset state when the gesture times out (fingers lifted).
    if let Some(last) = state.last_event
        && last.elapsed() > GESTURE_TIMEOUT
    {
        state.accumulated = 0.0;
        state.fired = false;
    }

    for InputEvent(event) in messages.read() {
        match event {
            Event::VerticalScrollTick { delta } => {
                switch_virtual_workspace(*delta, &config, &mut commands);
            }
            Event::VerticalSwipe { delta, fingers }
                if config
                    .swipe_gesture_fingers()
                    .is_some_and(|fingers_configured| fingers_configured == *fingers) =>
            {
                state.last_event = Some(Instant::now());

                if !state.fired {
                    state.accumulated += delta;
                }
            }
            _ => {}
        }
    }

    // Threshold needs to be high enough that incidental vertical movement
    // during horizontal swipes doesn't trigger a workspace switch.
    let threshold = 0.15 / config.swipe_sensitivity();
    if state.accumulated.abs() >= threshold {
        switch_virtual_workspace(state.accumulated, &config, &mut commands);
        state.accumulated = 0.0;
        state.fired = true;
    }
}

fn switch_virtual_workspace(delta: f64, config: &Config, commands: &mut Commands) {
    let physical_finger_direction = if delta > 0.0 {
        Direction::South
    } else {
        Direction::North
    };
    let direction = match config.swipe_gesture_direction() {
        SwipeGestureDirection::Natural => physical_finger_direction.reverse(),
        SwipeGestureDirection::Reversed => physical_finger_direction,
    };
    commands.trigger(SendMessageTrigger(Event::Command {
        command: Command::Window(Operation::Virtual(direction)),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: f64 = 1.0 / 120.0;

    #[test]
    fn a_pull_past_the_end_shows_less_the_further_it_goes() {
        let wide = 1000.0;
        assert!(rubber_band(0.0, wide).abs() < f64::EPSILON);
        assert!((rubber_band(1.0, wide) - RUBBER_BAND).abs() < 0.01);
        assert!((rubber_band(-300.0, wide) + rubber_band(300.0, wide)).abs() < f64::EPSILON);
        let shown: Vec<f64> = (1..100)
            .map(|pull| rubber_band(f64::from(pull) * 100.0, wide))
            .collect();
        let steps: Vec<f64> = shown.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(steps.iter().all(|step| *step > 0.0));
        assert!(steps.windows(2).all(|pair| pair[1] < pair[0]));
        assert!(shown.last().is_some_and(|last| *last < wide));
    }

    #[test]
    fn a_strip_let_go_past_its_end_springs_back_without_passing_it() {
        let (mut past, mut speed) = (300.0, 0.0);
        let mut took = 0.0;
        while past != 0.0 || speed != 0.0 {
            (past, speed) = spring(past, speed, FRAME);
            took += FRAME;
            assert!(past >= 0.0, "it passed the end: {past}");
            assert!(took < 1.0, "it never came to rest: {past} at {speed}");
        }
        assert!((0.3..0.8).contains(&took), "back in {took} s");
    }

    #[test]
    fn a_glide_into_the_end_goes_a_little_past_it_however_fast() {
        let ends = (-1000.0, 0.0);
        let most = MAX_SPEED_PAST_END / (SPRING * std::f64::consts::E);
        for speed in [2_000.0, 10_000.0, 100_000.0] {
            let (mut position, mut now) = (-1.0, speed);
            let mut deepest: f64 = 0.0;
            for _ in 0..120 {
                (position, now) = coast(position, now, FRAME, ends);
                deepest = deepest.max(position);
            }
            assert!(
                deepest > 0.0 && deepest <= most + 1.0,
                "{speed}: {deepest} past the end, at most {most}"
            );
            assert!(position.abs() < f64::EPSILON && now.abs() < f64::EPSILON);
        }
    }

    #[test]
    fn a_strip_thrown_back_from_past_its_end_glides_on_inside() {
        let ends = (-1000.0, 0.0);
        let (position, speed) = coast(20.0, -5_000.0, FRAME, ends);
        assert!(position < 0.0 && speed < -1_000.0, "{position} at {speed}");
        let (next, same) = coast(position, speed, FRAME, ends);
        assert!((next - (position + speed * FRAME)).abs() < 1e-9 && (same - speed).abs() < 1e-9);
    }
    #[test]
    fn switching_away_restores_the_edge_without_moving_the_parked_strip() {
        use crate::manager::Origin;

        let mut app = App::new();
        app.add_observer(scroll_stopped);
        let parked = Origin::new(1000, 700);
        let strip = app
            .world_mut()
            .spawn((
                LayoutStrip::new(1, 0),
                Position(parked),
                PreviousStripPosition {
                    origin: Origin::new(85, 20),
                    focus: None,
                },
                Scrolling {
                    position: 150.0,
                    velocity: 0.0,
                    is_user_swiping: true,
                    last_event: Duration::ZERO,
                    swiped: true,
                    decay: None,
                    ends: Some((-400.0, 0.0)),
                },
            ))
            .id();
        app.world_mut().entity_mut(strip).remove::<Scrolling>();

        let strip = app.world().entity(strip);
        assert_eq!(strip.get::<Position>().expect("parked position").0, parked);
        assert_eq!(
            strip
                .get::<PreviousStripPosition>()
                .expect("saved position")
                .origin,
            Origin::new(0, 20)
        );
    }

    #[test]
    fn a_hard_reverse_flick_across_a_narrow_strip_is_capped_at_the_far_end() {
        let most = MAX_SPEED_PAST_END / (SPRING * std::f64::consts::E);
        for ends in [(0.0, 0.0), (-50.0, 0.0)] {
            let (mut position, mut speed) = (10.0, -50_000.0);
            let mut deepest = 0.0_f64;
            for _ in 0..120 {
                (position, speed) = coast(position, speed, 1.0 / 60.0, ends);
                deepest = deepest.max(ends.0 - position);
            }
            assert!(
                deepest > 0.0 && deepest <= most + 1.0,
                "ends={ends:?}: {deepest} past far end, at most {most}"
            );
            assert!((position - ends.0).abs() < f64::EPSILON && speed.abs() < f64::EPSILON);
        }
    }
}

//! Reorder a tiled column while macOS moves its window with the pointer.

use bevy::app::{App, Update};
use bevy::ecs::change_detection::DetectChangesMut as _;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::system::{Commands, ParamSet, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::time::Time;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::debug;

use crate::config::Config;
use crate::ecs::desktop::DesktopCensus;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker,
    LayoutPosition, ManualStripOffset, MissionControlActive, MouseHeldMarker, PendingPositionWrite,
    Position, RepositionMarker, ResizeMarker, Scrolling, SelectedVirtualMarker,
    SpawnCommandsExt as _, Timeout, UpdateSet, VerifyWindowPosition,
};
use crate::events::{Event, MouseButton};
use crate::manager::{Display, Origin, Window, WindowManager, origin_from};
use crate::platform::{WinID, WorkspaceId};
use crate::util::round_px;

/// How near a display's edge the pointer scrolls the strip, in points, at an
/// edge with no display beyond it.
const EDGE_ZONE: f64 = 48.0;

/// How fast the strip scrolls with the pointer at the very edge, in display
/// widths a second, and slower further in: a column a third of the display
/// wide passes in a third of a second.
const EDGE_SPEED: f64 = 1.0;

/// How long the scroll takes to come up to speed, in seconds, so a window
/// flung to the edge doesn't skip a column.
const EDGE_RAMP: f64 = 0.25;

/// How long after the button is let go a resize still counts as the hand's: an
/// app reports its last one a little late.
const HAND_RESIZE_GRACE: Duration = Duration::from_millis(300);

/// Tracks a left-button press and active title-bar column drag, owning the
/// shared atomic flag read by `InputHandler` on the `CGEventTap`.
#[derive(Resource)]
pub(crate) struct WindowDrag {
    press: Option<Press>,
    hand: Option<Hand>,
    tap_flag: Arc<AtomicBool>,
    landing: Option<(WinID, IRect)>,
}

impl Default for WindowDrag {
    fn default() -> Self {
        Self {
            press: None,
            hand: None,
            tap_flag: Arc::new(AtomicBool::new(false)),
            landing: None,
        }
    }
}

/// RAII guard that keeps the shared tap flag set for the exact lifetime of a
/// [`Drag`], clearing it automatically on drop, cancel, or world teardown.
struct DragFlagGuard(Arc<AtomicBool>);

impl DragFlagGuard {
    fn new(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Relaxed);
        Self(Arc::clone(flag))
    }
}

impl Drop for DragFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// A window the pointer is pressed on, which it may be resizing by an edge.
/// Kept apart from [`Press`], which ends once the window's size changes.
struct Hand {
    window: Entity,
    moved: bool,
    let_go: Option<Duration>,
}

struct Press {
    window: Entity,
    strip: Entity,
    frame: IRect,
    pointer: Option<Origin>,
    end: Option<End>,
    drag: Option<Drag>,
    edge: Option<EdgeScroll>,
}

#[derive(Default)]
struct EdgeScroll {
    held_for: f64,
    carry: f64,
    side: f64,
}

#[derive(Clone, Copy)]
enum End {
    Drop,
    Cancel,
}

struct DraggedMember {
    entity: Entity,
    original: Option<i32>,
    share: Option<f64>,
}

struct Drag {
    home: Entity,
    home_width: i32,
    members: Vec<DraggedMember>,
    // The last display under the pointer and its Space when the census is unavailable.
    entered: Option<(Entity, Option<WorkspaceId>)>,
    crossed: bool,
    origin: usize,
    /// Original strip `x` captured the first time [`edge_scroll`] translates a
    /// strip, so it scrolls back once the column leaves it, or the drag is
    /// canceled (`Escape`).
    scrolled_offsets: Vec<(Entity, i32)>,
    held: Vec<Entity>,
    _tap_guard: DragFlagGuard,
}

/// How long to ignore stale Space membership while a column crossing displays
/// reaches its new slot.
const COLUMN_IN_TRANSIT_TTL: Duration = Duration::from_secs(2);

/// Briefly ignore stale Space membership while a column moving between displays
/// reaches its slot.
#[derive(Component)]
pub(crate) struct ColumnInTransit {
    members: Vec<Entity>,
}

impl ColumnInTransit {
    pub(crate) fn spawn(members: Vec<Entity>, commands: &mut Commands) {
        if members.is_empty() {
            return;
        }
        let timeout = Timeout::new(COLUMN_IN_TRANSIT_TTL, None, commands);
        commands.spawn((timeout, Self { members }));
    }

    pub(super) fn contains(&self, entity: Entity) -> bool {
        self.members.contains(&entity)
    }
}

impl WindowDrag {
    /// Returns a cloned handle to the lock-free dragging flag shared with the
    /// `CGEventTap` input handler.
    pub(crate) fn tap_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.tap_flag)
    }

    pub(crate) fn landing(&self) -> Option<(WinID, IRect)> {
        self.landing
    }

    #[cfg(test)]
    pub(crate) fn pressed(&self) -> bool {
        self.press.is_some()
    }

    pub(super) fn press(&mut self, window: Option<(Entity, Entity, IRect)>) {
        self.hand = window.map(|(window, ..)| Hand {
            window,
            moved: false,
            let_go: None,
        });
        self.press = window.map(|(window, strip, frame)| Press {
            window,
            strip,
            frame,
            pointer: None,
            end: None,
            drag: None,
            edge: None,
        });
    }

    pub(super) fn is_tracking(&self) -> bool {
        self.hand.as_ref().is_some_and(|hand| hand.let_go.is_none())
            || self.press.as_ref().is_some_and(|press| press.end.is_none())
    }

    pub(super) fn has_hand(&self) -> bool {
        self.hand.is_some()
    }

    pub(super) fn track(&mut self, event: &Event, now: Duration) {
        if matches!(event, Event::CancelDrag) {
            self.hand = None;
        } else if let Some(hand) = self.hand.as_mut().filter(|hand| hand.let_go.is_none()) {
            match event {
                Event::MouseDragged {
                    button: MouseButton::Left,
                    ..
                } => hand.moved = true,
                Event::MouseUp {
                    button: MouseButton::Left,
                    ..
                }
                | Event::MouseMoved { .. } => hand.let_go = Some(now),
                _ => {}
            }
        }
        let Some(press) = self.press.as_mut().filter(|press| press.end.is_none()) else {
            return;
        };
        match event {
            Event::MouseDragged {
                point,
                button: MouseButton::Left,
                ..
            } => {
                press.pointer = Some(origin_from(*point));
            }
            Event::MouseUp {
                point,
                button: MouseButton::Left,
                ..
            }
            | Event::MouseMoved { point, .. } => {
                press.pointer = press.pointer.map(|_| origin_from(*point));
                press.end = Some(End::Drop);
            }
            Event::CancelDrag => press.end = Some(End::Cancel),
            _ => {}
        }
    }

    /// Whether a resize of `entity` is the pointer's, dragging its edge: it is
    /// pressed on the window and has moved, or was let go just now, and isn't
    /// carrying it.
    pub(super) fn resizing_by_hand(&self, entity: Entity, now: Duration) -> bool {
        !self.holds(entity)
            && self.hand.as_ref().is_some_and(|hand| {
                hand.window == entity
                    && hand.moved
                    && hand
                        .let_go
                        .is_none_or(|let_go| now.saturating_sub(let_go) < HAND_RESIZE_GRACE)
            })
    }

    pub(super) fn holds(&self, entity: Entity) -> bool {
        self.press
            .as_ref()
            .and_then(|press| press.drag.as_ref())
            .is_some_and(|drag| drag.held.contains(&entity))
    }

    pub(super) fn carries(&self, entity: Entity) -> bool {
        self.press
            .as_ref()
            .and_then(|press| press.drag.as_ref())
            .is_some_and(|drag| drag.members.iter().any(|member| member.entity == entity))
    }

    pub(super) fn keeps_strip(&self, entity: Entity) -> bool {
        self.press
            .as_ref()
            .and_then(|press| press.drag.as_ref())
            .is_some_and(|drag| drag.home == entity)
    }

    pub(super) fn edge_scrolling(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| press.edge.is_some())
    }

    pub(crate) fn dragging(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| press.drag.is_some())
    }
}

pub(super) fn register(app: &mut App) {
    app.init_resource::<WindowDrag>().add_systems(
        Update,
        (
            (edge_scroll, reorder_column)
                .chain()
                .in_set(UpdateSet::Workspace)
                .after(crate::ecs::workspace::show_active_workspace)
                .run_if(|drag: Res<WindowDrag>| drag.press.is_some()),
            report_landing
                .in_set(UpdateSet::Housekeeping)
                .run_if(|drag: Res<WindowDrag>| drag.dragging() || drag.landing.is_some()),
        ),
    );
}

/// Strips, for [`edge_scroll`] to move.
type ScrolledStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Has<Scrolling>,
        Has<PreviousStripPosition>,
        Has<ManualStripOffset>,
        &'static ChildOf,
    ),
>;

/// Windows, for [`edge_scroll`] to move with their strip.
type ScrolledWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        &'static LayoutPosition,
        &'static Bounds,
        Option<&'static ResizeMarker>,
    ),
    (With<Window>, Without<LayoutStrip>),
>;

fn strip_span(strip: &LayoutStrip, windows: &ScrolledWindows) -> Option<i32> {
    strip.total_width(|entity| {
        let (_, _, layout, bounds, resize) = windows.get(entity).ok()?;
        Some(layout.0.x + resize.map_or(bounds.0, |resize| resize.0).x)
    })
}

fn shift_strip_windows(
    strip: &LayoutStrip,
    held: &[Entity],
    strip_x: i32,
    step: i32,
    windows: &mut ScrolledWindows,
) {
    for entity in strip.window_iter() {
        if held.contains(&entity) || strip.is_parked_tab(entity) {
            continue;
        }
        let Ok((mut position, reposition, layout, ..)) = windows.get_mut(entity) else {
            continue;
        };
        // Only a window where the layout has it, or gliding there: one
        // parked at the display's side stays put until it comes into view.
        let in_place = layout.0.x + strip_x;
        match reposition {
            Some(mut target) if target.0.x == in_place => {
                target.0.x += step;
                position.0.x += step;
            }
            None if position.0.x == in_place => position.0.x += step,
            _ => {}
        }
    }
}

/// Scrolls the strip under a dragged window while the pointer is at its
/// display's edge, toward the columns beyond it, faster the nearer the edge.
/// The columns the window passes glide aside as they do without a scroll; the
/// others move with the strip, a frame at a time, as a swipe moves them.
fn edge_scroll(
    mut drag: ResMut<WindowDrag>,
    mut strips: ScrolledStrips,
    mut windows: ScrolledWindows,
    env: DragEnv,
    time: Res<Time>,
    mut commands: Commands,
) {
    let Some(press) = drag.press.as_mut() else {
        return;
    };
    let Some(active) = press.drag.as_mut() else {
        return;
    };
    let at_edge = strips.get_mut(press.strip).ok().and_then(|strip| {
        let (_, _, _, swiping, parked, _, parent) = &strip;
        let pointer = press
            .pointer
            .filter(|_| press.end.is_none() && !*swiping && !*parked && env.drag_available())?;
        let (_, display, dock) = env.displays.get(parent.parent()).ok()?;
        let beyond = |point: Origin| {
            env.displays
                .iter()
                .any(|(_, other, _)| other.id() != display.id() && other.frame().contains(point))
                || crate::ecs::mouse::has_horizontal_warp_neighbor(
                    display,
                    point.y,
                    point.x < display.frame().min.x,
                    env.displays.iter().map(|(_, other, _)| other),
                    &env.config,
                )
        };
        let depth = edge_depth(pointer, display.frame(), beyond);
        (depth != 0.0).then_some((strip, depth, display, dock))
    });
    let Some((
        (strip, mut position, mut reposition, _, _, has_manual_offset, _),
        depth,
        display,
        dock,
    )) = at_edge
    else {
        press.edge = None;
        return;
    };
    let viewport = display.actual_display_bounds(dock, &env.config);
    let strip_x = reposition.as_ref().map_or(position.0, |target| target.0).x;
    let Some(span) = strip_span(strip, &windows) else {
        press.edge = None;
        return;
    };
    let (min, max) = (viewport.max.x - span, viewport.min.x);
    if min >= max || (depth > 0.0 && strip_x <= min) || (depth < 0.0 && strip_x >= max) {
        press.edge = None;
        return;
    }
    let edge = press.edge.get_or_insert_with(EdgeScroll::default);
    if edge.side * depth <= 0.0 {
        *edge = EdgeScroll {
            side: depth.signum(),
            ..Default::default()
        };
    }
    let dt = time.delta_secs_f64().min(1.0 / 30.0);
    edge.held_for += dt;
    let ramp = (edge.held_for / EDGE_RAMP).min(1.0);
    let speed = EDGE_SPEED * f64::from(viewport.width()) * ramp;
    // Content follows the pointer's way in: at the right edge the strip goes
    // left, bringing in the columns past it.
    edge.carry -= depth * speed * dt;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "bounded by one 30fps viewport-width step, well within i32"
    )]
    let whole = edge.carry.trunc() as i32;
    edge.carry -= f64::from(whole);

    // Stop at the end in the direction of travel even if a prior gesture left
    // the strip beyond its normal range on the opposite side.
    if whole == 0 {
        return;
    }
    let step = if whole < 0 {
        (strip_x + whole).max(min) - strip_x
    } else {
        (strip_x + whole).min(max) - strip_x
    };
    if step != whole {
        edge.carry = 0.0;
    }
    if step == 0 {
        return;
    }

    if !active
        .scrolled_offsets
        .iter()
        .any(|(entity, _)| *entity == press.strip)
    {
        active.scrolled_offsets.push((press.strip, strip_x));
    }
    if has_manual_offset && let Ok(mut strip_commands) = commands.get_entity(press.strip) {
        strip_commands.try_remove::<ManualStripOffset>();
    }

    position.0.x += step;
    if let Some(target) = reposition.as_mut() {
        target.0.x += step;
    }
    shift_strip_windows(strip, &active.held, strip_x, step, &mut windows);
}

/// How deep `pointer` is in the scrolling zone at a side of the display
/// `bounds`, from 0 outside it to 1 at the edge, positive on the right and
/// negative on the left; 0 at a side with a display `beyond` it.
fn edge_depth(pointer: Origin, bounds: IRect, beyond: impl Fn(Origin) -> bool) -> f64 {
    if !bounds.contains(pointer) {
        return 0.0;
    }
    let x = f64::from(pointer.x);
    // The last pixel is the edge: the pointer stops there. Bounds take in
    // their far side, which the display beyond starts on, so that is probed a
    // pixel further.
    let right = (x + 1.0 - (f64::from(bounds.max.x) - EDGE_ZONE)) / EDGE_ZONE;
    let left = (f64::from(bounds.min.x) + EDGE_ZONE - x) / EDGE_ZONE;
    if right > 0.0 && !beyond(Origin::new(bounds.max.x + 1, pointer.y)) {
        right.min(1.0)
    } else if left > 0.0 && !beyond(Origin::new(bounds.min.x - 1, pointer.y)) {
        -left.min(1.0)
    } else {
        0.0
    }
}

type DragStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        &'static ChildOf,
        &'static Position,
        Option<&'static RepositionMarker>,
        Has<Scrolling>,
        Option<&'static mut PreviousStripPosition>,
        Has<SelectedVirtualMarker>,
        Entity,
    ),
>;
type DragWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        Has<RepositionMarker>,
        Has<ResizeMarker>,
        Has<PendingPositionWrite>,
        Has<FocusedMarker>,
    ),
    Without<LayoutStrip>,
>;

type Displays<'w, 's> = Query<'w, 's, (Entity, &'static Display, Option<&'static DockPosition>)>;
type LandingGeometry<'w, 's> = (
    Query<'w, 's, &'static mut LayoutPosition>,
    Query<'w, 's, &'static mut Bounds>,
);

#[derive(SystemParam)]
struct DragEnv<'w, 's> {
    displays: Displays<'w, 's>,
    desktops: Option<Res<'w, DesktopCensus>>,
    manager: Res<'w, WindowManager>,
    mission_control: Res<'w, MissionControlActive>,
    overview: Option<Res<'w, crate::ecs::overview::OverviewPhase>>,
    config: Res<'w, Config>,
    mouse_held: Query<'w, 's, (Entity, &'static MouseHeldMarker)>,
}

impl DragEnv<'_, '_> {
    fn drag_available(&self) -> bool {
        !self.mission_control.0
            && self
                .overview
                .as_deref()
                .is_none_or(|phase| !phase.is_active())
    }
}

enum StartResult {
    Started,
    Pending,
    Abort,
}

struct DragSnapshot {
    index: usize,
    window_id: crate::platform::WinID,
    frame: IRect,
    parent_display: Entity,
    parked: bool,
    layout_moving: bool,
    focused: bool,
}

fn reorder_column(
    mut state: ResMut<WindowDrag>,
    mut strips: DragStrips,
    windows: DragWindows,
    mut geometry: ParamSet<(Windows, LandingGeometry)>,
    env: DragEnv,
    mut commands: Commands,
) {
    let tap_flag = Arc::clone(&state.tap_flag);
    let Some(snapshot) = ({
        let Some(press) = state.press.as_ref() else {
            return;
        };
        read_drag_snapshot(press, &strips, &windows)
    }) else {
        if let Some(drag) = state.press.as_ref().and_then(|press| press.drag.as_ref()) {
            restore_scrolled_strips(drag, &mut strips, &mut commands);
        }
        finish(
            &mut state,
            &mut strips,
            &mut geometry.p1(),
            &windows,
            &env.mouse_held,
            &mut commands,
        );
        return;
    };

    let available = env.drag_available();
    if state
        .press
        .as_ref()
        .is_some_and(|press| press.drag.is_none())
    {
        let started = {
            let Some(press) = state.press.as_mut() else {
                return;
            };
            let Ok((strip, ..)) = strips.get(press.strip) else {
                return;
            };
            try_start_drag(
                press,
                strip,
                &snapshot,
                &tap_flag,
                &geometry.p0(),
                &env,
                &mut commands,
            )
        };
        match started {
            StartResult::Started => state.hand = None,
            StartResult::Pending => return,
            StartResult::Abort => {
                state.press = None;
                return;
            }
        }
    }

    let Some(press) = state.press.as_mut() else {
        return;
    };

    let end = press.end.or((!available).then_some(End::Cancel));
    let target = apply_drag_move(
        press,
        &snapshot,
        end,
        &mut strips,
        &mut geometry,
        &env,
        &mut commands,
    );

    if let Some(end) = end {
        let home = press.drag.as_ref().map(|drag| drag.home);
        if matches!(end, End::Drop) && target == Some(press.strip) {
            if snapshot.focused && Some(press.strip) != home {
                if let Ok(mut strip) = commands.get_entity(press.strip) {
                    strip.try_insert(ActiveWorkspaceMarker);
                }
                if let Ok((_, parent, ..)) = strips.get(press.strip)
                    && let Ok(mut display) = commands.get_entity(parent.parent())
                {
                    display.try_insert(ActiveDisplayMarker);
                }
            }
            if env.config.window_hidden_ratio() < 1.0 {
                commands.reshuffle_around(press.window);
            }
        } else if let Some(drag) = press.drag.as_ref() {
            restore_scrolled_strips(drag, &mut strips, &mut commands);
        }
        debug!(
            window_id = snapshot.window_id,
            "Finished tiled title-bar drag"
        );
        finish(
            &mut state,
            &mut strips,
            &mut geometry.p1(),
            &windows,
            &env.mouse_held,
            &mut commands,
        );
    }
}

fn read_drag_snapshot(
    press: &Press,
    strips: &DragStrips,
    windows: &DragWindows,
) -> Option<DragSnapshot> {
    let (strip, parent, _, moving, scrolling, parked, _, _) = strips.get(press.strip).ok()?;
    let index = strip.index_of(press.window).ok()?;
    let (window, repositioning, resizing, writing, focused) = windows.get(press.window).ok()?;
    Some(DragSnapshot {
        index,
        window_id: window.id(),
        frame: window.frame(),
        parent_display: parent.parent(),
        parked: parked.is_some(),
        layout_moving: moving.is_some() || scrolling || repositioning || resizing || writing,
        focused,
    })
}

fn try_start_drag(
    press: &mut Press,
    strip: &LayoutStrip,
    snapshot: &DragSnapshot,
    tap_flag: &Arc<AtomicBool>,
    windows: &Windows,
    env: &DragEnv,
    commands: &mut Commands,
) -> StartResult {
    let display = env.displays.get(snapshot.parent_display).ok();
    let shown = display.is_some_and(|(_, display, _)| {
        env.desktops
            .as_ref()
            .and_then(|census| census.active_space(display.id()))
            .is_none_or(|active| active == strip.id())
    });
    if !env.drag_available()
        || !shown
        || snapshot.parked
        || strip.is_fullscreen()
        || matches!(press.end, Some(End::Cancel))
    {
        return StartResult::Abort;
    }
    if snapshot.layout_moving || press.pointer.is_none() || snapshot.frame.min == press.frame.min {
        if press.end.is_some() {
            return StartResult::Abort;
        }
        if snapshot.layout_moving || press.pointer.is_none() {
            press.frame = snapshot.frame;
        }
        return StartResult::Pending;
    }
    if snapshot.frame.size() != press.frame.size() {
        return StartResult::Abort;
    }

    let held = strip
        .tab_group(press.window)
        .unwrap_or_else(|| vec![press.window]);
    let members = strip
        .get(snapshot.index)
        .map(|column| {
            column
                .window_iter()
                .map(|entity| DraggedMember {
                    entity,
                    original: windows.moving_frame(entity).map(|rect| rect.width()),
                    share: windows.width_ratio(entity),
                })
                .collect()
        })
        .unwrap_or_default();
    let home_width = display.map_or(0, |(_, display, dock)| {
        display.actual_display_bounds(dock, &env.config).width()
    });
    for &entity in &held {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(RepositionMarker, VerifyWindowPosition)>();
        }
    }
    debug!(
        window_id = snapshot.window_id,
        column = snapshot.index,
        "Started tiled title-bar drag"
    );
    press.drag = Some(Drag {
        home: press.strip,
        home_width,
        members,
        entered: None,
        crossed: false,
        origin: snapshot.index,
        scrolled_offsets: Vec::new(),
        held,
        _tap_guard: DragFlagGuard::new(tap_flag),
    });
    StartResult::Started
}

fn apply_drag_move(
    press: &mut Press,
    snapshot: &DragSnapshot,
    end: Option<End>,
    strips: &mut DragStrips,
    geometry: &mut ParamSet<(Windows, LandingGeometry)>,
    env: &DragEnv,
    commands: &mut Commands,
) -> Option<Entity> {
    let drag = press.drag.as_mut()?;
    let target = if matches!(end, Some(End::Cancel)) {
        None
    } else {
        destination(
            press.pointer,
            drag,
            &env.displays,
            strips,
            env.desktops.as_deref(),
            &env.manager,
        )
    };
    let dest = target.unwrap_or(drag.home);
    let current = press.strip;
    let drop_slot = strips
        .get(dest)
        .ok()
        .map(|(strip, _, offset, target_offset, ..)| {
            if target.is_some() {
                slot(
                    strip,
                    (dest == current).then_some(snapshot.index),
                    target_offset.map_or(offset.0, |target| target.0).x,
                    snapshot.frame.min.x,
                    &geometry.p0(),
                )
            } else {
                drag.origin
                    .min(strip.len().saturating_sub(usize::from(dest == current)))
            }
        });

    if let Some(drop_slot) = drop_slot {
        if dest == current {
            if snapshot.index != drop_slot
                && let Ok((mut strip, ..)) = strips.get_mut(current)
            {
                strip.move_column(snapshot.index, drop_slot);
            }
        } else {
            let transferred =
                strips
                    .get_many_mut([current, dest])
                    .ok()
                    .and_then(|[mut from, mut to]| {
                        let (_, target_display, dock) = env.displays.get(to.1.parent()).ok()?;
                        from.0
                            .transfer_column(&mut to.0, snapshot.index, drop_slot)
                            .then_some((
                                target_display.id(),
                                target_display
                                    .actual_display_bounds(dock, &env.config)
                                    .width(),
                            ))
                    });
            if let Some((display_id, width)) = transferred {
                let (_, mut bounds) = geometry.p1();
                size_column(drag, dest, width, &mut bounds, commands);
                leave_strip(drag, current, strips, commands);
                press.edge = None;
                press.strip = dest;
                drag.crossed = true;
                debug!(
                    window_id = snapshot.window_id,
                    display_id,
                    column = drop_slot,
                    "Carried tiled column to display"
                );
            }
        }
    }
    if target.is_none() {
        leave_strip(drag, drag.home, strips, commands);
        press.edge = None;
    }
    target
}

/// Scrolls a strip the dragged column left back to where it was before the
/// drag scrolled it.
fn leave_strip(drag: &mut Drag, strip: Entity, strips: &mut DragStrips, commands: &mut Commands) {
    if let Some(index) = drag
        .scrolled_offsets
        .iter()
        .position(|(entity, _)| *entity == strip)
    {
        let (_, original_x) = drag.scrolled_offsets.remove(index);
        scroll_back(strip, original_x, strips, commands);
    }
}

fn restore_scrolled_strips(drag: &Drag, strips: &mut DragStrips, commands: &mut Commands) {
    for &(strip_entity, original_x) in &drag.scrolled_offsets {
        scroll_back(strip_entity, original_x, strips, commands);
    }
}

fn scroll_back(strip: Entity, original_x: i32, strips: &mut DragStrips, commands: &mut Commands) {
    let Ok((_, _, position, target, _, parked, ..)) = strips.get_mut(strip) else {
        return;
    };
    if let Some(mut saved) = parked {
        if saved.origin.x != original_x {
            saved.origin.x = original_x;
        }
        return;
    }
    let destination = target.map_or(position.0, |target| target.0);
    if destination.x != original_x {
        commands.reposition_entity(strip, Origin::new(original_x, destination.y));
    }
}

fn destination(
    pointer: Option<Origin>,
    drag: &mut Drag,
    displays: &Displays,
    strips: &DragStrips,
    desktops: Option<&DesktopCensus>,
    manager: &WindowManager,
) -> Option<Entity> {
    let point = pointer?;
    let under = displays
        .iter()
        .find(|(_, display, _)| display.frame().contains(point));
    // Use the reactive census when available. The older query is a fallback
    // when first entering a display, not a WindowServer round-trip per frame.
    let Some((entity, display, _)) = under else {
        drag.entered = None;
        return None;
    };
    let census_space = desktops.and_then(|census| census.active_space(display.id()));
    if drag.entered.map(|(entity, _)| entity) != Some(entity) {
        let space = census_space.or_else(|| manager.active_display_space(display.id()).ok());
        drag.entered = Some((entity, space));
    }
    let active_space = census_space.or(drag.entered.and_then(|(_, space)| space))?;
    strips
        .iter()
        .filter(|(strip, parent, _, _, _, parked, _, _)| {
            parent.parent() == entity
                && strip.id() == active_space
                && parked.is_none()
                && !strip.is_fullscreen()
        })
        .min_by_key(|(strip, _, _, _, _, _, selected, _)| strip.priority_key(*selected))
        .map(|(.., strip_entity)| strip_entity)
}

fn size_column(
    drag: &Drag,
    dest: Entity,
    width: i32,
    bounds: &mut Query<&mut Bounds>,
    commands: &mut Commands,
) {
    if width <= 0 {
        return;
    }
    for member in &drag.members {
        let new_width = if dest == drag.home {
            member.original
        } else {
            let share = member.share.or_else(|| {
                (drag.home_width > 0)
                    .then(|| {
                        member
                            .original
                            .map(|orig| f64::from(orig) / f64::from(drag.home_width))
                    })
                    .flatten()
            });
            share.map(|share| round_px(share * f64::from(width)).clamp(1, width))
        };
        if let Some(new_width) = new_width
            && let Ok(mut size) = bounds.get_mut(member.entity)
        {
            size.0.x = new_width;
            if let Ok(mut entity_commands) = commands.get_entity(member.entity) {
                entity_commands.try_remove::<ResizeMarker>();
            }
        }
    }
}

fn finish(
    state: &mut WindowDrag,
    strips: &mut DragStrips,
    geometry: &mut LandingGeometry,
    windows: &DragWindows,
    mouse_held: &Query<(Entity, &MouseHeldMarker)>,
    commands: &mut Commands,
) {
    let Some(press) = state.press.take() else {
        return;
    };
    let Some(drag) = press.drag else {
        return;
    };
    // It moved the window. What resizes it next is the layout, not the hand.
    state.hand = None;
    if drag.crossed
        && let Ok((mut home, ..)) = strips.get_mut(drag.home)
        && home.len() == 0
    {
        // Let normal empty-workspace reaping see the source after the drag.
        home.set_changed();
    }
    if drag.crossed {
        ColumnInTransit::spawn(
            drag.members
                .into_iter()
                .map(|member| member.entity)
                .collect(),
            commands,
        );
    }
    let (positions, sizes) = geometry;
    for entity in drag.held {
        if let Ok(mut position) = positions.get_mut(entity) {
            position.set_changed();
        }
        if let Ok(mut size) = sizes.get_mut(entity)
            && windows
                .get(entity)
                .is_ok_and(|(window, ..)| window.frame().size() != size.0)
        {
            size.set_changed();
        }
    }
    for (entity, marker) in mouse_held {
        if marker.0 == press.window
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_despawn();
        }
    }
}

/// Choose the slot nearest the dragged window's left edge. Passing the
/// midpoint of a neighbour moves the dragged column to its other side.
fn slot(
    strip: &LayoutStrip,
    held: Option<usize>,
    mut edge: i32,
    x: i32,
    geometry: &Windows,
) -> usize {
    let mut index = 0;
    for (column_index, column) in strip.columns().enumerate() {
        if Some(column_index) == held {
            continue;
        }
        let width = column
            .width(&|entity| geometry.moving_frame(entity))
            .unwrap_or_default();
        if x <= edge.saturating_add(width / 2) {
            break;
        }
        edge = edge.saturating_add(width);
        index += 1;
    }
    index
}

/// Keeps [`WindowDrag::landing`] at the dragged window's slot in its strip,
/// where the strip is heading, inset by the window's padding. It is `None`
/// with no drag, or while the window is in no strip. A drop can still scroll
/// the strip to bring a slot past the display's edge into view.
fn report_landing(
    mut drag: ResMut<WindowDrag>,
    windows: Query<(&Window, &LayoutPosition, &Bounds, Option<&ResizeMarker>)>,
    strips: Query<(&LayoutStrip, &Position, Option<&RepositionMarker>)>,
) {
    let landing = drag
        .press
        .as_ref()
        .filter(|press| press.drag.is_some())
        .and_then(|press| {
            let (window, layout_position, bounds, resize) = windows.get(press.window).ok()?;
            let (_, position, reposition) = strips
                .iter()
                .find(|(strip, ..)| strip.contains(press.window))?;
            let origin = layout_position.0 + reposition.map_or(position.0, |target| target.0);
            let size = resize.map_or(bounds.0, |resize| resize.0);
            Some((
                window.id(),
                window.inset_frame(IRect::from_corners(origin, origin + size)),
            ))
        });
    if drag.landing != landing {
        drag.landing = landing;
    }
}

#[cfg(test)]
mod edge_tests {
    use super::{IRect, Origin, edge_depth};

    #[test]
    fn the_edge_zone_deepens_toward_the_edge() {
        let bounds = IRect::new(0, 0, 1024, 768);
        let alone = |_| false;
        let depth = |x| edge_depth(Origin::new(x, 300), bounds, alone);
        assert_eq!(depth(500), 0.0);
        assert_eq!(depth(975), 0.0);
        assert_eq!(depth(976), 1.0 / 48.0);
        assert_eq!(depth(1023), 1.0);
        assert_eq!(depth(47), -1.0 / 48.0);
        assert_eq!(depth(48), 0.0);
        assert_eq!(depth(0), -1.0);
        // Rounded up onto the display's far side.
        assert_eq!(depth(1024), 1.0);
        assert_eq!(depth(1030), 0.0);
    }

    #[test]
    fn a_side_with_a_display_beyond_it_doesnt_scroll() {
        let bounds = IRect::new(0, 0, 1024, 768);
        // As display bounds do, it takes in its near side.
        let right_of = |point: Origin| point.x >= 1024 && point.y <= 600;
        let depth = |y| edge_depth(Origin::new(1023, y), bounds, right_of);
        assert_eq!(depth(300), 0.0);
        // Below where the display beyond it ends.
        assert_eq!(depth(700), 1.0);
        assert_eq!(edge_depth(Origin::new(0, 300), bounds, right_of), -1.0);
    }
}

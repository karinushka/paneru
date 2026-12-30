use std::cmp::Reverse;
use std::time::Duration;

use bevy::app::{PostUpdate, PreUpdate};
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, Or, With, Without};
use bevy::ecs::schedule::common_conditions::{on_message, resource_changed};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition};
use bevy::ecs::system::{Commands, Query, Res, ResMut, Single, SystemParam};
use bevy::math::IRect;
use tracing::{Level, instrument};
use tracing::{debug, error, info};

mod query;

use crate::config::Config;
use crate::config::snippet::{RuleSubject, SnippetDialect, window_rule_snippet};
use crate::ecs::drag::ColumnInTransit;
use crate::ecs::focus::{FocusHistory, PageHapticRequest, PromoteFloatingLayer};
use crate::ecs::layout::{
    Column, LayoutStrip, MIN_WINDOW_HEIGHT, StackItem, adopt_column_width_share,
    clamp_origin_to_viewport, resize_column_width, strip_signature,
};
use crate::ecs::overview::{OverviewInput, OverviewKeyboard};
use crate::ecs::params::{ActiveDisplay, ActiveDisplayMut, Windows};
use crate::ecs::scroll::{PageFocusRequest, PageGestureState, PageInFlight};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, AwaitResize, Bounds, DockPosition, FocusedMarker,
    FullWidthMarker, ManualStripOffset, NativeFullscreenMarker, Position, RaiseWindow,
    RepositionMarker, ResizeAnchor, ResizeMarker, Scrolling, SelectedVirtualMarker,
    SendMessageTrigger, SpawnCommandsExt, Timeout, Unmanaged, WidthRatio,
};
use crate::events::{Event, InputEvent};
use crate::manager::{Application, Display, Origin, Size, Window, WindowManager, origin_from};
use crate::platform::WorkspaceId;
use crate::util::round_px;

pub use crate::types::commands::{
    Command, DesktopAssignTarget, DesktopOperation, DesktopPinTarget, DesktopTarget, Direction,
    MouseMove, MoveFocus, Operation, ResizeDirection,
};

/// The strips that are selected on their display but not the one on screen —
/// the parked virtual workspaces a window can be handed off to.
type OffscreenStrips<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static mut LayoutStrip, &'static ChildOf),
    (With<SelectedVirtualMarker>, Without<ActiveWorkspaceMarker>),
>;

/// Every strip alongside the two flags that say where it sits: whether it is the
/// one currently on screen, and whether it is its display's selected virtual
/// workspace.
type StripsWithVisibility<'w, 's> = Query<
    'w,
    's,
    (
        &'static ChildOf,
        &'static LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
>;

/// Current position, any pending reposition target, and scroll state for each `LayoutStrip`.
type StripPositions<'w, 's> = Query<
    'w,
    's,
    (
        &'static Position,
        Option<&'static RepositionMarker>,
        Option<&'static Scrolling>,
    ),
    With<LayoutStrip>,
>;

#[derive(SystemParam)]
struct PagingFocusParams<'w, 's> {
    page_requests: MessageReader<'w, 's, PageFocusRequest>,
    page_state: ResMut<'w, PageGestureState>,
    config: Res<'w, Config>,
    strip_positions: StripPositions<'w, 's>,
    haptics: MessageWriter<'w, PageHapticRequest>,
    focus_history: Option<Res<'w, FocusHistory>>,
}

impl PagingFocusParams<'_, '_> {
    fn read_focus_request(&mut self, overview_owns_input: bool) -> Option<Direction> {
        let dispatched = matches!(self.page_state.in_flight, Some(PageInFlight::Dispatched));
        if overview_owns_input {
            self.page_requests.clear();
            if dispatched {
                self.page_state.in_flight = None;
            }
            return None;
        }
        let generation = self.page_state.generation;
        self.page_requests
            .read()
            .find(|request| dispatched && request.generation == generation)
            .map(|request| request.direction.clone())
    }
}

/// Returns a strip's target `y` coordinate: its pending `RepositionMarker`
/// destination while animating, or its current `Position` when stationary.
fn strip_target_y(strip_entity: Entity, strips: &StripPositions) -> Option<i32> {
    strips
        .get(strip_entity)
        .ok()
        .map(|(position, moving, _)| moving.map_or(position.0.y, |RepositionMarker(to)| to.y))
}

fn has_command_event(mut events: MessageReader<Event>) -> bool {
    crate::ecs::drain_any_message(&mut events, |event| matches!(event, Event::Command { .. }))
}

fn should_move_focus(mut events: MessageReader<Event>, page_state: Res<PageGestureState>) -> bool {
    let has_command =
        crate::ecs::drain_any_message(&mut events, |event| matches!(event, Event::Command { .. }));
    has_command || matches!(page_state.in_flight, Some(PageInFlight::Dispatched))
}

fn has_menu_bar_command(mut events: MessageReader<Event>) -> bool {
    crate::ecs::drain_any_message(&mut events, |event| {
        matches!(
            event,
            Event::Command {
                command: Command::MenuBar(_)
            }
        )
    })
}

fn has_layout_ops_event(mut events: MessageReader<Event>) -> bool {
    crate::ecs::drain_any_message(&mut events, |event| {
        matches!(
            event,
            Event::Apply { .. }
                | Event::Command {
                    command: Command::Layout(_)
                }
        )
    })
}

fn has_script_state_event(mut events: MessageReader<Event>) -> bool {
    crate::ecs::drain_any_message(&mut events, |event| {
        matches!(event, Event::ScriptState { .. })
    })
}

pub fn register_commands(app: &mut bevy::app::App) {
    app.init_resource::<crate::menubar::MenuBarVisibility>()
        .add_systems(
            PreUpdate,
            crate::menubar::menu_bar_command_handler
                .in_set(crate::ecs::PreUpdateSet::Dispatch)
                .run_if(has_menu_bar_command),
        )
        .add_systems(
            PostUpdate,
            crate::menubar::save_menu_bar_preference
                .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
                .run_if(resource_changed::<crate::menubar::MenuBarVisibility>),
        );
    // Registered here (not with the Lua systems) and in every build: an IPC
    // client's `Request::WindowSetApply` / `Request::Apply` needs no embedded
    // interpreter, and the mock harness exercises it without one.
    app.add_message::<crate::ecs::layout_ops::LayoutOpsProcessed>();
    app.add_systems(
        PreUpdate,
        crate::ecs::layout_ops::apply_layout_ops
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .after(OverviewInput)
            .run_if(has_layout_ops_event),
    );
    app.init_resource::<crate::ecs::layout_ops::LayoutWaiters>();
    app.add_systems(
        PostUpdate,
        crate::ecs::layout_ops::answer_layout_waiters
            .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
            .run_if(
                // This reader's cursor is the condition's own, so reading here
                // leaves the system's events to it.
                |mut events: MessageReader<Event>,
                 pending: Res<crate::ecs::layout_ops::LayoutWaiters>| {
                    let has_await = crate::ecs::drain_any_message(&mut events, |event| {
                        matches!(event, Event::AwaitLayout { .. })
                    });
                    !pending.is_empty() || has_await
                },
            ),
    );

    query::register_query_commands(app);
    // Empty store so the mock harness and saveless runs still have one to
    // answer from; the real app overwrites it from disk.
    app.init_resource::<crate::ecs::script_state::ScriptStateStore>();
    app.add_systems(
        PreUpdate,
        crate::ecs::script_state::script_state_handler
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(has_script_state_event),
    );
    app.add_systems(
        PreUpdate,
        (
            command_quit_handler,
            command_restart_handler,
            print_internal_state_handler,
            mouse_to_next_display,
            resize_window,
            resize_window_vertical,
            command_center_window,
            full_width_window,
            to_next_display,
            equalize_column,
            balance_strip,
            manage_window,
            stack_windows_handler,
            command_focus_unmanaged,
            command_focus_managed,
            command_raise_floating,
            command_toggle_floating_layer,
            command_swap_focus,
            snap_window,
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .after(OverviewInput)
            .run_if(has_command_event),
    );
    app.add_systems(
        PreUpdate,
        command_move_focus
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .after(OverviewInput)
            .run_if(should_move_focus),
    );
    // A separate registration because the tuple above is near Bevy's
    // 20-system limit.
    //
    // A default dialect so the mock harness has one; the real app overwrites it
    // once it knows whether a Lua script took over the configuration.
    app.init_resource::<SnippetDialect>();
    app.add_systems(
        PreUpdate,
        (
            copy_window_rule,
            toggle_tabbed_display_handler,
            consume_windows_handler,
            expel_windows_handler,
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .after(OverviewInput)
            .run_if(has_command_event),
    );
    app.add_systems(
        PreUpdate,
        cancel_resize_intent
            .after(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>.or_eager(on_message::<InputEvent>)),
    );
    app.add_observer(cancel_resize_intent_on_focus);
}

type ResizeIntents<'w, 's> = Query<'w, 's, Entity, Or<(With<ResizeAnchor>, With<AwaitResize>)>>;

fn cancel_resize_intent(
    mut messages: MessageReader<Event>,
    mut inputs: MessageReader<InputEvent>,
    intents: ResizeIntents,
    focused: Query<&Window, With<FocusedMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    if intents.is_empty() {
        messages.clear();
        inputs.clear();
        return;
    }
    let focused_id = focused.single().ok().map(|window| window.id());
    let mut interrupted = false;
    let layout_ops_interrupt = |ops: &[crate::types::windowset::LayoutOp]| {
        ops.iter().any(|op| {
            !matches!(
                op,
                crate::types::windowset::LayoutOp::SetWidth { window, .. }
                    if Some(*window) == focused_id
            )
        })
    };
    for event in messages.read() {
        interrupted |= match &event {
            Event::Command { command } => match command {
                Command::Window(
                    Operation::Resize(_)
                    | Operation::ResizeStep(_)
                    | Operation::SetWidth(_)
                    | Operation::ResizeVertical(_)
                    | Operation::ResizeVerticalStep(_)
                    | Operation::FullWidth,
                )
                | Command::PrintState
                | Command::Lua(_) => false,
                Command::Layout(ops) => layout_ops_interrupt(ops),
                _ => true,
            },
            Event::Apply { ops, .. } => layout_ops_interrupt(ops),
            _ => false,
        };
    }
    let mouse_resize = config.mouse_resize_modifier();
    for InputEvent(event) in inputs.read() {
        interrupted |= match &event {
            Event::Swipe { .. }
            | Event::Scroll { .. }
            | Event::VerticalSwipe { .. }
            | Event::VerticalScrollTick { .. }
            | Event::MouseDragged { .. } => true,
            Event::MouseMoved { modifiers, .. } => {
                mouse_resize.is_some_and(|modifier| modifier.matches(*modifiers))
            }
            _ => false,
        };
    }
    if interrupted {
        for entity in intents {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(ResizeAnchor, AwaitResize)>();
            }
        }
    }
}

fn cancel_resize_intent_on_focus(
    _trigger: On<Add<FocusedMarker>>,
    intents: ResizeIntents,
    mut commands: Commands,
) {
    for entity in intents {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(ResizeAnchor, AwaitResize)>();
        }
    }
}

/// Where the handlers of window commands (`window …`) read them from.
///
/// While the overview owns keyboard input, it handles directional navigation
/// and window commands leave the underlying layout alone.
#[derive(SystemParam)]
pub struct WindowCommands<'w, 's> {
    messages: MessageReader<'w, 's, Event>,
    overview: OverviewKeyboard<'w>,
}

pub fn filter_window_operations<'a, F: Fn(&Operation) -> bool>(
    commands: &'a mut WindowCommands,
    filter: F,
) -> impl Iterator<Item = &'a Operation> {
    let held = commands.overview.owns_input();
    commands.messages.read().filter_map(move |event| {
        if let Event::Command {
            command: Command::Window(op),
        } = &event
            && !held
            && filter(op)
        {
            Some(op)
        } else {
            None
        }
    })
}

/// Retrieves a window `Entity` in a specified direction relative to a `current_window_id` within a `LayoutStrip`.
///
/// # Arguments
///
/// * `direction` - The direction (e.g., `West`, `East`, `First`, `Last`, `North`, `South`).
/// * `current_window_id` - The `Entity` of the current window.
/// * `strip` - A reference to the `LayoutStrip` to search within.
///
/// # Returns
///
/// `Some(Entity)` with the found window's entity, otherwise `None`.
#[instrument(level = Level::DEBUG, ret)]
pub(crate) fn get_window_in_direction(
    direction: &Direction,
    entity: Entity,
    strip: &LayoutStrip,
) -> Option<Entity> {
    let index = strip.position_of(entity)?;

    match direction {
        Direction::West => strip.left_neighbour(entity),
        Direction::East => strip.right_neighbour(entity),

        Direction::First => strip.first(),
        Direction::Last => strip.last(),
        Direction::Nth(index) => strip.column_at(*index),

        Direction::North => match strip.column(index)? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| (index > 0).then(|| stack.get(index - 1)).flatten())
                .and_then(StackItem::top),
        },

        Direction::South => match strip.column(index)? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| {
                    (index < stack.len() - 1)
                        .then(|| stack.get(index + 1))
                        .flatten()
                })
                .and_then(StackItem::top),
        },
    }
}

/// 45° direction cone, closest by squared Euclidean distance.
/// `First` / `Last` are strip-only and return `None`.
fn pick_nearest_in_direction(
    direction: &Direction,
    focused_center: bevy::math::IVec2,
    candidates: impl IntoIterator<Item = (Entity, bevy::math::IVec2)>,
) -> Option<Entity> {
    candidates
        .into_iter()
        .filter_map(|(entity, center)| {
            let dx = center.x - focused_center.x;
            let dy = center.y - focused_center.y;
            let in_direction = match direction {
                Direction::East => dx > 0 && dy.abs() <= dx.abs(),
                Direction::West => dx < 0 && dy.abs() <= dx.abs(),
                Direction::North => dy < 0 && dx.abs() <= dy.abs(),
                Direction::South => dy > 0 && dx.abs() <= dy.abs(),
                Direction::First | Direction::Last | Direction::Nth(_) => return None,
            };
            in_direction.then_some((entity, dx * dx + dy * dy))
        })
        .min_by_key(|(_, dist_sq)| *dist_sq)
        .map(|(entity, _)| entity)
}

/// The display that lies in `direction` from the display bounded by `from` in
/// the physical arrangement, or `None` for `First`, `Last`, and `Nth`.
///
/// Candidates lie wholly on that side. One that shares an edge range with
/// `from` beats one that is only diagonal. Then the nearest by edge gap wins,
/// so a display behind another is never picked over it. Then the longest shared
/// edge, the nearest center, and the lowest `display` value, so ties do not
/// depend on query order.
fn display_in_compass_direction(
    direction: &Direction,
    from: IRect,
    displays: impl IntoIterator<Item = (u32, IRect)>,
) -> Option<u32> {
    let shared = |a: (i32, i32), b: (i32, i32)| (a.1.min(b.1) - a.0.max(b.0)).max(0);
    displays
        .into_iter()
        .filter_map(|(display, bounds)| {
            let horizontal = shared((bounds.min.x, bounds.max.x), (from.min.x, from.max.x));
            let vertical = shared((bounds.min.y, bounds.max.y), (from.min.y, from.max.y));
            let (gap, edge) = match direction {
                Direction::East => (bounds.min.x - from.max.x, vertical),
                Direction::West => (from.min.x - bounds.max.x, vertical),
                Direction::North => (from.min.y - bounds.max.y, horizontal),
                Direction::South => (bounds.min.y - from.max.y, horizontal),
                Direction::First | Direction::Last | Direction::Nth(_) => return None,
            };
            let distance = (bounds.center() - from.center())
                .as_i64vec2()
                .length_squared();
            (gap >= 0).then_some((edge == 0, gap, Reverse(edge), distance, display))
        })
        .min()
        .map(|(.., display)| display)
}

/// Floating windows of `workspace_id` that are on `display_bounds`.
pub(crate) fn visible_floating_entities(
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Vec<Entity> {
    let candidates: Vec<(crate::platform::WinID, Entity)> = windows
        .floating_iter()
        .filter_map(|(window, entity)| {
            let frame = windows.frame(entity)?;
            (!display_bounds.intersect(frame).is_empty()).then_some((window.id(), entity))
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let workspace_window_ids: std::collections::HashSet<_> = window_manager
        .windows_in_workspace(workspace_id)
        .ok()
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default();

    candidates
        .into_iter()
        .filter_map(|(window_id, entity)| {
            workspace_window_ids.contains(&window_id).then_some(entity)
        })
        .collect()
}

fn nearest_float_in_direction(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Option<Entity> {
    let focused_center = windows.frame(focused_entity)?.center();

    let candidates =
        visible_floating_entities(windows, window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|entity| *entity != focused_entity)
            .filter_map(|entity| windows.frame(entity).map(|frame| (entity, frame.center())));

    pick_nearest_in_direction(direction, focused_center, candidates)
}

/// Handles the "focus" command, moving focus to a window in a specified direction.
///
/// # Arguments
///
/// * `direction` - The `Direction` to move focus (e.g., `Direction::East`).
/// * `current_window` - The `Entity` of the currently focused `Window`.
/// * `strip` - A reference to the active `LayoutStrip`.
/// * `windows` - A query for all `Window` components.
///
/// # Returns
///
/// `Some(Entity)` with the entity of the newly focused window, otherwise `None`.
pub(crate) fn focus_with_verification(
    entity: Entity,
    focused_entity: Option<Entity>,
    paging: Option<&mut PageGestureState>,
    commands: &mut Commands,
) {
    if focused_entity != Some(entity)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        if let Some(paging) = paging {
            paging.await_focus(entity);
        }
        entity_commands.try_insert((
            crate::ecs::VerifyFocus::default(),
            Timeout::for_component::<crate::ecs::VerifyFocus>(
                crate::ecs::focus::VERIFY_FOCUS_TIMEOUT,
            ),
        ));
    }
    commands.focus_entity(entity, true);
}

fn active_focus_candidate(
    direction: &Direction,
    focused_entity: Entity,
    active_strip: &LayoutStrip,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    history: Option<&FocusHistory>,
) -> Option<Entity> {
    let column_index = match direction {
        Direction::First => Some(0),
        Direction::Last => Some(active_strip.len().checked_sub(1)?),
        Direction::Nth(index) => Some(*index),
        Direction::East | Direction::West | Direction::North | Direction::South => None,
    };
    if let Some(index) = column_index {
        let landing = active_strip.column_at(index)?;
        if let Some(history) = history
            && !active_strip.is_tabbed_display(landing)
            && let Some(column @ Column::Stack(_)) = active_strip.columns().nth(index)
        {
            return history.last_focused_in(column);
        }
        return Some(landing);
    }

    // Enter the active strip from the appropriate side when focus is outside it.
    if !active_strip.contains(focused_entity) {
        return match direction {
            Direction::East => active_strip.first(),
            Direction::West => active_strip.last(),
            _ => None,
        };
    }

    get_window_in_direction(direction, focused_entity, active_strip).or_else(|| {
        // At the right edge going East, enter the fullscreen workspaces.
        (matches!(direction, Direction::East)
            && active_strip.right_neighbour(focused_entity).is_none())
        .then(|| {
            workspaces
                .iter()
                .find(|(strip, _, fullscreen)| {
                    fullscreen.is_some() && strip.id() != active_strip.id()
                })
                .and_then(|(strip, _, _)| strip.first())
        })
        .flatten()
    })
}

fn command_move_focus(
    mut messages: WindowCommands,
    windows: Windows,
    workspaces: Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    mut paging: PagingFocusParams,
    mut commands: Commands,
) {
    let overview_owns_input = messages.overview.owns_input();
    let Some((direction, is_page)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Focus(_)))
            .find_map(|op| match op {
                Operation::Focus(direction) => Some((direction.clone(), false)),
                _ => None,
            })
            .or_else(|| {
                paging
                    .read_focus_request(overview_owns_input)
                    .map(|direction| (direction, true))
            })
    else {
        return;
    };
    let direction = &direction;
    if is_page {
        paging.page_state.in_flight = None;
    }

    let active_strip = active_display.active_strip();

    // On a fullscreen space, swap to the last column in the workspace.
    if let Some(fullscreen) = active_display.fullscreen()
        && matches!(direction, Direction::West)
    {
        focus_from_fullscreen(
            fullscreen,
            &workspaces,
            &windows,
            is_page,
            &mut paging.page_state,
            &mut commands,
        );
        return;
    }

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };

    if let Some((_, _, Some(Unmanaged::Floating))) = windows.get_managed(focused_entity)
        && !matches!(direction, Direction::Nth(_))
    {
        if let Some(entity) = nearest_float_in_direction(
            direction,
            focused_entity,
            &windows,
            &window_manager,
            active_strip.id(),
            active_display.bounds(),
        ) {
            focus_with_verification(
                entity,
                Some(focused_entity),
                is_page.then_some(&mut *paging.page_state),
                &mut commands,
            );
        }
        return;
    }

    if is_page
        && reveal_clipped_page(
            direction,
            focused_entity,
            &windows,
            &active_display,
            &mut paging,
            &mut commands,
        )
    {
        return;
    }

    if let Some(entity) = active_focus_candidate(
        direction,
        focused_entity,
        active_strip,
        &workspaces,
        paging.focus_history.as_deref(),
    ) {
        focus_with_verification(
            entity,
            Some(focused_entity),
            is_page.then_some(&mut *paging.page_state),
            &mut commands,
        );
        // Explicitly reshuffle so the target window is brought into view.
        // This avoids a race where focus-follows-mouse leaves skip_reshuffle
        // set, causing the WindowFocused handler to skip the reshuffle.
        commands.reshuffle_around(entity);
        return;
    }

    let Some(target) =
        display_in_direction(active_display.bounds(), active_display.other(), direction)
    else {
        return;
    };
    debug!("moving focus to display {target}");
    commands.trigger(SendMessageTrigger(Event::Command {
        command: Command::Mouse(MouseMove::ToDisplay(target)),
    }));
}

fn display_in_direction<'a>(
    bounds: IRect,
    others: impl Iterator<Item = &'a Display>,
    direction: &Direction,
) -> Option<u32> {
    if !matches!(direction, Direction::North | Direction::South) {
        return None;
    }
    others
        .filter(|display| match direction {
            Direction::North => display.bounds().min.y < bounds.min.y,
            Direction::South => display.bounds().min.y > bounds.min.y,
            _ => false,
        })
        .min_by_key(|display| (display.bounds().min.y - bounds.min.y).abs())
        .map(Display::id)
}

fn focus_from_fullscreen(
    fullscreen: &NativeFullscreenMarker,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    windows: &Windows,
    is_page: bool,
    page_state: &mut PageGestureState,
    commands: &mut Commands,
) {
    let mut strip = workspaces
        .iter()
        .find_map(|(strip, entity, _)| (entity == fullscreen.layout_strip).then_some(strip));
    if strip.is_none() {
        strip = workspaces
            .iter()
            .find_map(|(strip, _, _)| (strip.id() == fullscreen.workspace_id).then_some(strip));
    }

    if let Some(entity) = strip.and_then(LayoutStrip::last) {
        debug!("fullscreen: swap raising {entity}");
        focus_with_verification(
            entity,
            windows.focused().map(|(_, e)| e),
            is_page.then_some(page_state),
            commands,
        );
    }
}

fn select_floating_target(
    focus_history: &FocusHistory,
    workspace_id: WorkspaceId,
    visible_floats: &[Entity],
) -> Option<Entity> {
    focus_history
        .last_floating(workspace_id)
        .filter(|entity| visible_floats.contains(entity))
        .or_else(|| visible_floats.first().copied())
}

fn select_managed_target(
    focus_history: &FocusHistory,
    workspace_id: WorkspaceId,
    active_strip: &LayoutStrip,
) -> Option<Entity> {
    focus_history
        .last_managed(workspace_id)
        .filter(|entity| active_strip.contains(*entity))
        .or_else(|| active_strip.first())
}

fn command_focus_unmanaged(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusUnmanaged))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let workspace_id = active_display.active_strip().id();
    let visible_floats =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds);

    if let Some(entity) = select_floating_target(&focus_history, workspace_id, &visible_floats) {
        commands.focus_entity(entity, true);
    }
}

fn command_focus_managed(
    mut messages: WindowCommands,
    active_display: ActiveDisplay,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusManaged))
        .next()
        .is_none()
    {
        return;
    }

    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();

    if let Some(entity) = select_managed_target(&focus_history, workspace_id, active_strip) {
        commands.focus_entity(entity, true);
        commands.reshuffle_around(entity);
    }
}

/// Focuses `target` synchronously on the main thread before enqueueing ordered
/// `RaiseWindow` calls for the floating tier. Making `target`'s app frontmost
/// first demotes the previously focused app so `kAXRaiseAction` on sibling
/// floats can lift them above it, and raising `target` last keeps it on top.
fn raise_floating_tier(
    target: Option<Entity>,
    visible_floats: impl IntoIterator<Item = Entity>,
    commands: &mut Commands,
) {
    let Some(target) = target else {
        return;
    };
    commands.focus_entity(target, false);
    for entity in visible_floats
        .into_iter()
        .filter(|&entity| entity != target)
    {
        commands.trigger(RaiseWindow {
            entity,
            with_strip: false,
        });
    }
    commands.trigger(RaiseWindow {
        entity: target,
        with_strip: false,
    });
}

fn command_raise_floating(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::RaiseFloating))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();
    let visible_floats: Vec<Entity> =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|&entity| !active_strip.contains(entity))
            .collect();

    let target = select_floating_target(&focus_history, workspace_id, &visible_floats);

    if target.is_some() {
        commands.trigger(PromoteFloatingLayer(Some(workspace_id)));
    }
    raise_floating_tier(target, visible_floats, &mut commands);
}

/// Focus-and-raise are deliberately coupled here: macOS AX raise can't lift a
/// window above another app's frontmost window, so the target's app must be
/// made frontmost. Other windows in the new top tier are raised within their
/// own apps' stacks as a best-effort.
fn command_toggle_floating_layer(
    mut messages: WindowCommands,
    active_display: ActiveDisplay,
    mut focus_history: ResMut<FocusHistory>,
    window_manager: Res<WindowManager>,
    windows: Windows,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleFloatingLayer)
    })
    .next()
    .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();

    let visible_floats: Vec<Entity> =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|&entity| !active_strip.contains(entity))
            .collect();
    let floating_target = select_floating_target(&focus_history, workspace_id, &visible_floats);
    let managed_target = select_managed_target(&focus_history, workspace_id, active_strip);

    // When both tiers exist on this workspace, switch directly to the opposite
    // tier of the currently focused window (one press in either direction, even
    // after manual focus via click, Cmd-Tab, or FFM). Fall back to flipping
    // the remembered layer state when one tier is empty or focus lives elsewhere.
    let desired_front = match windows.focused().map(|(_, entity)| entity) {
        Some(entity) if visible_floats.contains(&entity) && managed_target.is_some() => Some(false),
        Some(entity) if active_strip.contains(entity) && floating_target.is_some() => Some(true),
        _ => None,
    };

    let floating_front = focus_history.toggle_floating_front(workspace_id, desired_front);

    if floating_front {
        raise_floating_tier(floating_target, visible_floats, &mut commands);
    } else if let Some(entity) = managed_target {
        commands.focus_entity(entity, false);
        commands.trigger(RaiseWindow {
            entity,
            with_strip: true,
        });
    }

    debug!("floating layer -> front: {floating_front}");
}

/// Handles the "swap" command, swapping the positions of the current window with another window in a specified direction.
///
/// # Arguments
///
/// * `direction` - The `Direction` to swap the window (e.g., `Direction::West`).
/// * `current` - The `Entity` of the currently focused `Window`.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` representing the active display.
/// * `windows` - A mutable query for all `Window` components.
/// * `commands` - Bevy commands to trigger events.
///
/// # Returns
///
/// `Some(Entity)` with the entity that was swapped with, otherwise `None`.
#[instrument(level = Level::DEBUG, skip_all)]
fn command_swap_focus(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    let Some(Operation::Swap(direction)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Swap(_))).next()
    else {
        return;
    };

    enum SwapPlan {
        Stack {
            index: usize,
            pos_a: usize,
            pos_b: usize,
        },
        Columns {
            index: usize,
            new_index: usize,
        },
    }

    let strip_ref = active_display.strip();
    let plan = (|| {
        let (_, current) = windows.focused()?;
        let index = strip_ref.position_of(current)?;
        // Reordering tabs North/South is invisible (only the active tab is
        // shown), so fall through to the cross-display fallback instead.
        if matches!(direction, Direction::North | Direction::South)
            && strip_ref.is_tabbed_display(current)
        {
            return None;
        }
        let other_window = get_window_in_direction(direction, current, strip_ref)?;
        let new_index = strip_ref.position_of(other_window)?;
        debug!(
            "swap {direction:?}: current={current} idx={index}, other={other_window} idx={new_index}, strip_len={}",
            strip_ref.len()
        );
        if index == new_index {
            let Column::Stack(stack) = strip_ref.column(index)? else {
                return None;
            };
            let pos_a = stack.iter().position(|i| i.contains(current))?;
            let pos_b = stack.iter().position(|i| i.contains(other_window))?;
            Some((
                current,
                SwapPlan::Stack {
                    index,
                    pos_a,
                    pos_b,
                },
            ))
        } else {
            Some((current, SwapPlan::Columns { index, new_index }))
        }
    })();

    let swapped = plan.map(|(current, plan)| {
        let active_strip = active_display.active_strip();
        match plan {
            SwapPlan::Stack {
                index,
                pos_a,
                pos_b,
            } => {
                if let Some(Column::Stack(stack)) = active_strip.get_column_mut(index) {
                    stack.swap(pos_a, pos_b);
                }
            }
            SwapPlan::Columns { index, new_index } => {
                active_strip.move_column(index, new_index);
            }
        }
        current
    });

    // Keep the focused window on-screen, but don't anchor it: if its new
    // layout slot is already visible with the strip where it is, the strip
    // stays put and per-window animation slides the window into the slot.
    // Only when the slot would fall off the edge does the strip scroll —
    // and only by the shortfall.
    if let Some(window) = swapped {
        commands.ensure_visible(window);
    } else {
        debug!(
            "swap {direction:?}: handler returned None (focused={:?}, strip_len={})",
            windows.focused().map(|(_, e)| e),
            active_display.strip().len()
        );
    }

    // Only fall through to the neighbouring display when there was nothing to
    // swap with in the first place. Re-querying the strip here would look at
    // the layout *after* the swap, where the window has by definition no
    // neighbour left in that direction - which sent every successful vertical
    // swap straight on to the other display.
    if swapped.is_none() {
        let bounds = active_display.bounds();
        let Some(target) = display_in_direction(bounds, active_display.other(), direction) else {
            return;
        };
        debug!("swapping window to display {target}");
        commands.trigger(SendMessageTrigger(Event::Command {
            command: Command::Window(Operation::ToDisplay(target, MoveFocus::Follow)),
        }));
    }
}

/// Records that the user placed this strip's offset by hand, so
/// `reshuffle_layout_strip` keeps it instead of re-deriving one from the
/// focused window's frame. The mark is dropped again as soon as the strip's
/// shape changes, the user swipes, or a window has to be scrolled into view.
fn mark_manual_offset(
    strip_entity: Entity,
    strip: &LayoutStrip,
    windows: &Windows,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
        entity_commands.try_insert(ManualStripOffset {
            signature: strip_signature(strip, windows),
        });
    }
}

/// Centers the focused window on the active display.
fn command_center_window(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    strips: StripPositions,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Center))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity)) = windows.focused()
        && let Some(size) = windows.size(entity)
        && let Some(mut origin) = windows.origin(entity)
    {
        let center = active_display.bounds().center().x;
        origin.x = center - size.x / 2;

        if active_display.active_strip().contains(entity)
            && let Some(layout_position) = windows.layout_position(entity)
        {
            // Directly reposition the strip (bypasses hidden_ratio check), and
            // record the placement as deliberate so a later reshuffle — a
            // repeated focus event, a return from another display — does not
            // re-derive the offset and undo the centering.
            let strip_entity = active_display.active_strip_entity();
            let mut strip_position = origin - layout_position.0;
            // Centering is horizontal only. Keep the strip's target y so centering
            // mid-way through a workspace switch does not strand the strip partway
            // up from its parked corner.
            if let Some(target_y) = strip_target_y(strip_entity, &strips) {
                strip_position.y = target_y;
            }
            commands.reposition_entity(strip_entity, strip_position);
            mark_manual_offset(
                strip_entity,
                active_display.active_strip(),
                &windows,
                &mut commands,
            );
        } else {
            commands.reposition_entity(entity, origin);
        }

        // Centering moves the window, not the pointer, unless the pointer is
        // asked to follow focus. Warping regardless also re-associates the
        // pointer, which undoes a hold another app has on it mid-gesture.
        if config.mouse_follows_focus() {
            window_manager.warp_mouse(active_display.bounds().center());
        }
    }
}

/// Selects the next preset ratio in `direction` from ascending `presets`, using
/// a `0.05` dead-band so floating-point noise never re-picks the current preset.
fn next_preset_ratio(
    presets: &[f64],
    current_ratio: f64,
    direction: ResizeDirection,
    cycle: bool,
) -> f64 {
    let fallback = *presets.first().unwrap_or(&0.5);
    match direction {
        ResizeDirection::Grow => presets
            .iter()
            .copied()
            .find(|&r| r > current_ratio + 0.05)
            .unwrap_or_else(|| {
                if cycle {
                    fallback
                } else {
                    *presets.last().unwrap_or(&fallback)
                }
            }),
        ResizeDirection::Shrink => presets
            .iter()
            .rev()
            .copied()
            .find(|&r| r < current_ratio - 0.05)
            .unwrap_or_else(|| {
                if cycle {
                    *presets.last().unwrap_or(&fallback)
                } else {
                    fallback
                }
            }),
    }
}

/// Resizes the focused window to the next or previous preset column width, or
/// by one `window_resize_step` of the viewport width.
///
/// # Arguments
///
/// * `active_display` - A mutable reference to the `Display` resource.
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for all `Window` components.
/// * `commands` - Bevy commands to trigger events.
/// * `config` - The `Config` resource.
fn resize_window(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
    mut layout_ops_processed: MessageWriter<crate::ecs::layout_ops::LayoutOpsProcessed>,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::Resize(_) | Operation::ResizeStep(_) | Operation::SetWidth(_)
        )
    })
    .next() else {
        return;
    };

    let Some((frame, entity)) = windows
        .focused()
        .and_then(|(_, entity)| windows.frame(entity).zip(Some(entity)))
    else {
        return;
    };

    let viewport = active_display.actual_bounds(&config);
    // Pending resizes count: a press during the animation must advance from the
    // width already requested, not a mid-animation width.
    let pending_width = windows.moving_frame(entity).unwrap_or(frame).width();
    let current_ratio = f64::from(pending_width) / f64::from(viewport.width());
    let widths = config.preset_column_widths();
    let cycle = config.window_resize_cycle();
    let next_ratio = match operation {
        Operation::SetWidth(ratio) if ratio.is_finite() && *ratio > 0.0 => *ratio,
        Operation::Resize(direction) => {
            next_preset_ratio(&widths, current_ratio, *direction, cycle)
        }
        Operation::ResizeStep(direction) => {
            let step = config.window_resize_step();
            step_ratio(current_ratio, *direction, step, step)
        }
        _ => return,
    };

    let new_width = round_px(next_ratio * f64::from(viewport.width()));
    resize_column_width(
        active_display.active_strip(),
        entity,
        new_width,
        next_ratio,
        &windows,
        &mut commands,
    );
    commands.reshuffle_around(entity);
    if matches!(operation, Operation::SetWidth(_)) {
        layout_ops_processed.write(crate::ecs::layout_ops::LayoutOpsProcessed);
    }
}

/// One step from `ratio` in `direction`, kept between `min_ratio` and the full
/// viewport. A ratio already outside that range never moves further out of it.
fn step_ratio(ratio: f64, direction: ResizeDirection, step: f64, min_ratio: f64) -> f64 {
    match direction {
        ResizeDirection::Grow => (ratio + step).min(ratio.max(1.0)),
        ResizeDirection::Shrink => (ratio - step).max(ratio.min(min_ratio)),
    }
}

/// Cycles the focused window's height through `preset_stack_heights`, or
/// changes it by one `window_resize_step` of the viewport height, letting the
/// neighbour below (or above, when the window is last) absorb the difference.
///
/// Only stacks are eligible: `binpack_heights` stretches a column's lone member
/// to the full strip height, so a height written anywhere else is overwritten on
/// the next layout pass.
fn resize_window_vertical(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some((direction, stepped)) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::ResizeVertical(_) | Operation::ResizeVerticalStep(_)
        )
    })
    .find_map(|op| match *op {
        Operation::ResizeVertical(direction) => Some((direction, false)),
        Operation::ResizeVerticalStep(direction) => Some((direction, true)),
        _ => None,
    }) else {
        return;
    };

    let Some((_, entity)) = windows.focused() else {
        return;
    };

    let strip = active_display.active_strip();
    if strip.is_tabbed_display(entity) {
        return;
    }
    let Some(Column::Stack(items)) = strip.column_of(entity) else {
        return;
    };
    let Some(position) = items.iter().position(|item| item.contains(entity)) else {
        return;
    };
    let neighbour = if position + 1 < items.len() {
        position + 1
    } else if position > 0 {
        position - 1
    } else {
        return;
    };

    // Pending resizes count: holding the key down must keep advancing through
    // the presets instead of re-reading a mid-animation height.
    let Some((frame, neighbour_frame)) = items[position]
        .top()
        .and_then(|entity| windows.moving_frame(entity))
        .zip(
            items[neighbour]
                .top()
                .and_then(|entity| windows.moving_frame(entity)),
        )
    else {
        return;
    };

    let pair = frame.height() + neighbour_frame.height();
    if pair < 2 * MIN_WINDOW_HEIGHT {
        return;
    }

    let viewport = active_display.actual_bounds(&config);
    let current_ratio = f64::from(frame.height()) / f64::from(viewport.height());
    let heights = config.preset_stack_heights();
    let cycle = config.window_resize_cycle();
    let next_ratio = if stepped {
        // The vertical floor is `MIN_WINDOW_HEIGHT` enforced below, so use 0.0
        // here to avoid stranding a large `window_resize_step` above it.
        step_ratio(current_ratio, direction, config.window_resize_step(), 0.0)
    } else {
        next_preset_ratio(&heights, current_ratio, direction, cycle)
    };
    let new_height = round_px(next_ratio * f64::from(viewport.height()))
        .clamp(MIN_WINDOW_HEIGHT, pair - MIN_WINDOW_HEIGHT);

    // Leaving the pair's total untouched is what makes the new height survive
    // `binpack_heights`, which hands the column's last item the remainder.
    for (item, height) in [
        (&items[position], new_height),
        (&items[neighbour], pair - new_height),
    ] {
        for entity in item.window_iter() {
            if let Some(size) = windows.size(entity) {
                commands.resize_entity(entity, size.with_y(height));
            }
        }
    }
}

fn full_width_window(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FullWidth))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, entity)) = windows.focused() else {
        return;
    };

    let viewport = active_display.actual_bounds(&config);

    if let Some(marker) = windows.full_width(entity) {
        commands.clear_full_width(entity);
        let w = round_px(marker.width_ratio * f64::from(viewport.width()));
        let bounds = active_display.actual_bounds(&config).size().with_x(w);
        commands.resize_entity(entity, bounds);
        commands.set_width_share(entity, marker.width_ratio);
        commands.reshuffle_around(entity);
    } else {
        if active_display.strip().can_unstack(entity) {
            _ = active_display.active_strip().unstack(entity);
        }
        // A tiled window comes back to its share, not to the width an app that
        // wouldn't go narrower shows. A floating one's share isn't kept.
        let tiled = active_display.strip().contains(entity);
        let width_ratio = windows
            .width_ratio(entity)
            .filter(|_| tiled)
            .or_else(|| {
                let width = windows.moving_frame(entity)?.width();
                Some(f64::from(width) / f64::from(viewport.width()))
            })
            .unwrap_or(0.5);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(FullWidthMarker { width_ratio });
        }
        commands.resize_entity(entity, Size::new(viewport.width(), viewport.height()));
        commands.set_width_share(entity, 1.0);
        commands.reshuffle_around(entity);
    }
}

/// Toggles the managed state of the focused window.
/// If the window is currently unmanaged, it becomes managed. If managed, it becomes unmanaged (floating).
///
/// # Arguments
///
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `commands` - Bevy commands to modify entities.
fn manage_window(
    mut messages: WindowCommands,
    windows: Windows,
    apps: Query<&Application>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Manage))
        .next()
        .is_none()
    {
        return;
    }

    let Some((window, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
    else {
        return;
    };
    // The focus mark stays on the last managed window while macOS focuses a
    // window the engine does not manage. Only skip when macOS reports another
    // window, so an app too busy to answer can still float its window.
    let focused_elsewhere = windows
        .parent(entity)
        .and_then(|parent| apps.get(parent).ok())
        .is_some_and(|app| {
            !app.is_frontmost() || app.focused_window_id().is_ok_and(|id| id != window.id())
        });
    if focused_elsewhere {
        debug!(
            "not toggling window {}: macOS has focused another window",
            window.id()
        );
        return;
    }
    debug!(
        "window: {} {entity} unmanaged: {}.",
        window.id(),
        unmanaged.is_some()
    );
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if unmanaged.is_some() {
            // `window_managed_trigger` (`On<Remove<Unmanaged>>`) handles
            // reinsertion into the strip and reshuffling.
            entity_commands.try_remove::<Unmanaged>();
        } else {
            entity_commands.try_insert(Unmanaged::Floating);
        }
    }
}

/// Copies a `[windows]` configuration rule for the focused window to the
/// clipboard, so the user can paste a working starting point instead of
/// guessing the app's bundle id and transcribing the title into a regex.
fn copy_window_rule(
    mut messages: WindowCommands,
    windows: Windows,
    apps: Query<&Application>,
    dialect: Res<SnippetDialect>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::CopyRule))
        .next()
        .is_none()
    {
        return;
    }

    let Some((window, app)) = windows
        .focused()
        .and_then(|(window, entity)| Some((window, apps.get(windows.parent(entity)?).ok()?)))
    else {
        debug!("no focused window to copy a rule for");
        return;
    };

    let bundle_id = app.bundle_id().unwrap_or_default();
    let title = window.title().unwrap_or_default();
    let role = window.role().unwrap_or_default();
    let subrole = window.subrole().unwrap_or_default();
    let snippet = window_rule_snippet(
        *dialect,
        &RuleSubject {
            app_name: app.name(),
            bundle_id: &bundle_id,
            title: &title,
            role: &role,
            subrole: &subrole,
        },
    );

    if crate::pasteboard::copy_to_clipboard(&snippet) {
        info!("copied window rule for {}", app.name());
        commands.flash_message("Window rule copied".to_owned(), 1.5);
    } else {
        error!("unable to copy the window rule to the clipboard");
    }
}

/// Schedules a delayed resize for a group of windows that just moved to
/// `display_entity`, applying `width_ratio` against the destination display's
/// viewport once the cross-display move has settled. Skips the resize if the
/// window has already left `display_entity` in the meantime.
pub(crate) fn schedule_cross_display_resize(
    moved_window: Entity,
    moving_entities: Vec<Entity>,
    display_entity: Entity,
    width_ratio: Option<f64>,
    reshuffle: bool,
    commands: &mut Commands,
) {
    let refresh_size = move |windows: Query<(&Bounds, Option<&WidthRatio>), With<Window>>,
                             strips: Query<(&LayoutStrip, &ChildOf)>,
                             displays: Query<(&Display, Option<&DockPosition>)>,
                             mut commands: Commands,
                             config: Res<Config>| {
        let Some((strip, _)) = strips.iter().find(|(strip, parent)| {
            parent.parent() == display_entity && strip.contains(moved_window)
        }) else {
            return;
        };
        let Ok((display, dock)) = displays.get(display_entity) else {
            return;
        };
        let viewport_bounds = display.actual_display_bounds(dock, &config);
        if viewport_bounds.width() <= 0 || viewport_bounds.height() <= 0 {
            return;
        }
        if let Ok((_, share)) = windows.get(moved_window)
            && let Some(ratio) = width_ratio
                .or_else(|| share.map(|s| s.0))
                .filter(|r| r.is_finite() && *r > 0.0)
        {
            debug!("Refreshing size of window {moved_window}");
            let width = round_px(ratio * f64::from(viewport_bounds.width()))
                .clamp(1, viewport_bounds.width());
            let size = Size::new(width, viewport_bounds.height());
            for &member in &moving_entities {
                commands.set_width_share(member, ratio);
                if reshuffle {
                    commands.resize_entity(member, size);
                } else if strip.index_of(member).ok() == strip.index_of(moved_window).ok()
                    && let Ok((Bounds(current), _)) = windows.get(member)
                    && current.x != width
                {
                    commands.resize_entity(member, Size::new(width, current.y));
                }
            }
            if reshuffle {
                commands.reshuffle_around(moved_window);
            }
        }
    };
    let system_id = commands.register_system(refresh_size);
    Timeout::callback(Duration::from_millis(150), system_id, commands);
}

fn display_move_request(
    operation: &Operation,
    active_display: &ActiveDisplayMut,
) -> Option<(Option<u32>, MoveFocus)> {
    match operation {
        Operation::ToNextDisplay(move_focus) => Some((None, *move_focus)),
        Operation::ToDisplay(id, move_focus) => Some((Some(*id), *move_focus)),
        Operation::MoveToDisplay(direction) => display_in_compass_direction(
            direction,
            active_display.bounds(),
            active_display
                .other()
                .map(|display| (display.id(), display.bounds())),
        )
        .map(|id| (Some(id), MoveFocus::Follow)),
        _ => None,
    }
}

/// Moves the focused window to the next display, to a display ID, or in a compass direction.
/// The window will be repositioned to the center of the new display.
///
/// # Arguments
///
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` resource.
/// * `commands` - Bevy commands to modify entities and trigger events.
fn to_next_display(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut other_workspaces: OffscreenStrips,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some((target, move_focus)) = filter_window_operations(&mut messages, |_| true)
        .find_map(|operation| display_move_request(operation, &active_display))
    else {
        return;
    };

    let Some((window, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
    else {
        return;
    };
    if unmanaged.is_some()
        || active_display.strip().is_fullscreen()
        || !active_display.strip().contains(entity)
    {
        return;
    }

    let other = match target {
        Some(id) => active_display.other().find(|display| display.id() == id),
        None => active_display.other().next(),
    };
    let Some(other) = other else {
        debug!("no other display to move window to: {target:?}.");
        return;
    };
    let target_display_id = other.id();
    let other_bounds = other.bounds();

    // Resolve and validate the destination strip before mutating the source
    // strip so a missing or native-fullscreen destination cannot drop the
    // window from the layout.
    let Ok(target_space_id) = window_manager.active_display_space(target_display_id) else {
        return;
    };
    let Some((target_strip_entity, mut target_strip, child)) = other_workspaces
        .iter_mut()
        .find(|(_, strip, _)| strip.id() == target_space_id)
    else {
        return;
    };
    if target_strip.is_fullscreen() {
        return;
    }

    // Use the in-flight target size when a resize (such as leaving FullWidth)
    // is still animating, so the proportional width carried to the destination
    // display reflects the intended size rather than a transient frame.
    let Some(size) = windows.moving_frame(entity).map(|frame| frame.size()) else {
        return;
    };

    debug!(
        "moving window (id {}, {entity}) to display {target_display_id}: {}.",
        window.id(),
        other.width() / 2,
    );
    let center = other_bounds.center().x;
    // A window macOS filled covers its display, but its share is still the one
    // it had before. Ignore shares already >= 1.0 (oversized columns) and
    // widths wider than the display (e.g. a min-width clamp on a narrow display).
    let filled = size.x == active_display.bounds().width()
        && windows.width_ratio(entity).is_none_or(|share| share < 1.0);
    let width_ratio = filled.then_some(1.0);
    let dest = other_bounds.min.with_x(center - size.x / 2);

    if matches!(move_focus, MoveFocus::Follow) && config.mouse_follows_focus() {
        window_manager.warp_mouse(other_bounds.center());
    }

    // Move a tabbed or native-tab group as one unit. Computed before removal,
    // since the group can't be determined once its members are gone.
    let group = active_display.strip().relocation_group(entity);
    let moving_entities = group
        .as_ref()
        .map_or_else(|| vec![entity], |group| group.members().to_vec());
    for &moving_entity in &moving_entities {
        commands.reposition_entity(moving_entity, dest);
    }

    // Remove the group from the source strip.
    let source_neighbour = active_display
        .strip()
        .left_neighbour(entity)
        .or_else(|| active_display.strip().right_neighbour(entity));
    for &moving_entity in &moving_entities {
        active_display.active_strip().remove(moving_entity);
    }
    if let Some(neighbour) = source_neighbour {
        commands.reshuffle_around(neighbour);
        if matches!(move_focus, MoveFocus::Stay) {
            commands.focus_entity(neighbour, false);
        }
    }

    // Insert into the target display's selected strip and guard against stale
    // SkyLight Space membership while the window animates across displays.
    target_strip.append_relocation_group(entity, group.as_ref());
    ColumnInTransit::spawn(moving_entities.clone(), &mut commands);

    let display_entity = child.parent();
    if matches!(move_focus, MoveFocus::Follow) {
        if let Ok(mut strip) = commands.get_entity(target_strip_entity) {
            strip.try_insert(ActiveWorkspaceMarker);
        }
        if let Ok(mut display) = commands.get_entity(display_entity) {
            display.try_insert(ActiveDisplayMarker);
        }
    }
    commands.reshuffle_around(entity);
    schedule_cross_display_resize(
        entity,
        moving_entities,
        display_entity,
        width_ratio,
        true,
        &mut commands,
    );
}

/// Moves the pointer and focuses a window on the chosen display.
#[instrument(level = Level::DEBUG, skip_all)]
fn mouse_to_next_display(
    mut messages: MessageReader<Event>,
    overview: OverviewKeyboard,
    windows: Windows,
    layout_strips: Query<(&LayoutStrip, Entity, Has<SelectedVirtualMarker>)>,
    displays: Query<&Display>,
    active_display: Option<Single<&Display, With<ActiveDisplayMarker>>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if overview.owns_input() {
        messages.clear();
        return;
    }
    let Some(target) = messages.read().find_map(|event| match &event {
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        } => Some(None),
        Event::Command {
            command: Command::Mouse(MouseMove::ToDisplay(id)),
        } => Some(Some(*id)),
        Event::Command {
            command: Command::Window(Operation::FocusDisplay(direction)),
        } => {
            let active = active_display.as_deref()?;
            let target = display_in_compass_direction(
                direction,
                active.bounds(),
                displays
                    .iter()
                    .filter(|display| display.id() != active.id())
                    .map(|display| (display.id(), display.bounds())),
            )?;
            Some(Some(target))
        }
        _ => None,
    }) else {
        return;
    };

    let other = if let Some(id) = target {
        displays.into_iter().find(|display| display.id() == id)
    } else {
        let Some(cursor_position) = window_manager.cursor_position().map(origin_from) else {
            return;
        };
        displays
            .into_iter()
            .find(|display| !display.bounds().contains(cursor_position))
    };
    let Some(other) = other else {
        debug!("no other display to move mouse to: {target:?}.");
        return;
    };
    let Some((other_strip, _)) = window_manager
        .active_display_space(other.id())
        .ok()
        .and_then(|id| {
            layout_strips
                .iter()
                .filter(|(strip, _, _)| strip.id() == id)
                .min_by_key(|(strip, _, selected)| strip.priority_key(*selected))
                .map(|(strip, entity, _)| (strip, entity))
        })
    else {
        return;
    };

    let visible_width = |frame: IRect| other.bounds().intersect(frame).width();
    let Some((frame, entity)) = other_strip
        .window_iter()
        .filter(|&entity| !other_strip.is_parked_tab(entity))
        .filter_map(|entity| windows.frame(entity).zip(Some(entity)))
        .max_by_key(|(frame, _)| visible_width(*frame))
    else {
        debug!("no suitable windows on the other display to move the mouse.");
        window_manager.warp_mouse(other.bounds().center());
        return;
    };

    let visible_frame = other.bounds().intersect(frame);
    debug!("warping mouse to {visible_frame:?}",);
    window_manager.warp_mouse(visible_frame.center());

    commands.focus_entity(entity, true);
}

/// Distributes heights equally among all windows in the currently focused stack.
fn equalize_column(
    mut messages: WindowCommands,
    current_focus: Single<(&Window, Entity), With<FocusedMarker>>,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Equalize))
        .next()
        .is_none()
    {
        return;
    }

    let (_, entity) = *current_focus;
    let active_strip = active_display.active_strip();
    if active_strip.is_tabbed_display(entity) {
        return;
    }
    let Some(column) = active_strip.column_of(entity) else {
        return;
    };

    if let Column::Stack(stack) = column {
        let Ok(count) = i32::try_from(stack.len()) else {
            return;
        };
        if count == 0 {
            return;
        }
        let equal_height = active_display.actual_bounds(&config).height() / count;

        for item in stack {
            for entity in item.window_iter() {
                if let Some(size) = windows.size(entity) {
                    commands.resize_entity(entity, size.with_y(equal_height));
                }
            }
        }
    }
}

/// Makes all columns in the active strip the same width as the focused window.
fn balance_strip(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Balance))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };
    // The width it is heading for, when a resize is still animating.
    let Some(width) = windows
        .moving_frame(focused_entity)
        .map(|frame| frame.width())
    else {
        return;
    };
    let share = f64::from(width) / f64::from(active_display.actual_bounds(&config).width());

    let strip = active_display.active_strip();

    for column in strip.columns() {
        if matches!(column, Column::Fullscren(_)) {
            continue;
        }

        for entity in column.window_iter() {
            commands.clear_full_width(entity);
            if let Some(size) = windows.size(entity) {
                commands.resize_entity(entity, size.with_x(width));
            }
            commands.set_width_share(entity, share);
        }
    }

    commands.reshuffle_around(focused_entity);
}

/// Slides the strip so the focused window is fully visible, snapping to the
/// nearest edge: left-aligned when the window overflows left, right-aligned
/// when it overflows right. No resize — the window keeps its current size.
/// Bypasses the lazy-viewport check since the user explicitly asked to reveal.
fn snap_window(
    mut messages: WindowCommands,
    windows: Windows,
    active_display: ActiveDisplay,
    strips: StripPositions,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Snap))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, entity)) = windows.focused() else {
        return;
    };
    let Some(strip_position) =
        snap_strip_position(entity, &windows, &active_display, &strips, &config)
    else {
        return;
    };
    reposition_strip_to_snap(strip_position, &active_display, &windows, &mut commands);
}

fn snap_strip_position(
    entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    strips: &StripPositions,
    config: &Config,
) -> Option<Origin> {
    let layout_position = windows.layout_position(entity)?;
    let mut frame = windows.moving_frame(entity)?;
    let strip_entity = active_display.active_strip_entity();
    // If the strip is currently rubber-band stretched past a bound, snap from
    // its resting bound rather than freezing the temporary stretch offset.
    if let Ok((_, None, Some(scroll))) = strips.get(strip_entity)
        && let Some(end) = scroll.past_end()
    {
        let width = frame.width();
        frame.min.x = layout_position.0.x + round_px(end);
        frame.max.x = frame.min.x + width;
    }

    let display_bounds = active_display.actual_bounds(config);

    // Clamp the frame into the display and reposition the *strip* (not the
    // window) so the layout stays consistent.
    let size = frame.size();
    frame.min = clamp_origin_to_viewport(frame.min, size, display_bounds);
    let mut strip_position = frame.min - layout_position.0;
    // Snapping is horizontal only. Keep the strip's target y so snapping a
    // shorter or vertically displaced window does not move the strip vertically.
    if let Some(target_y) = strip_target_y(strip_entity, strips) {
        strip_position.y = target_y;
    }
    Some(strip_position)
}

/// A page gesture reveals a mouse-focused window that is clipped on the side
/// being swiped toward before advancing focus to the next window.
fn reveal_clipped_page(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    paging: &mut PagingFocusParams,
    commands: &mut Commands,
) -> bool {
    if !active_display.active_strip().contains(focused_entity) {
        return false;
    }
    let Some(frame) = windows.moving_frame(focused_entity) else {
        return false;
    };
    let bounds = active_display.actual_bounds(&paging.config);
    let clipped_on_swipe_side = match direction {
        Direction::West => frame.min.x < bounds.min.x,
        Direction::East => frame.max.x > bounds.max.x,
        _ => false,
    };
    if !clipped_on_swipe_side {
        return false;
    }

    let Some(target) = snap_strip_position(
        focused_entity,
        windows,
        active_display,
        &paging.strip_positions,
        &paging.config,
    ) else {
        return false;
    };
    let Ok((position, reposition, _)) = paging
        .strip_positions
        .get(active_display.active_strip_entity())
    else {
        return false;
    };
    if target == reposition.map_or(position.0, |pending| pending.0) {
        return false;
    }

    reposition_strip_to_snap(target, active_display, windows, commands);
    if paging.config.swipe_gesture_haptics() {
        paging.haptics.write(PageHapticRequest);
    }
    true
}

fn reposition_strip_to_snap(
    strip_position: Origin,
    active_display: &ActiveDisplay,
    windows: &Windows,
    commands: &mut Commands,
) {
    let strip_entity = active_display.active_strip_entity();
    commands.reposition_entity(strip_entity, strip_position);
    mark_manual_offset(
        strip_entity,
        active_display.active_strip(),
        windows,
        commands,
    );
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn stack_windows_handler(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    // config: Res<Config>,
    mut commands: Commands,
) {
    let Some(Operation::Stack(stack)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Stack(_))).next()
    else {
        return;
    };

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let strip_ref = active_display.strip();
        let can_change = if *stack {
            strip_ref.can_stack(entity)
        } else {
            strip_ref.can_unstack(entity)
        };
        if !can_change {
            return;
        }
        commands.clear_full_width(entity);
        let strip_entity = active_display.active_strip_entity();
        let strip = active_display.active_strip();
        let changed = if *stack {
            strip.stack(entity)
        } else {
            strip.unstack(entity)
        };
        if changed.is_err() {
            return;
        }
        if *stack && let Some(column) = strip.column_of(entity) {
            adopt_column_width_share(column, column.window_iter(), &windows, &mut commands);
        }

        // A layout command replaces the touchpad's placement target.
        if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
            entity_commands.try_remove::<Scrolling>();
        }

        // Stacking/unstacking moves the focused window to a new column slot
        // (onto the left master, or out to its own column on the right).
        // Reshuffle around it so it is brought fully back into view; the
        // edge-clamp in reshuffle_layout_strip keeps the strip pinned so the
        // leftmost window touches the left edge and the rightmost the right.
        commands.reshuffle_around(entity);
    }
}

/// Pulls the column to the right of the focused window's column into it —
/// the mirror of `window_stack` in the opposite direction. The focused
/// window's own column survives at its position and never moves, so
/// (unlike `window_stack`/`window_unstack`) focus doesn't need to be
/// touched here at all.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn consume_windows_handler(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Consume))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let strip = active_display.strip();
        let Some(index) = strip.position_of(entity) else {
            return;
        };
        let Some(own_col) = strip.column(index) else {
            return;
        };
        let Some(neighbor_col) = strip.column(index + 1) else {
            return;
        };
        if matches!(own_col, Column::Fullscren(_)) || matches!(neighbor_col, Column::Fullscren(_)) {
            return;
        }
        let consumed_entities: Vec<Entity> = neighbor_col.window_iter().collect();

        for target in std::iter::once(entity).chain(consumed_entities.iter().copied()) {
            commands.clear_full_width(target);
        }
        let strip_entity = active_display.active_strip_entity();
        let strip = active_display.active_strip();
        if strip.consume(entity).is_err() {
            return;
        }
        if let Some(column) = strip.column_of(entity) {
            adopt_column_width_share(column, consumed_entities, &windows, &mut commands);
        }
        if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
            entity_commands.try_remove::<Scrolling>();
        }
        commands.reshuffle_around(entity);
    }
}

/// Pulls the focused window out of its stack into its own column to the
/// right — mechanically identical to `window_unstack` — but leaves focus
/// on a sibling remaining in the stack instead of following the ejected
/// window out.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn expel_windows_handler(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Expel))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        // Compute the sibling to keep focus on *before* unstacking — the
        // structural position `entity` occupies now is exactly what's
        // needed to find it, and it's gone once `unstack` removes `entity`
        // from the stack. Prefer the next item, falling back to the
        // previous one when `entity` is last — same order
        // `tab_display_sibling` uses for the analogous tabbed-display case.
        let strip = active_display.strip();
        let Some(sibling) = get_window_in_direction(&Direction::South, entity, strip)
            .or_else(|| get_window_in_direction(&Direction::North, entity, strip))
        else {
            return;
        };

        commands.clear_full_width(entity);
        let strip_entity = active_display.active_strip_entity();
        if active_display.active_strip().unstack(entity).is_err() {
            return;
        }
        if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
            entity_commands.try_remove::<Scrolling>();
        }
        focus_with_verification(sibling, Some(entity), None, &mut commands);
        commands.reshuffle_around(sibling);
    }
}

/// Toggles the focused window's stack between a normal split display and a
/// tabbed display (one window visible at a time, sharing the full column
/// rect — cycle with the existing `Focus` North/South directions). A no-op
/// on anything that isn't a multi-window `Column::Stack`.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn toggle_tabbed_display_handler(
    mut messages: WindowCommands,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleTabbedDisplay)
    })
    .next()
    .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        // Check via `&LayoutStrip` first so a no-op press on a non-stacked
        // window doesn't mark `LayoutStrip` changed or flash a message.
        let strip = active_display.strip();
        let Some(Column::Stack(items)) = strip
            .column_of(entity)
            .filter(|col| matches!(col, Column::Stack(items) if items.len() >= 2))
        else {
            return;
        };
        for member in items.iter().flat_map(StackItem::window_iter) {
            if let Ok(mut entity_commands) = commands.get_entity(member) {
                entity_commands
                    .try_remove::<(RepositionMarker, ResizeMarker, ResizeAnchor, AwaitResize)>();
            }
        }
        if let Some(now_tabbed) = active_display.active_strip().toggle_tabbed_display(entity) {
            commands.reshuffle_around(entity);
            commands.flash_message(
                if now_tabbed { "Tabs on" } else { "Tabs off" }.to_string(),
                1.0,
            );
        }
    }
}

/// Dispatches a command based on the `CommandTrigger` event.
/// This function is a Bevy system that reacts to `CommandTrigger` events and executes the corresponding window manager command.
///
/// # Arguments
///
/// * `trigger` - The `On<CommandTrigger>` event trigger containing the command to process.
/// * `windows` - A query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` resource.
/// * `window_manager` - The `WindowManager` resource for interacting with the window management logic.
/// * `commands` - Bevy commands to trigger events and modify entities.
/// * `config` - The `Config` resource, containing application settings.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn command_quit_handler(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Quit
            }
        )
    }) {
        _ = window_manager.quit();
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn command_restart_handler(mut messages: MessageReader<Event>) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Restart
            }
        )
    }) && let Err(err) = crate::platform::service::Service::request_restart()
    {
        error!("failed to restart service: {err}");
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all)]
fn print_internal_state_handler(
    mut messages: MessageReader<Event>,
    focused: Query<(&Window, Entity), With<FocusedMarker>>,
    windows: Query<(&Window, Entity, &ChildOf, Option<&Unmanaged>)>,
    apps: Query<&Application>,
    workspaces: StripsWithVisibility,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    entities: &bevy::ecs::entity::Entities,
    archetypes: &bevy::ecs::archetype::Archetypes,
    #[cfg(feature = "lua")] lua_worker: Option<Res<crate::lua::LuaWorker>>,
    mut last_snapshot: bevy::ecs::system::Local<Option<crate::mem::MemorySnapshot>>,
) {
    if !messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::PrintState,
            }
        )
    }) {
        return;
    }

    let display_count = displays.iter().count();
    let workspace_count = workspaces.iter().count();
    let app_count = apps.iter().count();
    let window_count = windows.iter().count();

    let focused = focused.single().ok();
    let print_window = |(window, entity, child, unmanaged): (
        &Window,
        Entity,
        &ChildOf,
        Option<_>,
    )| {
        let bundle_id = apps
            .get(child.parent())
            .ok()
            .and_then(|app| app.bundle_id())
            .unwrap_or_default();
        format!(
            "\tid: {}, {entity}, {}:{}, {}x{}{}{}, bundle: {}, role: {}, subrole: {}, title: '{:.70}'",
            window.id(),
            window.frame().min.x,
            window.frame().min.y,
            window.frame().width(),
            window.frame().height(),
            if focused.is_some_and(|(_, focus)| focus == entity) {
                ", focused"
            } else {
                ""
            },
            unmanaged.map(|m| format!(", {m:?}")).unwrap_or_default(),
            bundle_id,
            window.role().unwrap_or_default(),
            window.subrole().unwrap_or_default(),
            window.title().unwrap_or_default()
        )
    };

    let mut seen = EntityHashSet::new();

    for (display, display_entity, active) in displays {
        for (_, strip, strip_entity, active_workspace, selected) in workspaces
            .iter()
            .filter(|child| child.0.parent() == display_entity)
        {
            let windows = strip
                .window_iter()
                .filter_map(|entity| windows.get(entity).ok())
                .inspect(|(_, entity, _, _)| {
                    seen.insert(*entity);
                })
                .map(print_window)
                .collect::<Vec<_>>();

            let display_id = display.id();
            info!(
                "Display {display_id}{}, workspace id {} ({strip_entity}){}{}: {strip}:\n{}",
                if active { ", active" } else { "" },
                strip.id(),
                if active_workspace { ", active" } else { "" },
                if selected { ", selected" } else { "" },
                windows.join("\n")
            );
        }
    }

    let remaining = windows
        .iter()
        .filter(|entity| !seen.contains(&entity.1))
        .map(print_window)
        .collect::<Vec<_>>();
    info!("Remaining:\n{}", remaining.join("\n"));

    if let Some(pool) = bevy::tasks::ComputeTaskPool::try_get() {
        info!("Running with {} threads", pool.thread_num());
    }

    let current_mem = crate::mem::MemorySnapshot::capture(entities.len());
    let delta_summary = if let Some(prev) = *last_snapshot {
        let phys_delta = current_mem.macos_phys_footprint_bytes.cast_signed()
            - prev.macos_phys_footprint_bytes.cast_signed();
        let rust_delta = i64::try_from(current_mem.rust_live_bytes).unwrap_or(0)
            - i64::try_from(prev.rust_live_bytes).unwrap_or(0);
        let churn_bytes = current_mem
            .rust_total_allocated_bytes
            .saturating_sub(prev.rust_total_allocated_bytes);
        let churn_allocs = current_mem
            .rust_total_allocations
            .saturating_sub(prev.rust_total_allocations);
        let ent_delta = i64::from(current_mem.ecs_entities) - i64::from(prev.ecs_entities);
        format!(
            " | delta since last printstate: phys {}, rust_live {}, churn +{} (+{} allocs), entities {:+}",
            crate::mem::format_signed_bytes(phys_delta),
            crate::mem::format_signed_bytes(rust_delta),
            crate::mem::format_bytes(churn_bytes),
            churn_allocs,
            ent_delta,
        )
    } else {
        String::new()
    };
    *last_snapshot = Some(current_mem);

    #[cfg(feature = "lua")]
    let lua_mem = lua_worker.map_or_else(
        || "disabled".to_string(),
        |w| crate::mem::format_bytes(w.used_memory() as u64),
    );
    #[cfg(not(feature = "lua"))]
    let lua_mem = "disabled";

    info!(
        "Memory & ECS: phys_footprint {} (peak {}, rss {}), rust_heap {} (peak {}, cumulative_churn {} / {} allocs), lua_vm {}, ecs_entities {} (windows {}, apps {}, workspaces {}, displays {}), archetypes {}{}",
        crate::mem::format_bytes(current_mem.macos_phys_footprint_bytes),
        crate::mem::format_bytes(current_mem.macos_peak_footprint_bytes),
        crate::mem::format_bytes(current_mem.macos_resident_bytes),
        crate::mem::format_bytes(current_mem.rust_live_bytes as u64),
        crate::mem::format_bytes(current_mem.rust_peak_bytes as u64),
        crate::mem::format_bytes(current_mem.rust_total_allocated_bytes),
        current_mem.rust_total_allocations,
        lua_mem,
        current_mem.ecs_entities,
        window_count,
        app_count,
        workspace_count,
        display_count,
        archetypes.len(),
        delta_summary,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::*;

    fn setup_world_with_layout() -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        // e0, e1 are stacked, e2 is single, e3 is single
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]); // This will become a stack
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);
        strip.stack(entities[1]).unwrap(); // Stack e1 onto e0

        (world, strip, entities)
    }

    #[test]
    fn test_get_window_in_direction_simple() {
        let (_world, strip, entities) = setup_world_with_layout();
        let e0 = entities[0];
        let e2 = entities[2];
        let e3 = entities[3];
        let east = Direction::East;
        let west = Direction::West;

        // From e2, east should be e3, west should be e0 (top of stack)
        assert_eq!(get_window_in_direction(&east, e2, &strip), Some(e3));
        assert_eq!(get_window_in_direction(&west, e2, &strip), Some(e0));

        // From e3, west is e2, east is None
        assert_eq!(get_window_in_direction(&west, e3, &strip), Some(e2));
        assert_eq!(get_window_in_direction(&east, e3, &strip), None);

        // From e0, east is e2, west is None
        assert_eq!(get_window_in_direction(&east, e0, &strip), Some(e2));
        assert_eq!(get_window_in_direction(&west, e0, &strip), None);
    }

    #[test]
    fn test_get_window_in_direction_stacked() {
        let (_world, strip, entities) = setup_world_with_layout();
        let e0 = entities[0];
        let e1 = entities[1];
        let north = Direction::North;
        let south = Direction::South;

        // From e0 (top of stack), south should be e1, north is None
        assert_eq!(get_window_in_direction(&south, e0, &strip), Some(e1));
        assert_eq!(get_window_in_direction(&north, e0, &strip), None);

        // From e1 (bottom of stack), north should be e0, south is None
        assert_eq!(get_window_in_direction(&north, e1, &strip), Some(e0));
        assert_eq!(get_window_in_direction(&south, e1, &strip), None);
    }

    #[test]
    fn test_get_window_in_direction_adjacent_stacks() {
        // Layout: [Stack(e0, e1), Stack(e2, e3)]
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);
        strip.stack(entities[1]).unwrap(); // Stack e1 onto e0: [Stack(e0, e1), e2, e3]
        strip.stack(entities[3]).unwrap(); // Stack e3 onto e2: [Stack(e0, e1), Stack(e2, e3)]

        let east = Direction::East;
        let west = Direction::West;

        // From e0 (top-left), east should go to e2 (top-right)
        assert_eq!(
            get_window_in_direction(&east, entities[0], &strip),
            Some(entities[2])
        );
        // From e1 (bottom-left), east should go to e3 (bottom-right)
        assert_eq!(
            get_window_in_direction(&east, entities[1], &strip),
            Some(entities[3])
        );
        // From e2 (top-right), west should go to e0 (top-left)
        assert_eq!(
            get_window_in_direction(&west, entities[2], &strip),
            Some(entities[0])
        );
        // From e3 (bottom-right), west should go to e1 (bottom-left)
        assert_eq!(
            get_window_in_direction(&west, entities[3], &strip),
            Some(entities[1])
        );
    }

    #[test]
    fn pick_nearest_in_direction_east_picks_closer() {
        let mut world = World::new();
        let near = world.spawn(()).id();
        let far = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![
            (near, bevy::math::IVec2::new(10, 0)),
            (far, bevy::math::IVec2::new(50, 0)),
        ];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            Some(near),
        );
    }

    #[test]
    fn pick_nearest_in_direction_respects_cone() {
        let mut world = World::new();
        let candidate = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        // y/x ratio > 1 → outside the 45° east cone.
        let candidates = vec![(candidate, bevy::math::IVec2::new(10, 20))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            None,
        );
    }

    #[test]
    fn pick_nearest_in_direction_ignores_wrong_side() {
        let mut world = World::new();
        let west_one = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![(west_one, bevy::math::IVec2::new(-10, 0))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            None,
        );
    }

    #[test]
    fn display_in_compass_direction_follows_a_horizontal_arrangement() {
        let laptop = IRect::new(0, 0, 1512, 982);
        let right = IRect::new(1512, -200, 1512 + 2560, 1240);

        assert_eq!(
            display_in_compass_direction(&Direction::East, laptop, [(2, right)]),
            Some(2)
        );
        assert_eq!(
            display_in_compass_direction(&Direction::West, right, [(1, laptop)]),
            Some(1)
        );
        for direction in [Direction::West, Direction::North, Direction::South] {
            assert_eq!(
                display_in_compass_direction(&direction, laptop, [(2, right)]),
                None
            );
        }
    }

    #[test]
    fn display_in_compass_direction_follows_a_vertical_arrangement() {
        let laptop = IRect::new(0, 0, 1512, 982);
        let above = IRect::new(-500, -1440, 2060, 0);

        assert_eq!(
            display_in_compass_direction(&Direction::North, laptop, [(2, above)]),
            Some(2)
        );
        assert_eq!(
            display_in_compass_direction(&Direction::South, above, [(1, laptop)]),
            Some(1)
        );
        for direction in [Direction::South, Direction::West, Direction::East] {
            assert_eq!(
                display_in_compass_direction(&direction, laptop, [(2, above)]),
                None
            );
        }
    }

    #[test]
    fn display_in_compass_direction_prefers_a_side_by_side_display_then_the_nearest() {
        let center = IRect::new(0, 0, 1000, 800);
        let far = IRect::new(3000, 0, 4000, 800);
        let diagonal = IRect::new(1000, -900, 2000, -100);
        let near = IRect::new(1000, 100, 2000, 900);

        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(1, diagonal), (2, far)]),
            Some(2),
            "a display beside this one wins over a closer diagonal one"
        );
        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(2, far), (3, near)]),
            Some(3)
        );
        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(1, diagonal)]),
            Some(1),
            "a diagonal display is still reachable when it is the only one"
        );
        for direction in [Direction::First, Direction::Last, Direction::Nth(0)] {
            assert_eq!(
                display_in_compass_direction(&direction, center, [(3, near)]),
                None
            );
        }
    }

    #[test]
    fn display_in_compass_direction_breaks_a_tie_by_display_id() {
        let center = IRect::new(0, 0, 1000, 800);
        let upper = IRect::new(1000, -400, 2000, 400);
        let lower = IRect::new(1000, 400, 2000, 1200);

        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(7, upper), (4, lower)]),
            Some(4)
        );
        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(4, lower), (7, upper)]),
            Some(4)
        );
    }

    #[test]
    fn display_in_compass_direction_prefers_the_longest_shared_edge() {
        let center = IRect::new(0, 0, 1000, 800);
        let sliver = IRect::new(1000, 799, 2000, 1599);
        let broad = IRect::new(1000, -50, 2600, 750);

        assert_eq!(
            display_in_compass_direction(&Direction::East, center, [(1, sliver), (2, broad)]),
            Some(2),
            "750 px of shared edge wins over 1 px even with a farther center"
        );
    }

    #[test]
    fn pick_nearest_in_direction_first_last_return_none() {
        let mut world = World::new();
        let any = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![(any, bevy::math::IVec2::new(10, 0))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::First, focused, candidates.clone()),
            None,
        );
        assert_eq!(
            pick_nearest_in_direction(&Direction::Last, focused, candidates),
            None,
        );
    }

    #[test]
    fn step_ratio_clamps_within_bounds_without_jumping_out_of_range_ratios() {
        let approx = |actual: f64, expected: f64| {
            assert!(
                (actual - expected).abs() < 1e-12,
                "expected {expected}, got {actual}"
            );
        };

        // Normal clamping within [min_ratio, 1.0].
        approx(step_ratio(0.9, ResizeDirection::Grow, 0.25, 0.25), 1.0);
        approx(step_ratio(0.3, ResizeDirection::Shrink, 0.25, 0.25), 0.25);

        // Already oversized (> 1.0): Grow holds steady, Shrink steps back down.
        approx(step_ratio(1.5, ResizeDirection::Grow, 0.25, 0.25), 1.5);
        approx(step_ratio(1.5, ResizeDirection::Shrink, 0.25, 0.25), 1.25);

        // Already below min_ratio: Shrink holds steady, Grow steps back up.
        approx(step_ratio(0.15, ResizeDirection::Shrink, 0.25, 0.25), 0.15);
        approx(step_ratio(0.15, ResizeDirection::Grow, 0.25, 0.25), 0.4);

        // Vertical floor (min_ratio = 0.0) allows shrinking below a large step.
        approx(step_ratio(0.5, ResizeDirection::Shrink, 0.5, 0.0), 0.0);
        approx(step_ratio(0.75, ResizeDirection::Shrink, 0.5, 0.0), 0.25);
    }
}

//! Replays a client or Lua handler's [`LayoutOp`]s against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

use crate::types::windowset::{LayoutOp, workspace_move};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::query::With;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use bevy::platform::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::{debug, info};

use crate::commands::{Command, MoveFocus, Operation, schedule_cross_display_resize};
use crate::config::Config;
use crate::ecs::drag::ColumnInTransit;
use crate::ecs::layout::{
    Column, DisplayViewports, LayoutStrip, PARKED_STRIP_SLIVER, RemovableStrips,
    adopt_column_width_share, compensate_left_removal, resize_column_width,
};
use crate::ecs::params::{LayoutMotion, Windows};
use crate::ecs::workspace::{
    CrossDisplayWorkspaceMove, PreviousStripPosition, SnapActivation, VirtualMoveMarker,
    finish_cross_display_workspace_move,
};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, DroppedResize, FocusedMarker,
    RepositionMarker, ReshuffleAroundMarker, ResizeAnchor, ResizeMarker, Scrolling,
    SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, Unmanaged, WidthRatio,
};
use crate::events::{Event, Reply};
use crate::manager::{Display, Origin, Size, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};
use crate::types::wire::{OpOutcome, Response};
use crate::util::round_px;

#[derive(SystemParam)]
pub(crate) struct LayoutDisplays<'w, 's> {
    viewports: DisplayViewports<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    selected: Query<'w, 's, (), With<SelectedVirtualMarker>>,
    active_displays: Query<'w, 's, (), With<ActiveDisplayMarker>>,
}

struct LayoutBatch {
    floated: HashSet<Entity>,
    parked: HashSet<Entity>,
    /// Strips re-homed across displays earlier in this batch: maps the strip
    /// entity to its new parent display so later ops see it parked there.
    moved_rows: HashMap<Entity, Entity>,
    /// Space activated by a `View` or kept active by a `MoveWorkspace` earlier
    /// in this batch, overriding stale `ActiveWorkspaceMarker` queries.
    active_space: Option<WorkspaceId>,
    cross_display: HashMap<Entity, InitialColumnWidth>,
    /// Focus commands and marker changes are deferred. Keep the effective
    /// focus available to later placements and commit the last handoff once.
    focused: Option<Entity>,
    focus_change: Option<FocusChange>,
    ensure_visible: Option<Entity>,
    has_placement: bool,
    notify_subscribers: bool,
}

struct FocusChange {
    window: Option<Entity>,
    raise: bool,
}

struct InitialColumnWidth {
    display: Entity,
    ratio: Option<f64>,
}

impl LayoutBatch {
    fn set_focus(&mut self, window: Option<Entity>, raise: bool) {
        self.focused = window;
        self.focus_change = Some(FocusChange { window, raise });
    }

    fn finish(
        self,
        original_focus: Option<Entity>,
        workspaces: &RemovableStrips,
        commands: &mut Commands,
    ) {
        if let Some(change) = self.focus_change {
            if let Some(window) = change.window {
                commands.focus_entity(window, change.raise);
            } else if let Some(window) = original_focus
                && let Ok(mut entity_commands) = commands.get_entity(window)
            {
                entity_commands.try_remove::<FocusedMarker>();
            }
        }
        if let Some(window) = self
            .ensure_visible
            .filter(|window| Some(*window) == self.focused)
        {
            commands.ensure_visible(window);
        }
        if self.cross_display.is_empty() {
            return;
        }
        for item in workspaces.iter() {
            let Some(display) = item.child_of.map(bevy::ecs::hierarchy::ChildOf::parent) else {
                continue;
            };
            for column in item.strip.columns() {
                let mut members = Vec::new();
                let mut ratio = None::<f64>;
                for window in column.window_iter() {
                    if let Some(initial) = self.cross_display.get(&window)
                        && initial.display != display
                    {
                        members.push(window);
                        ratio = ratio.into_iter().chain(initial.ratio).reduce(f64::max);
                        // Unstack may have queued a reshuffle on the old display.
                        if let Ok(mut entity_commands) = commands.get_entity(window) {
                            entity_commands.try_remove::<(ReshuffleAroundMarker, ResizeAnchor)>();
                        }
                    }
                }
                if let Some(&window) = members.first() {
                    schedule_cross_display_resize(
                        window,
                        members.clone(),
                        display,
                        ratio,
                        false,
                        commands,
                    );
                    ColumnInTransit::spawn(members, commands);
                }
            }
        }
    }
}

/// A layout batch changed window membership, layout, or geometry and needs a
/// subscriber check in `PostUpdate` after the layout systems run.
#[derive(Message)]
pub(crate) struct LayoutOpsProcessed;

const LAYOUT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct LayoutWaiter {
    reply: Reply,
    deadline: Instant,
    first_tick: bool,
}

/// Marks a floating window that [`LayoutOp::Place`] has already inserted into
/// its target strip, so [`window_managed_trigger`](super::triggers::window_managed_trigger)
/// leaves it in that slot instead of re-inserting it at its previous slot.
#[derive(Component)]
pub(crate) struct PlacedInStrip {
    pub(crate) keep_width_share: bool,
}

/// Explicit waiters for a still layout, separate from operation replies.
#[derive(Default, Resource)]
pub(crate) struct LayoutWaiters(Vec<LayoutWaiter>);

impl LayoutWaiters {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn expire_for_test(&mut self) {
        for waiter in &mut self.0 {
            waiter.deadline = Instant::now();
        }
    }
}

pub(crate) fn answer_layout_waiters(
    mut messages: MessageReader<Event>,
    mut pending: ResMut<LayoutWaiters>,
    motion: LayoutMotion,
) {
    let now = Instant::now();
    pending
        .0
        .extend(messages.read().filter_map(|event| match event {
            Event::AwaitLayout { respond_to } => Some(LayoutWaiter {
                reply: respond_to.clone(),
                deadline: now + LAYOUT_WAIT_TIMEOUT,
                first_tick: true,
            }),
            _ => None,
        }));
    if pending.0.is_empty() {
        return;
    }
    let moving = motion.is_animating();
    pending.0.retain_mut(|waiter| {
        // Drops in-process waiters whose receiver was already closed. Mach IPC
        // callers stay bounded by `deadline` because `reader::answer` holds
        // the receiver until a reply is sent and reports `PeerGone` on send.
        if waiter.reply.is_closed() {
            return false;
        }
        // Wait at least one full frame after arrival so follow-up commands
        // emitted via `SendMessageTrigger` (e.g. focused `LayoutOp::SetWidth`,
        // handled on the next frame's PreUpdate) insert their motion markers
        // before settling.
        if (std::mem::take(&mut waiter.first_tick) || moving) && now < waiter.deadline {
            return true;
        }
        _ = waiter.reply.try_send(Response::LayoutWaitComplete);
        false
    });
}

/// Applies layout batches from clients and Lua handlers.
pub(crate) fn apply_layout_ops(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: RemovableStrips,
    displays: LayoutDisplays,
    config: Res<Config>,
    mut commands: Commands,
    mut processed: MessageWriter<LayoutOpsProcessed>,
) {
    let batches: Vec<(Vec<LayoutOp>, Option<Reply>)> = messages
        .read()
        .filter_map(|message| match message {
            Event::Command {
                command: Command::Layout(ops),
            } if !ops.is_empty() => Some((ops.clone(), None)),
            Event::Apply { ops, respond_to } => Some((ops.clone(), Some(respond_to.clone()))),
            _ => None,
        })
        .collect();
    if batches.is_empty() {
        return;
    }

    let has_placement = batches
        .iter()
        .flat_map(|(ops, _)| ops)
        .any(|op| matches!(op, LayoutOp::Place { .. }));
    let original_focus = has_placement
        .then(|| windows.focused().map(|(_, entity)| entity))
        .flatten();
    let mut batch = LayoutBatch {
        floated: HashSet::new(),
        parked: HashSet::new(),
        moved_rows: HashMap::new(),
        active_space: None,
        cross_display: HashMap::new(),
        focused: original_focus,
        focus_change: None,
        ensure_visible: None,
        has_placement,
        notify_subscribers: false,
    };
    let mut replies = Vec::new();
    for (ops, reply) in batches {
        // Unmanaged inserts are deferred. Keep the existing per-request
        // tracking for SetFrame and Place.
        batch.floated.clear();
        let mut outcomes = reply.as_ref().map(|_| Vec::with_capacity(ops.len()));
        for op in ops {
            let result = apply(
                &op,
                &windows,
                &mut workspaces,
                &displays,
                &config,
                &mut batch,
                &mut commands,
            );
            if let Err(reason) = &result {
                debug!(target: "paneru::lua", "skipping {op:?}: {reason}");
            }
            if let Some(outcomes) = &mut outcomes {
                outcomes.push(match result {
                    Ok(()) => OpOutcome::Applied,
                    Err(reason) => OpOutcome::Refused(reason),
                });
            }
        }
        if let (Some(reply), Some(outcomes)) = (reply, outcomes) {
            replies.push((reply, outcomes));
        }
    }
    let notify_subscribers = batch.notify_subscribers;
    batch.finish(original_focus, &workspaces, &mut commands);
    for (reply, outcomes) in replies {
        commands.queue(move |_: &mut bevy::ecs::world::World| {
            _ = reply.try_send(Response::Applied(outcomes));
        });
    }
    if notify_subscribers {
        // The consumer runs in PostUpdate, after this batch and layout have run.
        processed.write(LayoutOpsProcessed);
    }
}

/// Applies one op, or explains why it could not be.
#[allow(clippy::too_many_lines)]
fn apply(
    op: &LayoutOp,
    windows: &Windows,
    workspaces: &mut RemovableStrips,
    displays: &LayoutDisplays,
    config: &Config,
    batch: &mut LayoutBatch,
    commands: &mut Commands,
) -> Result<(), String> {
    // Resolve up front so every arm below can assume the window still exists.
    let entity = if let Some(window_id) = op.target() {
        let Some((_, entity)) = windows.find(window_id) else {
            return Err(format!("window {window_id} is gone"));
        };
        Some(entity)
    } else {
        None
    };

    match *op {
        LayoutOp::Focus(_) => {
            let entity = entity.expect("Focus names a window");
            if batch.has_placement {
                batch.set_focus(Some(entity), true);
            } else {
                commands.focus_entity(entity, true);
            }
        }

        LayoutOp::Swap(_, other) => {
            let entity = entity.expect("Swap names a window");
            let Some((_, other_entity)) = windows.find(other) else {
                return Err(format!("window {other} is gone"));
            };
            if batch.floated.contains(&entity) || batch.floated.contains(&other_entity) {
                return Err("window was floated in this batch".into());
            }
            let Some((strip_entity, left, right)) = workspaces.iter().find_map(|item| {
                let left = item.strip.index_of(entity).ok()?;
                let right = item.strip.index_of(other_entity).ok()?;
                Some((item.entity, left, right))
            }) else {
                return Err("the two windows share no strip".into());
            };
            if left == right {
                return Ok(());
            }
            let Ok(mut item) = workspaces.get_mut(strip_entity) else {
                return Err("one of the windows is missing from its strip".into());
            };
            item.strip.swap(left, right);
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }

        LayoutOp::MoveToWorkspace {
            workspace, follow, ..
        } => {
            let entity = entity.expect("MoveToWorkspace names a window");
            // Virtual workspaces are numbered from one for a script and from
            // zero inside the layout.
            let Some(target_virtual_index) = workspace.checked_sub(1) else {
                return Err("workspaces are numbered from 1".into());
            };
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(VirtualMoveMarker {
                    target_virtual_index,
                    move_focus: if follow {
                        MoveFocus::Follow
                    } else {
                        MoveFocus::Stay
                    },
                });
                batch.notify_subscribers = true;
            }
        }

        LayoutOp::Place {
            space,
            workspace,
            index,
            onto,
            ..
        } => {
            let entity = entity.expect("Place names a window");
            let request = PlaceRequest {
                entity,
                space,
                workspace,
                index,
                onto,
            };
            let mut env = PlaceEnv {
                workspaces,
                config,
                batch,
                commands,
            };
            apply_place(request, &mut env, windows, displays)?;
        }

        LayoutOp::View {
            workspace,
            snap,
            space,
        } => {
            apply_view(
                (space, workspace, snap),
                workspaces,
                displays,
                config,
                batch,
                commands,
            )?;
        }

        LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        } => {
            apply_move_workspace(
                (space, workspace),
                (to_space, to_workspace),
                workspaces,
                displays,
                batch,
                commands,
            )?;
        }

        LayoutOp::SetFloating { .. } | LayoutOp::SetManaged { .. } => {
            let floating = match *op {
                LayoutOp::SetFloating { floating, .. } => floating,
                LayoutOp::SetManaged { managed, .. } => !managed,
                _ => unreachable!(),
            };
            let entity = entity.expect("SetFloating/SetManaged names a window");
            if floating {
                batch.floated.insert(entity);
            } else {
                batch.floated.remove(&entity);
            }
            set_floating(entity, floating, workspaces, commands);
            batch.notify_subscribers = true;
        }

        LayoutOp::SetWidth { ratio, .. } => {
            let entity = entity.expect("SetWidth names a window");
            if !ratio.is_finite() || ratio <= 0.0 {
                return Err("a width ratio must be positive".into());
            }
            if batch.floated.contains(&entity) {
                return Err("window was floated in this batch".into());
            }
            let Some(item) = workspaces.iter().find(|item| item.strip.contains(entity)) else {
                return Err("the window is in no strip".into());
            };
            // If this window crossed displays earlier in the batch, carry the
            // explicit width ratio forward so the delayed cross-display resize
            // does not overwrite it with the pre-move ratio.
            if !batch.cross_display.is_empty() {
                for member in item.strip.column_members(entity) {
                    if let Some(initial) = batch.cross_display.get_mut(&member) {
                        initial.ratio = Some(ratio);
                    }
                }
            }
            let is_focused = if batch.has_placement {
                batch.focused == Some(entity)
            } else {
                windows
                    .focused()
                    .is_some_and(|(_, focused)| focused == entity)
            };
            // The interactive resize path (`resize_window`, used by the menubar
            // width picker) does the real work for the focused window: pixel
            // size, viewport clamping, stacked siblings, reshuffle.
            if is_focused {
                commands.trigger(SendMessageTrigger(Event::Command {
                    command: Command::Window(Operation::SetWidth(ratio)),
                }));
                return Ok(());
            }
            // Any other window is resized here, against the usable width of
            // the display its strip is on, and given that share.
            let Some(viewport) = displays.viewports.viewport_of(item.child_of, config) else {
                return Err("the strip is on no display".into());
            };
            let width = round_px(ratio * f64::from(viewport.width()));
            resize_column_width(item.strip, entity, width, ratio, windows, commands);
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }

        LayoutOp::SetFrame { frame, .. } => {
            let entity = entity.expect("SetFrame names a window");
            // The layout engine owns a tiled window's geometry and will move
            // it back, so warn if the target isn't floated.
            if !batch.floated.contains(&entity)
                && windows
                    .get_managed(entity)
                    .is_some_and(|(_, _, unmanaged)| unmanaged.is_none())
            {
                debug!(
                    target: "paneru::lua",
                    "{op:?} targets a tiled window; float it first or the layout will move it back"
                );
            }
            let origin = Origin::new(frame.x, frame.y);
            let size = Size::new(frame.width.max(1), frame.height.max(1));
            commands.reposition_entity(entity, origin);
            commands.resize_entity(entity, size);
            batch.notify_subscribers = true;
        }

        LayoutOp::Stack { onto, tabs, .. } => {
            let entity = entity.expect("Stack names a window");
            let Some((_, onto_entity)) = windows.find(onto) else {
                return Err(format!("window {onto} is gone"));
            };
            if entity == onto_entity {
                return Err("cannot stack a window onto itself".into());
            }
            if batch.floated.contains(&entity) || batch.floated.contains(&onto_entity) {
                return Err("window was floated in this batch".into());
            }
            let Some((strip_entity, entity_index, onto_index, has_fullscreen, is_stack, is_tabbed)) =
                workspaces.iter().find_map(|item| {
                    let entity_index = item.strip.index_of(entity).ok()?;
                    let onto_index = item.strip.index_of(onto_entity).ok()?;
                    let has_fullscreen = [entity_index, onto_index]
                        .iter()
                        .any(|&at| matches!(item.strip.get(at), Ok(Column::Fullscren(_))));
                    let is_stack = matches!(item.strip.get(entity_index), Ok(Column::Stack(_)));
                    let is_tabbed = item.strip.is_tabbed_display(entity);
                    Some((
                        item.entity,
                        entity_index,
                        onto_index,
                        has_fullscreen,
                        is_stack,
                        is_tabbed,
                    ))
                })
            else {
                return Err("the two windows share no strip".into());
            };
            if has_fullscreen {
                return Err("cannot stack a fullscreen window".into());
            }
            if entity_index == onto_index {
                if tabs == is_tabbed {
                    return Ok(());
                }
                if !is_stack {
                    return Err("the layout refused the stack".into());
                }
                let Ok(mut item) = workspaces.get_mut(strip_entity) else {
                    return Err("one of the windows is missing from its strip".into());
                };
                let strip = &mut item.strip;
                let active = windows
                    .focused()
                    .map(|(_, focused)| focused)
                    .filter(|&focused| strip.index_of(focused).ok() == Some(entity_index))
                    .unwrap_or(onto_entity);
                if strip.toggle_tabbed_display(active).is_none() {
                    return Err("the layout refused the stack".into());
                }
                commands.reshuffle_around(active);
                batch.notify_subscribers = true;
                return Ok(());
            }
            let Ok(mut item) = workspaces.get_mut(strip_entity) else {
                return Err("one of the windows is missing from its strip".into());
            };
            let strip = &mut item.strip;
            // `LayoutStrip::stack` joins a column onto its left neighbour, so
            // first bring the window, alone, to just right of `onto`'s column:
            // the window set told the script it would land in `onto`'s column,
            // not in whichever one happened to sit to its left.
            strip.remove(entity);
            let Ok(index) = strip.index_of(onto_entity) else {
                return Err("the target window is missing from its strip".into());
            };
            strip.insert_at(index + 1, entity);
            if strip.stack(entity).is_err() {
                return Err("the layout refused the stack".into());
            }
            if let Some(column) = strip.column(index) {
                adopt_column_width_share(column, [entity], windows, commands);
            }
            if tabs != strip.is_tabbed_display(entity) {
                let active = windows
                    .focused()
                    .map(|(_, focused)| focused)
                    .filter(|&focused| strip.index_of(focused).ok() == Some(index))
                    .unwrap_or(onto_entity);
                strip.toggle_tabbed_display(active);
            }
            // As `window stack` does: a full-width window would keep its width
            // in a column it now shares.
            commands.clear_full_width(entity);
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }

        LayoutOp::Unstack(_) => {
            let entity = entity.expect("Unstack names a window");
            if batch.floated.contains(&entity) {
                return Err("window was floated in this batch".into());
            }
            let Some((strip_entity, in_stack)) = workspaces.iter().find_map(|item| {
                let index = item.strip.index_of(entity).ok()?;
                let in_stack = matches!(item.strip.get(index), Ok(Column::Stack(_)));
                Some((item.entity, in_stack))
            }) else {
                return Err("the window is in no strip".into());
            };
            if !in_stack {
                return Err("the window is not in a stack".into());
            }
            let Ok(mut item) = workspaces.get_mut(strip_entity) else {
                return Err("the window is in no strip".into());
            };
            let strip = &mut item.strip;
            if strip.unstack(entity).is_err() {
                return Err("the window is not in a stack".into());
            }
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }
    }
    Ok(())
}

fn apply_view(
    (space, workspace, snap): (Option<WorkspaceId>, u32, bool),
    workspaces: &RemovableStrips,
    displays: &LayoutDisplays,
    config: &Config,
    batch: &mut LayoutBatch,
    commands: &mut Commands,
) -> Result<(), String> {
    let Some(index) = workspace.checked_sub(1) else {
        return Err("workspaces are numbered from 1".into());
    };
    let target_space = match space {
        Some(space) => space,
        None => batch
            .active_space
            .or_else(|| {
                workspaces.iter().find_map(|item| {
                    let active = item.active && !batch.moved_rows.contains_key(&item.entity);
                    active.then(|| item.strip.id())
                })
            })
            .ok_or("no active workspace")?,
    };
    let mut display_entity = None;
    let mut any_on_space = false;
    let mut fullscreen = false;
    let mut next_number = 0u32;
    let mut existing = None;
    for item in workspaces.iter() {
        if item.strip.id() != target_space {
            continue;
        }
        any_on_space = true;
        fullscreen |= item.strip.is_fullscreen();
        next_number = next_number.max(item.strip.virtual_index + 1);
        let moved_to = batch.moved_rows.get(&item.entity).copied();
        let is_shown =
            moved_to.is_none() && (item.active || displays.selected.contains(item.entity));
        let item_display = moved_to.or_else(|| item.child_of.map(ChildOf::parent));
        if is_shown || display_entity.is_none() {
            display_entity = item_display.or(display_entity);
        }
        if item.strip.virtual_index == index {
            existing = Some((item.entity, is_shown));
        }
    }
    if !any_on_space {
        return Err(format!("no such space {target_space}"));
    }
    if fullscreen {
        return Err(format!("space {target_space} is fullscreen"));
    }
    let Some(display_entity) = display_entity else {
        return Err(format!(
            "space {target_space} has no workspace on a display"
        ));
    };
    let (display, dock) = displays
        .viewports
        .get(display_entity)
        .map_err(|_| "target display is gone")?;
    if !displays
        .window_manager
        .active_display_space(display.id())
        .is_ok_and(|active| active == target_space)
    {
        return Err(format!("native Space {target_space} is not shown"));
    }
    if config.renumber_workspaces() && existing.is_none() && index > next_number {
        return Err(format!(
            "space {target_space} has no workspace {}",
            index + 1
        ));
    }
    if existing.is_some_and(|(_, is_shown)| is_shown) {
        return Ok(());
    }
    if let Some((entity, _)) = existing {
        if let Ok(mut row) = commands.get_entity(entity) {
            row.try_insert(ActiveWorkspaceMarker);
            if snap {
                row.try_insert(SnapActivation);
            }
        }
    } else {
        let origin = display.actual_display_bounds(dock, config).min;
        let mut spawned = commands.spawn_layout_strip(
            LayoutStrip::new(target_space, index),
            origin,
            display_entity,
            true,
        );
        if snap {
            spawned.insert(SnapActivation);
        }
    }
    if !displays.active_displays.contains(display_entity)
        && let Ok(mut display_cmd) = commands.get_entity(display_entity)
    {
        display_cmd.try_insert(ActiveDisplayMarker);
    }
    batch.active_space = Some(target_space);
    Ok(())
}

fn renumber_strip_space(
    workspaces: &mut RemovableStrips,
    space: WorkspaceId,
    changes: &[(u32, u32)],
) {
    let updates: Vec<(Entity, u32)> = changes
        .iter()
        .filter_map(|(old, new)| {
            workspaces
                .iter()
                .find(|item| item.strip.id() == space && item.strip.virtual_index == *old)
                .map(|item| (item.entity, *new))
        })
        .collect();
    for (entity, number) in updates {
        if let Ok(mut item) = workspaces.get_mut(entity) {
            item.strip.virtual_index = number;
        }
    }
}

fn pick_neighbour_strip(
    workspaces: &RemovableStrips,
    space: WorkspaceId,
    moved: Entity,
    from: u32,
) -> Option<Entity> {
    let others = || {
        workspaces
            .iter()
            .filter(|item| item.strip.id() == space && item.entity != moved)
    };
    others()
        .filter(|item| item.strip.virtual_index < from)
        .max_by_key(|item| item.strip.virtual_index)
        .or_else(|| {
            others()
                .filter(|item| item.strip.virtual_index > from)
                .min_by_key(|item| item.strip.virtual_index)
        })
        .map(|item| item.entity)
}

fn apply_move_workspace(
    (space, workspace): (WorkspaceId, u32),
    (to_space, to_workspace): (WorkspaceId, u32),
    workspaces: &mut RemovableStrips,
    displays: &LayoutDisplays,
    batch: &mut LayoutBatch,
    commands: &mut Commands,
) -> Result<(), String> {
    let (Some(from), Some(to)) = (workspace.checked_sub(1), to_workspace.checked_sub(1)) else {
        return Err("workspaces are numbered from 1".into());
    };

    let row_display = |entity: Entity, child_of: Option<&ChildOf>| {
        batch
            .moved_rows
            .get(&entity)
            .copied()
            .or_else(|| child_of.map(ChildOf::parent))
    };

    let mut source_numbers = Vec::new();
    let mut target_numbers = Vec::new();
    let mut moving = None;
    let mut to_display = None;
    let mut to_fullscreen = false;

    for item in workspaces.iter() {
        let item_space = item.strip.id();
        let moved_in_batch = batch.moved_rows.contains_key(&item.entity);
        if item_space == space {
            source_numbers.push(item.strip.virtual_index);
            if item.strip.virtual_index == from {
                moving = Some((
                    item.entity,
                    row_display(item.entity, item.child_of),
                    item.active && !moved_in_batch,
                    !item.has_previous_position && !moved_in_batch,
                    item.strip.is_fullscreen(),
                ));
            }
        }
        if item_space == to_space {
            target_numbers.push(item.strip.virtual_index);
            to_fullscreen |= item.strip.is_fullscreen();
            to_display = to_display.or_else(|| row_display(item.entity, item.child_of));
        }
    }

    let Some((moved_entity, from_display, was_active, was_shown, moving_fullscreen)) = moving
    else {
        return Err(format!("workspace {workspace} of space {space} is gone"));
    };
    if moving_fullscreen || to_fullscreen {
        return Err("cannot move a fullscreen workspace".into());
    }
    let (Some(from_display), Some(to_display)) = (from_display, to_display) else {
        return Err(format!("no display for space {to_space}"));
    };
    if to_space == space && from == to {
        return Ok(());
    }
    if to_space != space {
        validate_space_move(
            displays,
            Some((from_display, space)),
            (to_display, to_space),
        )
        .map_err(str::to_string)?;
    }

    let target_slice = (to_space != space).then_some(target_numbers.as_slice());
    let Some(plan) = workspace_move(&source_numbers, from, target_slice, to) else {
        return Err(format!(
            "cannot move workspace {workspace} of space {space} to {to_workspace}"
        ));
    };

    if target_slice.is_none() {
        renumber_strip_space(workspaces, space, &plan.source);
        batch.notify_subscribers = true;
        return Ok(());
    }

    let neighbour = was_shown
        .then(|| pick_neighbour_strip(workspaces, space, moved_entity, from))
        .flatten();
    renumber_strip_space(workspaces, to_space, &plan.target);
    if let Ok(mut item) = workspaces.get_mut(moved_entity) {
        item.strip.set_id(to_space);
        item.strip.virtual_index = plan.moved;
    }
    batch.moved_rows.insert(moved_entity, to_display);
    if was_active {
        batch.active_space = Some(space);
    }

    let request = CrossDisplayWorkspaceMove {
        moved: moved_entity,
        from_space: space,
        from_display,
        to_space,
        to_display,
        target_number: plan.moved,
        was_active,
        was_shown,
        refill_first: plan.refill_first,
        neighbour,
    };
    commands.queue(move |world: &mut World| {
        finish_cross_display_workspace_move(world, request);
    });
    batch.notify_subscribers = true;
    Ok(())
}

struct PlaceSource {
    space: WorkspaceId,
    number: u32,
    active: bool,
    display: Option<Entity>,
    neighbour: Option<Entity>,
    index: Option<usize>,
}

fn resolve_place_onto(
    entity: Entity,
    onto: Option<WinID>,
    (space, target_index): (WorkspaceId, u32),
    source_is_stack: bool,
    windows: &Windows,
    workspaces: &RemovableStrips,
) -> Result<Option<(Entity, Option<f64>)>, String> {
    let Some(onto) = onto else {
        return Ok(None);
    };
    let Some((_, onto_entity)) = windows.find(onto) else {
        return Err(format!("window {onto} is gone"));
    };
    if onto_entity == entity {
        return Ok(Some((onto_entity, None)));
    }
    if source_is_stack {
        return Err("a stack can't be stacked onto a column; take a window out of it first".into());
    }
    let onto_share = workspaces.iter().find_map(|item| {
        let strip = item.strip;
        if strip.id() != space || strip.virtual_index != target_index {
            return None;
        }
        let col = strip.index_of(onto_entity).ok()?;
        let master = strip.get(col).ok()?.top()?;
        Some(windows.width_ratio(master))
    });
    let Some(share) = onto_share else {
        return Err("that column isn't on that workspace".into());
    };
    Ok(Some((onto_entity, share)))
}

fn restore_taken_column(
    source: Option<&PlaceSource>,
    workspaces: &mut RemovableStrips,
    entity: Entity,
    column: Column,
    tabbed: Option<Entity>,
) {
    for item in workspaces.iter_mut() {
        let mut strip = item.strip;
        if strip.contains(entity) {
            strip.remove(entity);
            break;
        }
    }
    if let Some(PlaceSource {
        space,
        number,
        index: Some(at),
        ..
    }) = source
    {
        for item in workspaces.iter_mut() {
            let mut strip = item.strip;
            if strip.id() == *space && strip.virtual_index == *number {
                strip.insert_column(*at, column, tabbed);
                break;
            }
        }
    }
}

fn validate_space_move(
    displays: &LayoutDisplays,
    source: Option<(Entity, WorkspaceId)>,
    (target_display, target_space): (Entity, WorkspaceId),
) -> Result<(), &'static str> {
    let (target_viewport, _) = displays
        .viewports
        .get(target_display)
        .map_err(|_| "destination display is gone")?;
    let shown = |display_id, space| {
        displays
            .window_manager
            .active_display_space(display_id)
            .is_ok_and(|shown| shown == space)
    };
    let Some((source_display, source_space)) = source else {
        if !shown(target_viewport.id(), target_space) {
            return Err("destination native Space is not shown");
        }
        return Ok(());
    };
    let cross_display = source_display != target_display;
    if !cross_display && source_space != target_space {
        return Err("cannot change native Spaces on the same display");
    }
    let (source_viewport, _) = displays
        .viewports
        .get(source_display)
        .map_err(|_| "source display is gone")?;
    // Check the current native Spaces before changing the layout. A snapshot
    // may predate a Space switch, and moving coordinates cannot restore that Space.
    if !shown(source_viewport.id(), source_space) {
        return Err("source native Space is not shown");
    }
    if cross_display && !shown(target_viewport.id(), target_space) {
        return Err("destination native Space is not shown");
    }
    Ok(())
}

struct SpaceTarget {
    display: Entity,
    exists: bool,
}

fn find_space_target(
    workspaces: &RemovableStrips,
    space: WorkspaceId,
    target_index: u32,
    config: &Config,
) -> Result<SpaceTarget, String> {
    let mut next_number = 0;
    let mut display = None;
    let mut exists = false;
    let mut fullscreen = false;
    for item in workspaces.iter() {
        if item.strip.id() != space {
            continue;
        }
        next_number = next_number.max(item.strip.virtual_index + 1);
        display = display.or(item.child_of.map(ChildOf::parent));
        if item.strip.virtual_index == target_index {
            exists = true;
            fullscreen = item.strip.is_fullscreen();
        }
    }
    let Some(display) = display else {
        return Err(format!("there is no desktop {space}"));
    };
    if fullscreen {
        return Err("cannot place a column in or out of a fullscreen strip".into());
    }
    if config.renumber_workspaces() && !exists && target_index != next_number {
        return Err(format!(
            "workspace {} doesn't exist, and isn't the next one",
            target_index + 1
        ));
    }
    Ok(SpaceTarget { display, exists })
}

fn take_place_source(
    workspaces: &mut RemovableStrips,
    entity: Entity,
    floating: bool,
) -> (Option<PlaceSource>, (Column, Option<Entity>)) {
    let mut source = None;
    let mut taken = None;
    for item in workspaces.iter_mut() {
        let (mut strip, active, parent) = (item.strip, item.active, item.child_of);
        if !strip.contains(entity) {
            continue;
        }
        source = Some(PlaceSource {
            space: strip.id(),
            number: strip.virtual_index,
            active,
            display: parent.map(ChildOf::parent),
            neighbour: strip
                .left_neighbour(entity)
                .or_else(|| strip.right_neighbour(entity)),
            index: strip.index_of(entity).ok(),
        });
        taken = if floating {
            strip.remove(entity);
            Some((Column::Single(entity), None))
        } else {
            strip.take_column(entity)
        };
        break;
    }
    (source, taken.unwrap_or((Column::Single(entity), None)))
}

struct PlaceRequest {
    entity: Entity,
    space: WorkspaceId,
    workspace: u32,
    index: Option<usize>,
    onto: Option<WinID>,
}

struct PlaceEnv<'a, 'rw, 'rs, 'cw, 'cs> {
    workspaces: &'a mut RemovableStrips<'rw, 'rs>,
    config: &'a Config,
    batch: &'a mut LayoutBatch,
    commands: &'a mut Commands<'cw, 'cs>,
}

fn insert_place_column(
    env: &mut PlaceEnv<'_, '_, '_, '_, '_>,
    displays: &LayoutDisplays,
    request: &PlaceRequest,
    (target_index, target): (u32, SpaceTarget),
    (column, tabbed): (Column, Option<Entity>),
    (source, onto_target): (Option<&PlaceSource>, Option<(Entity, Option<f64>)>),
) -> Result<(), String> {
    if let Some((onto_entity, onto_share)) = onto_target {
        let stacked = env.workspaces.iter_mut().find_map(|mut item| {
            let strip = &mut item.strip;
            (strip.id() == request.space && strip.virtual_index == target_index).then(|| {
                let at = strip.index_of(onto_entity).ok()?;
                strip.insert_at(at + 1, request.entity);
                let result = strip.stack(request.entity).ok();
                if result.is_some() {
                    item.position.set_changed();
                }
                result
            })
        });
        if stacked.flatten().is_none() {
            restore_taken_column(source, env.workspaces, request.entity, column, tabbed);
            return Err("the layout refused the stack".into());
        }
        if let Some(share) = onto_share {
            env.commands.set_width_share(request.entity, share);
        }
        env.commands.clear_full_width(request.entity);
        return Ok(());
    }
    if target.exists {
        for mut item in env.workspaces.iter_mut() {
            if item.strip.id() == request.space && item.strip.virtual_index == target_index {
                let at = request.index.unwrap_or(item.strip.len());
                item.strip.insert_column(at, column, tabbed);
                item.position.set_changed();
                break;
            }
        }
        return Ok(());
    }
    let (display, dock) = displays
        .viewports
        .get(target.display)
        .expect("display checked before taking column");
    let viewport = display.actual_display_bounds(dock, env.config);
    let mut strip = LayoutStrip::new(request.space, target_index);
    strip.insert_column(0, column, tabbed);
    env.commands.spawn_parked_strip(
        strip,
        viewport.max - PARKED_STRIP_SLIVER,
        target.display,
        PreviousStripPosition {
            origin: viewport.min,
            focus: Some(request.entity),
        },
    );
    Ok(())
}

fn apply_place(
    request: PlaceRequest,
    env: &mut PlaceEnv<'_, '_, '_, '_, '_>,
    windows: &Windows,
    displays: &LayoutDisplays,
) -> Result<(), String> {
    let Some(target_index) = request.workspace.checked_sub(1) else {
        return Err("workspaces are numbered from 1".into());
    };
    let unmanaged = windows
        .get_managed(request.entity)
        .and_then(|(_, _, unmanaged)| unmanaged);
    match unmanaged {
        Some(Unmanaged::Minimized) => return Err("the window is minimized".into()),
        Some(Unmanaged::Hidden) => return Err("the window is hidden".into()),
        Some(Unmanaged::Floating) | None => {}
    }
    let floating = unmanaged.is_some();
    if env.batch.floated.contains(&request.entity) {
        return Err("window was floated in this batch".into());
    }
    if !floating
        && request.onto.is_none()
        && let Some(target) = env.workspaces.iter().find(|item| {
            item.strip.id() == request.space && item.strip.virtual_index == target_index
        })
    {
        let append = target
            .strip
            .len()
            .saturating_sub(usize::from(target.strip.contains(request.entity)));
        let changed = place_column(
            request.entity,
            (
                request.space,
                request.workspace,
                request.index.unwrap_or(append),
            ),
            windows,
            env.workspaces,
            displays,
            env.config,
            env.batch,
            env.commands,
        )?;
        env.batch.notify_subscribers |= changed;
        return Ok(());
    }

    let target = find_space_target(env.workspaces, request.space, target_index, env.config)?;
    let source_info = env.workspaces.iter().find_map(|item| {
        let strip = item.strip;
        let col_idx = strip.index_of(request.entity).ok()?;
        let is_stack = strip
            .get(col_idx)
            .is_ok_and(|col| col.window_iter().count() > 1);
        Some((
            strip.is_fullscreen(),
            is_stack,
            item.child_of.map(ChildOf::parent),
            strip.id(),
        ))
    });
    if source_info.is_some_and(|(fullscreen, ..)| fullscreen) {
        return Err("cannot place a column in or out of a fullscreen strip".into());
    }
    let source_is_stack = !floating && source_info.is_some_and(|(_, stack, ..)| stack);
    let onto_target = resolve_place_onto(
        request.entity,
        request.onto,
        (request.space, target_index),
        source_is_stack,
        windows,
        env.workspaces,
    )?;
    if let Some((onto_entity, _)) = onto_target
        && onto_entity == request.entity
    {
        return Ok(());
    }
    let source_space = match source_info.filter(|_| !floating) {
        Some((_, _, parent, space)) => Some((parent.ok_or("source has no display")?, space)),
        None => None,
    };
    validate_space_move(displays, source_space, (target.display, request.space))?;

    let (source, taken) = take_place_source(env.workspaces, request.entity, floating);
    let members: Vec<Entity> = taken.0.window_iter().collect();
    let display_entity = target.display;
    insert_place_column(
        env,
        displays,
        &request,
        (target_index, target),
        taken,
        (source.as_ref(), onto_target),
    )?;
    finish_place(
        env,
        (request.entity, request.space, target_index, display_entity),
        floating,
        source,
        members,
        onto_target,
    );
    Ok(())
}

fn finish_place(
    env: &mut PlaceEnv<'_, '_, '_, '_, '_>,
    (entity, space, target_index, display_entity): (Entity, WorkspaceId, u32, Entity),
    floating: bool,
    source: Option<PlaceSource>,
    members: Vec<Entity>,
    onto_target: Option<(Entity, Option<f64>)>,
) {
    let moved_focus = env
        .batch
        .focused
        .is_some_and(|focused| members.contains(&focused));
    if floating && let Ok(mut entity_commands) = env.commands.get_entity(entity) {
        entity_commands.try_insert(PlacedInStrip {
            keep_width_share: onto_target.is_some(),
        });
        entity_commands.try_remove::<Unmanaged>();
    }

    let crossing = source
        .as_ref()
        .and_then(|s| s.display)
        .is_some_and(|from_display| from_display != display_entity);
    if crossing {
        ColumnInTransit::spawn(members.clone(), env.commands);
    }
    if crossing || onto_target.is_some_and(|(_, share)| share.is_some()) {
        env.commands.queue(move |world: &mut World| {
            convert_widths(world, &members, display_entity, "place");
        });
    }

    if let Some(PlaceSource {
        space: from_space,
        number: from_number,
        active: true,
        neighbour: Some(neighbour),
        ..
    }) = source
        && moved_focus
        && (from_space != space || from_number != target_index)
    {
        env.batch.set_focus(Some(neighbour), false);
    }
    if let Some(PlaceSource {
        neighbour: Some(neighbour),
        ..
    }) = source
    {
        env.commands.reshuffle_around(neighbour);
    }
    env.commands.reshuffle_around(entity);
    env.batch.notify_subscribers = true;
}

/// Place a whole tiled column without switching displays or workspaces.
/// Returns `Ok(true)` if the column moved or changed slots, `Ok(false)` if it
/// was already at the requested slot.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn place_column(
    entity: Entity,
    (space, workspace, index): (WorkspaceId, u32, usize),
    windows: &Windows,
    workspaces: &mut RemovableStrips,
    displays: &LayoutDisplays,
    config: &Config,
    batch: &mut LayoutBatch,
    commands: &mut Commands,
) -> Result<bool, &'static str> {
    let workspace = workspace
        .checked_sub(1)
        .ok_or("workspaces are numbered from 1")?;
    let source = workspaces
        .iter()
        .find(|item| item.strip.contains(entity))
        .ok_or("window is not tiled")?;
    let target = workspaces
        .iter()
        .find(|item| item.strip.id() == space && item.strip.virtual_index == workspace)
        .ok_or("destination workspace is gone")?;
    if source.strip.is_fullscreen() || target.strip.is_fullscreen() {
        return Err("cannot place a column in or out of a fullscreen strip");
    }

    let source_display = source.child_of.ok_or("source has no display")?.parent();
    let target_display = target
        .child_of
        .ok_or("destination has no display")?
        .parent();
    let cross_display = source_display != target_display;
    validate_space_move(
        displays,
        Some((source_display, source.strip.id())),
        (target_display, space),
    )?;
    let (source_viewport, source_dock) = displays
        .viewports
        .get(source_display)
        .map_err(|_| "source display is gone")?;
    let (target_viewport, _) = displays
        .viewports
        .get(target_display)
        .map_err(|_| "destination display is gone")?;

    let from = source
        .strip
        .index_of(entity)
        .map_err(|_| "source column is gone")?;
    let column = source
        .strip
        .get(from)
        .map_err(|_| "source column is gone")?;
    let source_focus = batch.focused.filter(|_| source.active);
    let moved_focus =
        source_focus.filter(|focused| column.window_iter().any(|member| member == *focused));
    if source.entity == target.entity {
        if index >= source.strip.len() {
            return Err("column index is outside the destination");
        }
        if from != index {
            let source_id = source.entity;
            let mut item = workspaces
                .get_mut(source_id)
                .map_err(|_| "source workspace is gone")?;
            item.strip.move_column(from, index);
            if moved_focus.is_some() {
                batch.ensure_visible = moved_focus;
            }
            return Ok(true);
        }
        return Ok(false);
    }

    let neighbour = moved_focus.and_then(|focused| {
        source
            .strip
            .left_neighbour(focused)
            .or_else(|| source.strip.right_neighbour(focused))
    });
    let column_width = column.width(&|member| windows.moving_frame(member));
    let removed_left = !source.has_previous_position
        && source_focus.is_some_and(|focused| {
            source
                .strip
                .index_of(focused)
                .is_ok_and(|focused_index| from < focused_index)
        });
    let source_bounds = source_viewport.actual_display_bounds(source_dock, config);
    let park_target = !target.active
        && !target.has_previous_position
        && !displays.selected.contains(target.entity);

    let [mut source, mut target] = workspaces
        .get_many_mut([source.entity, target.entity])
        .map_err(|_| "source or destination workspace is gone")?;
    if !source.strip.transfer_column(&mut target.strip, from, index) {
        return Err("invalid destination column slot");
    }
    if removed_left && let Some(width) = column_width.filter(|width| *width > 0) {
        compensate_left_removal(
            width,
            &mut source.position,
            source.reposition.as_deref_mut(),
            source.scrolling.as_deref_mut(),
            source.has_manual_offset,
            source_bounds.min.x,
            config,
        );
    }
    if park_target && batch.parked.insert(target.entity) {
        let previous = PreviousStripPosition {
            origin: target.position.0,
            focus: None,
        };
        target.position.0 = target_viewport.bounds().max - PARKED_STRIP_SLIVER;
        if let Ok(mut entity_commands) = commands.get_entity(target.entity) {
            entity_commands
                .try_insert(previous)
                .try_remove::<(Scrolling, RepositionMarker)>();
        }
    }
    if moved_focus.is_some() {
        batch.ensure_visible = None;
        batch.set_focus(neighbour, false);
    }
    if cross_display {
        // A later move in this dispatch still sees the original window
        // geometry, so keep the ratio from before the first crossing.
        for window in column.window_iter() {
            batch
                .cross_display
                .entry(window)
                .or_insert(InitialColumnWidth {
                    display: source_display,
                    ratio: windows.width_ratio(window),
                });
        }
    }
    Ok(true)
}

/// Takes a window out of the tiling layout or puts it back. Mirrors
/// `manage_window`: floating→tiled has to re-append the window to a strip
/// itself, since nothing downstream does it automatically.
fn set_floating(
    entity: Entity,
    floating: bool,
    workspaces: &mut RemovableStrips,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if floating {
            entity_commands.try_insert(Unmanaged::Floating);
        } else {
            entity_commands.try_remove::<Unmanaged>();
        }
    }

    if !floating
        && !workspaces.iter().any(|item| item.strip.contains(entity))
        && let Some(mut item) = workspaces.iter_mut().find(|item| item.active)
    {
        item.strip.append(entity);
        commands.reshuffle_around(entity);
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
    let (display_id, display_width) = (
        found.id(),
        found
            .actual_display_bounds(
                world.get::<DockPosition>(display),
                world.resource::<Config>(),
            )
            .width(),
    );
    if display_width <= 0 {
        return;
    }
    for &window in windows {
        let Ok(mut entity) = world.get_entity_mut(window) else {
            continue;
        };
        let Some(share) = entity.get::<WidthRatio>().map(|share| share.0) else {
            continue;
        };
        let width = round_px(share * f64::from(display_width)).max(1);
        if entity.take::<ResizeMarker>().is_some() {
            entity.insert(DroppedResize);
        }
        let id = entity.get::<Window>().map(|window| window.id());
        if let Some(mut bounds) = entity.get_mut::<Bounds>()
            && bounds.0.x != width
        {
            bounds.0.x = width;
        }
        info!(
            "width: window {id:?} share {share:.3} -> {width} px on display {display_id} ({path})"
        );
    }
}

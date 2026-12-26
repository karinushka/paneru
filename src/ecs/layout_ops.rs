//! Replays a client or Lua handler's [`LayoutOp`]s against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

use crate::types::windowset::LayoutOp;
use bevy::ecs::entity::Entity;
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
    Column, DisplayViewports, PARKED_STRIP_SLIVER, RemovableStrips, adopt_column_width_share,
    compensate_left_removal, resize_column_width,
};
use crate::ecs::params::{LayoutMotion, Windows};
use crate::ecs::workspace::{
    PreviousStripPosition, VirtualMoveMarker, move_workspace, view_workspace,
};
use crate::ecs::{
    Bounds, DockPosition, DroppedResize, FocusedMarker, RepositionMarker, ReshuffleAroundMarker,
    ResizeAnchor, ResizeMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger,
    SpawnCommandsExt, Unmanaged, WidthRatio,
};
use crate::events::{Event, Reply};
use crate::manager::{Display, Origin, Size, Window, WindowManager};
use crate::platform::WorkspaceId;
use crate::types::wire::{OpOutcome, Response};
use crate::util::round_px;

#[derive(SystemParam)]
pub(crate) struct LayoutDisplays<'w, 's> {
    viewports: DisplayViewports<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    selected: Query<'w, 's, (), With<SelectedVirtualMarker>>,
}

struct LayoutBatch {
    floated: HashSet<Entity>,
    parked: HashSet<Entity>,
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
            ..
        } => {
            let entity = entity.expect("Place names a window");
            let result = if batch.floated.contains(&entity) {
                Err("window was floated in this batch")
            } else {
                place_column(
                    entity,
                    (space, workspace, index),
                    windows,
                    workspaces,
                    displays,
                    config,
                    batch,
                    commands,
                )
            };
            batch.notify_subscribers |= result?;
        }

        LayoutOp::View {
            workspace,
            snap,
            space,
        } => {
            let Some(index) = workspace.checked_sub(1) else {
                return Err("workspaces are numbered from 1".into());
            };
            let target_space = match space {
                Some(space) => {
                    if !workspaces.iter().any(|item| item.strip.id() == space) {
                        return Err(format!("no such space {space}"));
                    }
                    space
                }
                None => workspaces
                    .iter()
                    .find_map(|item| item.active.then(|| item.strip.id()))
                    .ok_or("no active workspace")?,
            };
            commands.queue(move |world: &mut World| {
                view_workspace(world, target_space, index, snap);
            });
            return Ok(());
        }

        LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        } => {
            let (Some(from), Some(to)) = (workspace.checked_sub(1), to_workspace.checked_sub(1))
            else {
                return Err("workspaces are numbered from 1".into());
            };
            commands.queue(move |world: &mut World| {
                move_workspace(world, space, from, to_space, to);
            });
            batch.notify_subscribers = true;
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
    if !cross_display && source.strip.id() != space {
        return Err("cannot change native Spaces on the same display");
    }
    let (source_viewport, source_dock) = displays
        .viewports
        .get(source_display)
        .map_err(|_| "source display is gone")?;
    let (target_viewport, _) = displays
        .viewports
        .get(target_display)
        .map_err(|_| "destination display is gone")?;
    // Check the current native Spaces before changing the layout. A snapshot
    // may predate a Space switch, and moving coordinates cannot restore that Space.
    let shown = |display_id, space| {
        displays
            .window_manager
            .active_display_space(display_id)
            .is_ok_and(|shown| shown == space)
    };
    if !shown(source_viewport.id(), source.strip.id()) {
        return Err("source native Space is not shown");
    }
    if cross_display && !shown(target_viewport.id(), space) {
        return Err("destination native Space is not shown");
    }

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

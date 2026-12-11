//! Replays a script's [`LayoutOp`]s (returned by a Lua handler that
//! transformed a `WindowSet`) against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

use crate::types::windowset::LayoutOp;
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::query::With;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::ResMut;
use bevy::ecs::system::{Commands, Query, Res, SystemParam};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::platform::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::debug;
use tracing::info;

use crate::commands::{Command, MoveFocus, Operation, schedule_cross_display_resize};
use crate::config::Config;
use crate::ecs::drag::ColumnInTransit;
use crate::ecs::layout::{
    Column, DisplayViewports, LayoutStrip, PARKED_STRIP_SLIVER, RemovableStrips,
    compensate_left_removal,
};
use crate::ecs::params::{FrameActivity, Windows};
use crate::ecs::workspace::{
    PreviousStripPosition, SnapNextSwitch, VirtualMoveMarker, move_workspace, view_workspace,
};
use crate::ecs::{
    Bounds, DockPosition, DroppedResize, FocusedMarker, FullWidthMarker, Position,
    RepositionMarker, ReshuffleAroundMarker, ResizeAnchor, ResizeMarker, Scrolling,
    SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, Unmanaged, WidthRatio,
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
/// Marks a floating window that [`LayoutOp::Place`] has already inserted into
/// its target strip, so [`window_managed_trigger`](super::triggers::window_managed_trigger)
/// leaves it in that slot instead of re-inserting it at its previous slot.
#[derive(Component)]
pub(crate) struct PlacedInStrip;

/// Explicit waiters for a still layout, separate from operation replies.
#[derive(Default, Resource)]
pub(crate) struct LayoutWaiters(Vec<(Reply, Instant, bool)>);

/// Applies the layout operations a Lua handler returned, or a client sent.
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
                op,
                &windows,
                &mut workspaces,
                &displays,
                &config,
                &mut batch,
                &mut commands,
            );
            if let Some(outcomes) = &mut outcomes {
                outcomes.push(match result {
                    Ok(()) => OpOutcome::Applied,
                    Err(why) => OpOutcome::Refused(why),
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
        commands.queue(move |_: &mut World| {
            _ = reply.try_send(Response::Applied(outcomes));
        });
    }
    if notify_subscribers {
        // The consumer runs in PostUpdate, after this batch and layout have run.
        processed.write(LayoutOpsProcessed);
    }
}

pub(crate) fn answer_layout_waiters(
    mut messages: MessageReader<Event>,
    mut pending: ResMut<LayoutWaiters>,
    activity: FrameActivity,
) {
    pending
        .0
        .extend(messages.read().filter_map(|event| match event {
            Event::AwaitLayout { respond_to } => Some((respond_to.clone(), Instant::now(), true)),
            _ => None,
        }));
    let moving = activity.has_layout_motion();
    pending.0.retain_mut(|(reply, since, first_tick)| {
        // Give deferred layout changes a tick to register before answering.
        if (std::mem::take(first_tick) || moving) && since.elapsed() < Duration::from_secs(2) {
            return true;
        }
        _ = reply.try_send(Response::LayoutWaitComplete);
        false
    });
}

/// Applies one op, or says why it could not be.
#[allow(clippy::too_many_lines)]
fn apply(
    op: LayoutOp,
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
            return refuse(&op, format!("window {window_id} is gone"));
        };
        Some(entity)
    } else {
        None
    };

    match op {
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
                return refuse(&op, format!("window {other} is gone"));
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
                return refuse(&op, "workspaces are numbered from 1".to_string());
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

        LayoutOp::View {
            workspace,
            snap,
            space,
        } => {
            let Some(index) = workspace.checked_sub(1) else {
                return refuse(&op, "workspaces are numbered from 1".to_string());
            };
            let active = workspaces
                .iter()
                .find_map(|item| item.active.then(|| item.strip.id()));
            // Another space's workspace is shown on its own display, not the
            // active one's.
            if let Some(space) = space.filter(|space| Some(*space) != active) {
                if !workspaces.iter().any(|item| item.strip.id() == space) {
                    return refuse(&op, format!("no such space {space}"));
                }
                commands.queue(move |world: &mut bevy::ecs::world::World| {
                    view_workspace(world, space, index, snap);
                });
                return Ok(());
            }
            if snap {
                commands.insert_resource(SnapNextSwitch);
            }
            commands.trigger(SendMessageTrigger(Event::Command {
                command: Command::Window(Operation::VirtualNumber(index)),
            }));
        }

        LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        } => {
            let (Some(from), Some(to)) = (workspace.checked_sub(1), to_workspace.checked_sub(1))
            else {
                return refuse(&op, "workspaces are numbered from 1".to_string());
            };
            commands.queue(move |world: &mut bevy::ecs::world::World| {
                move_workspace(world, space, from, to_space, to);
            });
            batch.notify_subscribers = true;
        }

        LayoutOp::Place {
            space,
            workspace,
            index,
            onto,
            ..
        } => {
            let entity = entity.expect("Place names a window");
            let Some(target_index) = workspace.checked_sub(1) else {
                return refuse(&op, "workspaces are numbered from 1");
            };
            let unmanaged = windows
                .get_managed(entity)
                .and_then(|(_, _, unmanaged)| unmanaged);
            match unmanaged {
                Some(Unmanaged::Minimized) => return refuse(&op, "the window is minimized"),
                Some(Unmanaged::Hidden) => return refuse(&op, "the window is hidden"),
                Some(Unmanaged::Floating) | None => {}
            }
            let floating = unmanaged.is_some();
            if batch.floated.contains(&entity) {
                return refuse(&op, "window was floated in this batch");
            }
            if !floating
                && onto.is_none()
                && let Some(target) = workspaces.iter().find(|item| {
                    item.strip.id() == space && item.strip.virtual_index == target_index
                })
            {
                let append = target
                    .strip
                    .len()
                    .saturating_sub(usize::from(target.strip.contains(entity)));
                let slot = index.unwrap_or(append);
                match place_column(
                    entity,
                    (space, workspace, slot),
                    windows,
                    workspaces,
                    displays,
                    config,
                    batch,
                    commands,
                ) {
                    Ok(changed) => batch.notify_subscribers |= changed,
                    Err(reason) => return refuse(&op, reason),
                }
                return Ok(());
            }

            // The workspaces of the space: where the target is, and whether it
            // can be made (only the next number, so the numbers stay whole).
            let mut next_number = 0;
            let mut display_entity = None;
            let mut target_exists = false;
            for item in workspaces.iter() {
                let (strip, parent) = (item.strip, item.child_of);
                if strip.id() != space {
                    continue;
                }
                next_number = next_number.max(strip.virtual_index + 1);
                display_entity = display_entity.or(parent.map(ChildOf::parent));
                target_exists |= strip.virtual_index == target_index;
            }
            let Some(display_entity) = display_entity else {
                return refuse(&op, format!("there is no desktop {space}"));
            };
            if !target_exists && target_index != next_number {
                return refuse(
                    &op,
                    format!("workspace {workspace} doesn't exist, and isn't the next one"),
                );
            }

            let onto_entity = match onto {
                Some(onto) => {
                    let Some((_, onto_entity)) = windows.find(onto) else {
                        return refuse(&op, format!("window {onto} is gone"));
                    };
                    if onto_entity == entity {
                        return Ok(());
                    }
                    let in_target = workspaces.iter().any(|item| {
                        let strip = item.strip;
                        strip.id() == space
                            && strip.virtual_index == target_index
                            && strip.contains(onto_entity)
                    });
                    if !in_target {
                        return refuse(&op, "that column isn't on that workspace");
                    }
                    Some(onto_entity)
                }
                None => None,
            };

            // Out of where it is: the whole column, or a float alone.
            let mut source = None;
            let mut taken = None;
            for item in workspaces.iter_mut() {
                let (mut strip, active, parent) = (item.strip, item.active, item.child_of);
                if !strip.contains(entity) {
                    continue;
                }
                source = Some((
                    strip.id(),
                    strip.virtual_index,
                    active,
                    parent.map(ChildOf::parent),
                    strip
                        .left_neighbour(entity)
                        .or_else(|| strip.right_neighbour(entity)),
                    strip.index_of(entity).ok(),
                ));
                taken = if floating {
                    strip.remove(entity);
                    Some((Column::Single(entity), None))
                } else {
                    strip.take_column(entity)
                };
                break;
            }
            let (column, tabbed) = taken.unwrap_or((Column::Single(entity), None));
            let members: Vec<Entity> = column.window_iter().collect();
            if onto_entity.is_some() && members.len() > 1 {
                // Put it back where it was.
                if let Some((id, number, _, _, _, Some(at))) = source {
                    for item in workspaces.iter_mut() {
                        let mut strip = item.strip;
                        if strip.id() == id && strip.virtual_index == number {
                            strip.insert_column(at, column, tabbed);
                            break;
                        }
                    }
                }
                return refuse(
                    &op,
                    "a stack can't be stacked onto a column; take a window out of it first",
                );
            }

            // Into the target.
            if let Some(onto_entity) = onto_entity {
                let stacked = workspaces.iter_mut().find_map(|item| {
                    let mut strip = item.strip;
                    (strip.id() == space && strip.virtual_index == target_index).then(|| {
                        let at = strip.index_of(onto_entity).ok()?;
                        strip.insert_at(at + 1, entity);
                        strip.stack(entity).ok()
                    })
                });
                if stacked.flatten().is_none() {
                    // Back where it was, still a column of its own.
                    for item in workspaces.iter_mut() {
                        let mut strip = item.strip;
                        strip.remove(entity);
                    }
                    if let Some((id, number, _, _, _, Some(at))) = source {
                        for item in workspaces.iter_mut() {
                            let mut strip = item.strip;
                            if strip.id() == id && strip.virtual_index == number {
                                strip.insert_column(at, column, tabbed);
                                break;
                            }
                        }
                    }
                    return refuse(&op, "the layout refused the stack");
                }
                if windows.full_width(entity).is_some()
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    entity_commands.try_remove::<FullWidthMarker>();
                }
            } else if target_exists {
                for item in workspaces.iter_mut() {
                    let mut strip = item.strip;
                    if strip.id() == space && strip.virtual_index == target_index {
                        let at = index.unwrap_or(strip.len());
                        strip.insert_column(at, column, tabbed);
                        break;
                    }
                }
            } else if let Ok((display, dock)) = displays.viewports.get(display_entity) {
                // A new workspace is kept out of sight, as the display's own
                // is still the one shown.
                let viewport = display.actual_display_bounds(dock, config);
                let mut strip = LayoutStrip::new(space, target_index);
                strip.insert_column(0, column, tabbed);
                commands.spawn_parked_strip(
                    strip,
                    viewport.max - PARKED_STRIP_SLIVER,
                    display_entity,
                    PreviousStripPosition {
                        origin: viewport.min,
                        focus: Some(entity),
                    },
                );
            } else {
                return refuse(&op, "the desktop is on no display");
            }

            if floating {
                batch.floated.remove(&entity);
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(PlacedInStrip);
                    entity_commands.try_remove::<Unmanaged>();
                }
            }

            // On another display, its share of that display's viewport.
            if let Some((_, _, _, Some(from_display), _, _)) = source
                && from_display != display_entity
            {
                let members = members.clone();
                commands.queue(move |world: &mut World| {
                    convert_widths(world, &members, display_entity, "place");
                });
            }

            // A strip out of sight needs a nudge to take the window out of
            // sight with it.
            commands.queue(move |world: &mut bevy::ecs::world::World| {
                let mut strips = world.query::<(&LayoutStrip, &mut Position)>();
                for (strip, mut position) in strips.iter_mut(world) {
                    if strip.id() == space && strip.virtual_index == target_index {
                        position.set_changed();
                    }
                }
            });

            // Focus goes to what was beside it, if it had it from a strip
            // that stays on show.
            if let Some((_, _, true, _, Some(neighbour), _)) = source
                && windows
                    .focused()
                    .is_some_and(|(_, focused)| members.contains(&focused))
            {
                commands.focus_entity(neighbour, false);
            }
            if let Some((_, _, _, _, Some(neighbour), _)) = source {
                commands.reshuffle_around(neighbour);
            }
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }

        LayoutOp::SetFloating { floating, .. } => {
            let entity = entity.expect("SetFloating names a window");
            if floating {
                batch.floated.insert(entity);
            } else {
                batch.floated.remove(&entity);
            }
            set_floating(entity, floating, workspaces, commands);
            batch.notify_subscribers = true;
        }

        LayoutOp::SetManaged { managed, .. } => {
            let entity = entity.expect("SetManaged names a window");
            if managed {
                batch.floated.remove(&entity);
            } else {
                batch.floated.insert(entity);
            }
            set_floating(entity, !managed, workspaces, commands);
            batch.notify_subscribers = true;
        }

        LayoutOp::SetWidth { ratio, .. } => {
            let entity = entity.expect("SetWidth names a window");
            if !ratio.is_finite() || ratio <= 0.0 {
                return refuse(&op, "a width ratio must be positive".to_string());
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
                let members: Vec<Entity> = item
                    .strip
                    .index_of(entity)
                    .ok()
                    .and_then(|index| item.strip.get(index).ok())
                    .map_or_else(|| vec![entity], |column| column.window_iter().collect());
                for member in members {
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
            // the display its strip is on. Storing a `WidthRatio` would not
            // do: nothing reacts to it, and the next bounds sync recomputes it
            // from the live frame.
            let Some(viewport) = item
                .child_of
                .and_then(|parent| displays.viewports.get(parent.parent()).ok())
                .map(|(display, dock)| display.actual_display_bounds(dock, config))
            else {
                return refuse(&op, "the strip is on no display".to_string());
            };
            let width = round_px(ratio * f64::from(viewport.width()));
            // Stacked siblings share a column, and so its width.
            let strip = item.strip;
            let members: Vec<Entity> = strip
                .index_of(entity)
                .ok()
                .and_then(|index| strip.get(index).ok())
                .map_or_else(|| vec![entity], |column| column.window_iter().collect());
            for member in members {
                if let Some(size) = windows.size(member) {
                    commands.resize_entity(member, size.with_x(width));
                }
                commands.set_width_share(member, ratio);
            }
            if windows.full_width(entity).is_some()
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<FullWidthMarker>();
            }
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
                return refuse(&op, format!("window {onto} is gone"));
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
                return refuse(&op, "the two windows share no strip".to_string());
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
                return refuse(&op, "the target column is gone");
            };
            strip.insert_at(index + 1, entity);
            if strip.stack(entity).is_err() {
                return refuse(&op, "the layout refused the stack".to_string());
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
            if windows.full_width(entity).is_some()
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<FullWidthMarker>();
            }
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
                return refuse(&op, "the window is not in a stack".to_string());
            }
            commands.reshuffle_around(entity);
            batch.notify_subscribers = true;
        }
    }
    Ok(())
}

/// Logs why an op was not applied and hands the reason back for the client.
fn refuse(op: &LayoutOp, why: impl Into<String>) -> Result<(), String> {
    let why = why.into();
    debug!(target: "paneru::lua", "skipping {op:?}: {why}");
    Err(why)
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
        let ratio = column_width
            .filter(|_| source_bounds.width() > 0)
            .map(|width| f64::from(width) / f64::from(source_bounds.width()));
        // A later move in this dispatch still sees the original window
        // geometry, so keep the ratio from before the first crossing.
        for window in column.window_iter() {
            batch
                .cross_display
                .entry(window)
                .or_insert(InitialColumnWidth {
                    display: source_display,
                    ratio: windows.width_ratio(window).or(ratio),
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

/// How wide a window whose [`WidthRatio`] is `share` is on `display`: that
/// share of its padded viewport, and never wider than the viewport. A share
/// over 1 stays as it is, so the window is that wide again on a display that
/// has the room.
pub(crate) fn width_on(
    share: f64,
    display: &Display,
    dock: Option<&DockPosition>,
    config: &Config,
) -> i32 {
    let most = display.actual_display_bounds(dock, config).width();
    round_px(share * f64::from(most)).min(most)
}

/// The padded viewport's width of the display showing most of `frame`, if any
/// shows it.
pub(crate) fn viewport_under<'a>(
    frame: IRect,
    displays: impl IntoIterator<Item = (&'a Display, Option<&'a DockPosition>)>,
    config: &Config,
) -> Option<i32> {
    displays
        .into_iter()
        .map(|(display, dock)| {
            let overlap = frame.intersect(display.bounds());
            let area = i64::from(overlap.width().max(0)) * i64::from(overlap.height().max(0));
            (area, display, dock)
        })
        .filter(|(area, ..)| *area > 0)
        .max_by_key(|(area, ..)| *area)
        .map(|(_, display, dock)| display.actual_display_bounds(dock, config).width())
        .filter(|width| *width > 0)
}

/// Gives `windows`, arriving on `display` from another, their width there for
/// their [`WidthRatio`], at once: their height is the new display's layout's
/// to set, and a `ResizeMarker` would fight it with a height of its own. A
/// resize under way is dropped, its target being of the display they left.
/// `path` names what moved them, for the log.
pub(crate) fn convert_widths(world: &mut World, windows: &[Entity], display: Entity, path: &str) {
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
        let width = round_px(share * f64::from(display_width)).min(display_width);
        if entity.take::<ResizeMarker>().is_some() {
            entity.insert(DroppedResize);
        }
        let id = entity.get::<Window>().map(|window| window.id());
        if let Some(mut bounds) = entity.get_mut::<Bounds>()
            && width > 0
            && bounds.0.x != width
        {
            bounds.0.x = width;
        }
        info!(
            "width: window {id:?} share {share:.3} -> {width} px on display {display_id} ({path})"
        );
    }
}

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

use crate::commands::{Command, MoveFocus, schedule_cross_display_resize};
use crate::config::Config;
use crate::ecs::drag::ColumnInTransit;
use crate::ecs::layout::{
    Column, DisplayViewports, LayoutStrip, PARKED_STRIP_SLIVER, RemovableStrips,
    compensate_left_removal, resize_column_width,
};
use crate::ecs::params::{LayoutMotion, Windows};
use crate::ecs::workspace::{
    CrossDisplayWorkspaceMove, PreviousStripPosition, SnapActivation, VirtualMoveMarker,
    finish_cross_display_workspace_move,
};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, DroppedResize, FocusedMarker,
    RepositionMarker, ReshuffleAroundMarker, ResizeAnchor, ResizeMarker, Scrolling,
    SelectedVirtualMarker, SpawnCommandsExt, Unmanaged, WidthRatio,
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

struct PendingStrip {
    strip: LayoutStrip,
    display: Entity,
    focus: Option<Entity>,
    /// Set if a later `LayoutOp::View` in the same batch activates this strip.
    activate: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivationTarget {
    Existing(Entity),
    Pending(u32),
}

struct PendingActivation {
    space: WorkspaceId,
    target: ActivationTarget,
    display: Entity,
    snap: bool,
}

struct LayoutBatch {
    floated: HashSet<Entity>,
    /// Floating windows tiled earlier in this batch so later ops see them as tiled.
    tiled: HashSet<Entity>,
    /// Deferred floating→tiled transitions flushed after newly created strips
    /// are spawned so `window_managed_trigger` finds the placed strip.
    /// Value is `keep_width_share`.
    placed_floats: HashMap<Entity, bool>,
    /// Same-display width syncs queued after `placed_floats` / `set_width_share`.
    immediate_width_sync: Vec<(Entity, Entity)>,
    /// Deferred `WidthRatio` values written earlier in this batch so later ops
    /// read the updated share instead of stale component data.
    width_shares: HashMap<Entity, f64>,
    parked: HashSet<Entity>,
    /// Strips re-homed across displays earlier in this batch: maps the strip
    /// entity to its new parent display so later ops see it parked there.
    moved_rows: HashMap<Entity, Entity>,
    /// New workspaces created by `Place` or `View` in this batch, merged so
    /// multiple ops targeting the same `(space, virtual_index)` populate one strip.
    created_strips: HashMap<(WorkspaceId, u32), PendingStrip>,
    /// Single deferred workspace activation for this batch (at most one strip
    /// can receive `ActiveWorkspaceMarker` in a tick).
    pending_activation: Option<PendingActivation>,
    /// Space activated by a `View` or kept active by a `MoveWorkspace` earlier
    /// in this batch, overriding stale `ActiveWorkspaceMarker` queries.
    active_space: Option<WorkspaceId>,
    cross_display: HashMap<Entity, InitialColumnWidth>,
    /// Focus commands and marker changes are deferred. Keep the effective
    /// focus available to later ops and commit the last handoff once.
    focused: Option<Entity>,
    focus_change: Option<FocusChange>,
    ensure_visible: Option<Entity>,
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

    fn width_ratio(&self, entity: Entity, windows: &Windows) -> Option<f64> {
        self.width_shares
            .get(&entity)
            .copied()
            .or_else(|| windows.width_ratio(entity))
    }

    fn record_width_share(&mut self, entity: Entity, share: f64) {
        self.width_shares.insert(entity, share);
        if let Some(keep) = self.placed_floats.get_mut(&entity) {
            *keep = true;
        }
        if let Some(initial) = self.cross_display.get_mut(&entity) {
            initial.ratio = Some(share);
        }
    }

    fn clear_pending_activation(&mut self) {
        if let Some(activation) = self.pending_activation.take()
            && let ActivationTarget::Pending(index) = activation.target
            && let Some(pending) = self.created_strips.get_mut(&(activation.space, index))
        {
            pending.activate = None;
        }
    }

    fn is_existing_activated(&self, entity: Entity) -> bool {
        self.pending_activation
            .as_ref()
            .is_some_and(|activation| activation.target == ActivationTarget::Existing(entity))
    }

    fn replaces_space_activation(&self, space: WorkspaceId) -> bool {
        self.pending_activation
            .as_ref()
            .is_some_and(|activation| activation.space == space)
    }

    fn finish(
        self,
        original_focus: Option<Entity>,
        workspaces: &RemovableStrips,
        displays: &LayoutDisplays,
        config: &Config,
        commands: &mut Commands,
    ) {
        let mut created_columns: Vec<(Entity, Vec<Vec<Entity>>)> = Vec::new();
        for (_, pending) in self.created_strips {
            let Some((raw, viewport)) = displays
                .viewports
                .bounds_and_viewport(pending.display, config)
            else {
                continue;
            };
            let columns = pending
                .strip
                .columns()
                .map(|column| column.window_iter().collect())
                .collect();
            created_columns.push((pending.display, columns));
            if let Some(snap) = pending.activate {
                let mut spawned =
                    commands.spawn_layout_strip(pending.strip, viewport.min, pending.display, true);
                if snap {
                    spawned.insert(SnapActivation);
                }
            } else {
                commands.spawn_parked_strip(
                    pending.strip,
                    raw.max - PARKED_STRIP_SLIVER,
                    pending.display,
                    PreviousStripPosition {
                        origin: viewport.min,
                        focus: pending.focus,
                    },
                );
            }
        }

        if let Some(activation) = self.pending_activation {
            if let ActivationTarget::Existing(entity) = activation.target
                && let Ok(mut row) = commands.get_entity(entity)
            {
                row.try_insert(ActiveWorkspaceMarker);
                if activation.snap {
                    row.try_insert(SnapActivation);
                }
            }
            if !displays.active_displays.contains(activation.display)
                && let Ok(mut display_cmd) = commands.get_entity(activation.display)
            {
                display_cmd.try_insert(ActiveDisplayMarker);
            }
        }

        for (entity, keep_width_share) in self.placed_floats {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PlacedInStrip { keep_width_share });
                entity_commands.try_remove::<Unmanaged>();
            }
        }

        for (entity, display_entity) in self.immediate_width_sync {
            commands.queue(move |world: &mut World| {
                convert_widths(world, &[entity], display_entity, "place");
            });
        }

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
        Self::finish_cross_display(
            &self.cross_display,
            &self.moved_rows,
            workspaces,
            &created_columns,
            commands,
        );
    }

    fn finish_cross_display(
        cross_display: &HashMap<Entity, InitialColumnWidth>,
        moved_rows: &HashMap<Entity, Entity>,
        workspaces: &RemovableStrips,
        created_columns: &[(Entity, Vec<Vec<Entity>>)],
        commands: &mut Commands,
    ) {
        if cross_display.is_empty() {
            return;
        }
        let finish_column =
            |display: Entity, column_members: &[Entity], commands: &mut Commands| {
                let mut members = Vec::new();
                let mut ratio = None::<f64>;
                for &window in column_members {
                    if let Some(initial) = cross_display.get(&window)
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
            };
        for item in workspaces.iter() {
            let Some(display) = moved_rows
                .get(&item.entity)
                .copied()
                .or_else(|| item.child_of.map(ChildOf::parent))
            else {
                continue;
            };
            for column in item.strip.columns() {
                let members: Vec<Entity> = column.window_iter().collect();
                finish_column(display, &members, commands);
            }
        }
        for (display, columns) in created_columns {
            for members in columns {
                finish_column(*display, members, commands);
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
        // Wait at least one full frame after arrival so deferred layout ops
        // (e.g. `ResizeMarker`, `VirtualMoveMarker`, workspace activation, or
        // cross-display transit) insert their motion markers before settling.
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

    let original_focus = windows.focused().map(|(_, entity)| entity);
    let mut batch = LayoutBatch {
        floated: HashSet::new(),
        tiled: HashSet::new(),
        placed_floats: HashMap::new(),
        immediate_width_sync: Vec::new(),
        width_shares: HashMap::new(),
        parked: HashSet::new(),
        moved_rows: HashMap::new(),
        created_strips: HashMap::new(),
        pending_activation: None,
        active_space: None,
        cross_display: HashMap::new(),
        focused: original_focus,
        focus_change: None,
        ensure_visible: None,
        notify_subscribers: false,
    };
    let mut replies = Vec::new();
    for (ops, reply) in batches {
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
    batch.finish(
        original_focus,
        &workspaces,
        &displays,
        &config,
        &mut commands,
    );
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
            batch.set_focus(Some(entity), true);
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
                windows,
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
                batch.tiled.remove(&entity);
                let was_placed_float = batch.placed_floats.remove(&entity).is_some();
                batch.immediate_width_sync.retain(|(e, _)| *e != entity);
                batch.cross_display.remove(&entity);
                batch.width_shares.remove(&entity);
                batch.created_strips.retain(|_, pending| {
                    pending.strip.remove(entity);
                    pending.strip.len() > 0 || pending.activate.is_some()
                });
                if was_placed_float {
                    // `entity` still has `Unmanaged::Floating` (its removal was
                    // deferred), so `On<Add<Unmanaged>>` won't fire to remove it
                    // from the strip `Place` inserted it into.
                    for mut item in workspaces.iter_mut() {
                        if item.strip.contains(entity) {
                            item.strip.remove(entity);
                            break;
                        }
                    }
                }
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
            let (strip_ref, strip_display) =
                if let Some(item) = workspaces.iter().find(|item| item.strip.contains(entity)) {
                    let display = batch
                        .moved_rows
                        .get(&item.entity)
                        .copied()
                        .or_else(|| item.child_of.map(ChildOf::parent));
                    (item.strip, display)
                } else if let Some(pending) = batch
                    .created_strips
                    .values()
                    .find(|pending| pending.strip.contains(entity))
                {
                    (&pending.strip, Some(pending.display))
                } else {
                    return Err("the window is in no strip".into());
                };
            let Some(viewport) =
                strip_display.and_then(|display| displays.viewports.viewport(display, config))
            else {
                return Err("the strip is on no display".into());
            };
            let width = round_px(ratio * f64::from(viewport.width()));
            resize_column_width(strip_ref, entity, width, ratio, windows, commands);
            let members = strip_ref.column_members(entity);
            if members.is_empty() {
                batch.record_width_share(entity, ratio);
            } else {
                for member in members {
                    batch.record_width_share(member, ratio);
                }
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
                let active = batch
                    .focused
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
            if let Some(share) = strip
                .column(index)
                .and_then(Column::top)
                .and_then(|master| batch.width_ratio(master, windows))
            {
                commands.set_width_share(entity, share);
                batch.record_width_share(entity, share);
            }
            if tabs != strip.is_tabbed_display(entity) {
                let active = batch
                    .focused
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

struct ViewSpaceInfo {
    display: Entity,
    next_number: u32,
    existing: Option<(Entity, bool)>,
}

fn inspect_view_space(
    target_space: WorkspaceId,
    index: u32,
    workspaces: &RemovableStrips,
    displays: &LayoutDisplays,
    batch: &LayoutBatch,
) -> Result<ViewSpaceInfo, String> {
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
    for (&(pending_space, pending_index), pending) in &batch.created_strips {
        if pending_space != target_space {
            continue;
        }
        any_on_space = true;
        next_number = next_number.max(pending_index + 1);
        display_entity = display_entity.or(Some(pending.display));
    }
    if !any_on_space {
        return Err(format!("no such space {target_space}"));
    }
    if fullscreen {
        return Err(format!("space {target_space} is fullscreen"));
    }
    let display = display_entity
        .ok_or_else(|| format!("space {target_space} has no workspace on a display"))?;
    Ok(ViewSpaceInfo {
        display,
        next_number,
        existing,
    })
}

fn apply_view(
    (space, workspace, snap): (Option<WorkspaceId>, u32, bool),
    workspaces: &RemovableStrips,
    displays: &LayoutDisplays,
    config: &Config,
    batch: &mut LayoutBatch,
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
    let info = inspect_view_space(target_space, index, workspaces, displays, batch)?;
    let (display, _) = displays
        .viewports
        .get(info.display)
        .map_err(|_| "target display is gone")?;
    if !displays
        .window_manager
        .active_display_space(display.id())
        .is_ok_and(|active| active == target_space)
    {
        return Err(format!("native Space {target_space} is not shown"));
    }
    let has_pending = batch.created_strips.contains_key(&(target_space, index));
    if config.renumber_workspaces()
        && info.existing.is_none()
        && !has_pending
        && index > info.next_number
    {
        return Err(format!(
            "space {target_space} has no workspace {}",
            index + 1
        ));
    }
    if let Some((entity, originally_shown)) = info.existing {
        let already_shown = batch.is_existing_activated(entity)
            || (originally_shown && !batch.replaces_space_activation(target_space));
        if already_shown {
            return Ok(());
        }
        batch.clear_pending_activation();
        let already_active_in_world = workspaces
            .get(entity)
            .is_ok_and(|item| item.active && !batch.moved_rows.contains_key(&entity))
            && displays.active_displays.contains(info.display);
        if !already_active_in_world {
            batch.pending_activation = Some(PendingActivation {
                space: target_space,
                target: ActivationTarget::Existing(entity),
                display: info.display,
                snap,
            });
        }
    } else {
        if batch
            .created_strips
            .get(&(target_space, index))
            .is_some_and(|pending| pending.activate.is_some())
        {
            return Ok(());
        }
        batch.clear_pending_activation();
        let pending = batch
            .created_strips
            .entry((target_space, index))
            .or_insert_with(|| PendingStrip {
                strip: LayoutStrip::new(target_space, index),
                display: info.display,
                focus: None,
                activate: None,
            });
        pending.activate = Some(snap);
        batch.pending_activation = Some(PendingActivation {
            space: target_space,
            target: ActivationTarget::Pending(index),
            display: info.display,
            snap,
        });
    }
    batch.active_space = Some(target_space);
    Ok(())
}

fn renumber_strip_space(
    workspaces: &mut RemovableStrips,
    batch: &mut LayoutBatch,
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
    let mut pending_updates = Vec::new();
    for &(old, new) in changes {
        if let Some(mut pending) = batch.created_strips.remove(&(space, old)) {
            pending.strip.virtual_index = new;
            pending_updates.push((old, new, pending));
        }
    }
    for (old, new, pending) in pending_updates {
        if let Some(activation) = &mut batch.pending_activation
            && activation.space == space
            && activation.target == ActivationTarget::Pending(old)
        {
            activation.target = ActivationTarget::Pending(new);
        }
        batch.created_strips.insert((space, new), pending);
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

enum MovingWorkspace {
    Existing {
        entity: Entity,
        from_display: Option<Entity>,
        was_active: bool,
        was_shown: bool,
        fullscreen: bool,
    },
    Pending {
        from_display: Entity,
    },
}

struct MoveWorkspaceInfo {
    source_numbers: Vec<u32>,
    target_numbers: Vec<u32>,
    moving: Option<MovingWorkspace>,
    to_display: Option<Entity>,
    to_fullscreen: bool,
}

fn inspect_move_workspace(
    space: WorkspaceId,
    from: u32,
    to_space: WorkspaceId,
    workspaces: &RemovableStrips,
    batch: &LayoutBatch,
) -> MoveWorkspaceInfo {
    let row_display = |entity: Entity, child_of: Option<&ChildOf>| {
        batch
            .moved_rows
            .get(&entity)
            .copied()
            .or_else(|| child_of.map(ChildOf::parent))
    };
    let mut info = MoveWorkspaceInfo {
        source_numbers: Vec::new(),
        target_numbers: Vec::new(),
        moving: None,
        to_display: None,
        to_fullscreen: false,
    };
    for item in workspaces.iter() {
        let item_space = item.strip.id();
        let moved_in_batch = batch.moved_rows.contains_key(&item.entity);
        if item_space == space {
            info.source_numbers.push(item.strip.virtual_index);
            if item.strip.virtual_index == from {
                info.moving = Some(MovingWorkspace::Existing {
                    entity: item.entity,
                    from_display: row_display(item.entity, item.child_of),
                    was_active: item.active && !moved_in_batch,
                    was_shown: !item.has_previous_position && !moved_in_batch,
                    fullscreen: item.strip.is_fullscreen(),
                });
            }
        }
        if item_space == to_space {
            info.target_numbers.push(item.strip.virtual_index);
            info.to_fullscreen |= item.strip.is_fullscreen();
            info.to_display = info
                .to_display
                .or_else(|| row_display(item.entity, item.child_of));
        }
    }
    for (&(pending_space, pending_index), pending) in &batch.created_strips {
        if pending_space == space {
            info.source_numbers.push(pending_index);
            if pending_index == from && info.moving.is_none() {
                info.moving = Some(MovingWorkspace::Pending {
                    from_display: pending.display,
                });
            }
        }
        if pending_space == to_space {
            info.target_numbers.push(pending_index);
            info.to_display = info.to_display.or(Some(pending.display));
        }
    }
    info
}

fn move_pending_workspace(
    (space, from): (WorkspaceId, u32),
    (to_space, to_number): (WorkspaceId, u32),
    (from_display, to_display): (Entity, Entity),
    windows: &Windows,
    batch: &mut LayoutBatch,
) {
    if batch
        .pending_activation
        .as_ref()
        .is_some_and(|a| a.space == space && a.target == ActivationTarget::Pending(from))
    {
        batch.clear_pending_activation();
    }
    if let Some(mut pending) = batch.created_strips.remove(&(space, from)) {
        pending.strip.set_id(to_space);
        pending.strip.virtual_index = to_number;
        pending.display = to_display;
        pending.activate = None;
        for window in pending.strip.all_windows() {
            let ratio = batch.width_ratio(window, windows);
            batch
                .cross_display
                .entry(window)
                .or_insert(InitialColumnWidth {
                    display: from_display,
                    ratio,
                });
        }
        batch.created_strips.insert((to_space, to_number), pending);
    }
}

fn apply_move_workspace(
    (space, workspace): (WorkspaceId, u32),
    (to_space, to_workspace): (WorkspaceId, u32),
    windows: &Windows,
    workspaces: &mut RemovableStrips,
    displays: &LayoutDisplays,
    batch: &mut LayoutBatch,
    commands: &mut Commands,
) -> Result<(), String> {
    let (Some(from), Some(to)) = (workspace.checked_sub(1), to_workspace.checked_sub(1)) else {
        return Err("workspaces are numbered from 1".into());
    };

    let info = inspect_move_workspace(space, from, to_space, workspaces, batch);
    let Some(moving) = info.moving else {
        return Err(format!("workspace {workspace} of space {space} is gone"));
    };
    let (from_display, moving_fullscreen) = match moving {
        MovingWorkspace::Existing {
            from_display,
            fullscreen,
            ..
        } => (from_display, fullscreen),
        MovingWorkspace::Pending { from_display } => (Some(from_display), false),
    };
    if moving_fullscreen || info.to_fullscreen {
        return Err("cannot move a fullscreen workspace".into());
    }
    let (Some(from_display), Some(to_display)) = (from_display, info.to_display) else {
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

    let target_slice = (to_space != space).then_some(info.target_numbers.as_slice());
    let Some(plan) = workspace_move(&info.source_numbers, from, target_slice, to) else {
        return Err(format!(
            "cannot move workspace {workspace} of space {space} to {to_workspace}"
        ));
    };

    if target_slice.is_none() {
        renumber_strip_space(workspaces, batch, space, &plan.source);
        batch.notify_subscribers = true;
        return Ok(());
    }

    renumber_strip_space(workspaces, batch, to_space, &plan.target);
    match moving {
        MovingWorkspace::Existing {
            entity: moved_entity,
            was_active,
            was_shown,
            ..
        } => {
            if batch.is_existing_activated(moved_entity) {
                batch.clear_pending_activation();
            }
            let neighbour = was_shown
                .then(|| pick_neighbour_strip(workspaces, space, moved_entity, from))
                .flatten();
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
        }
        MovingWorkspace::Pending { from_display } => {
            move_pending_workspace(
                (space, from),
                (to_space, plan.moved),
                (from_display, to_display),
                windows,
                batch,
            );
        }
    }
    batch.notify_subscribers = true;
    Ok(())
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

enum PlaceTargetKind {
    Existing {
        entity: Entity,
        len: usize,
        active: bool,
        park_target: bool,
    },
    Pending {
        len: usize,
        active: bool,
    },
    CreateNew,
}

struct PlaceTarget {
    display: Entity,
    kind: PlaceTargetKind,
}

impl PlaceTarget {
    fn len(&self) -> usize {
        match self.kind {
            PlaceTargetKind::Existing { len, .. } | PlaceTargetKind::Pending { len, .. } => len,
            PlaceTargetKind::CreateNew => 0,
        }
    }

    fn is_active(&self) -> bool {
        matches!(
            self.kind,
            PlaceTargetKind::Existing { active: true, .. }
                | PlaceTargetKind::Pending { active: true, .. }
        )
    }
}

enum SourceLocation {
    Existing {
        entity: Entity,
        space: WorkspaceId,
        number: u32,
        display: Entity,
        from: usize,
        is_stack: bool,
        removed_left: bool,
        column_width: Option<i32>,
        moved_focus: Option<Entity>,
        neighbour: Option<Entity>,
    },
    Pending {
        key: (WorkspaceId, u32),
        display: Entity,
        from: usize,
        is_stack: bool,
    },
}

impl SourceLocation {
    fn display(&self) -> Entity {
        match *self {
            Self::Existing { display, .. } | Self::Pending { display, .. } => display,
        }
    }

    fn display_and_space(&self) -> (Entity, WorkspaceId) {
        match *self {
            Self::Existing { display, space, .. }
            | Self::Pending {
                display,
                key: (space, _),
                ..
            } => (display, space),
        }
    }

    fn is_stack(&self) -> bool {
        match *self {
            Self::Existing { is_stack, .. } | Self::Pending { is_stack, .. } => is_stack,
        }
    }
}

fn effective_row_display(
    entity: Entity,
    child_of: Option<&ChildOf>,
    batch: &LayoutBatch,
) -> Option<Entity> {
    batch
        .moved_rows
        .get(&entity)
        .copied()
        .or_else(|| child_of.map(ChildOf::parent))
}

fn resolve_place_target(
    workspaces: &RemovableStrips,
    batch: &LayoutBatch,
    displays: &LayoutDisplays,
    space: WorkspaceId,
    target_index: u32,
    config: &Config,
) -> Result<PlaceTarget, String> {
    let mut next_number = 0;
    let mut display = None;
    let mut fullscreen = false;
    let mut existing = None;

    for item in workspaces.iter() {
        if item.strip.id() != space {
            continue;
        }
        next_number = next_number.max(item.strip.virtual_index + 1);
        fullscreen |= item.strip.is_fullscreen();
        display = display.or_else(|| effective_row_display(item.entity, item.child_of, batch));
        if item.strip.virtual_index == target_index {
            let moved = batch.moved_rows.contains_key(&item.entity);
            let active = (item.active && !moved && !batch.replaces_space_activation(space))
                || batch.is_existing_activated(item.entity);
            let park_target = !item.active
                && !active
                && !item.has_previous_position
                && !moved
                && !displays.selected.contains(item.entity);
            existing = Some((item.entity, item.strip.len(), active, park_target));
        }
    }
    for (&(pending_space, pending_index), pending) in &batch.created_strips {
        if pending_space != space {
            continue;
        }
        next_number = next_number.max(pending_index + 1);
        display = display.or(Some(pending.display));
    }

    let Some(display) = display else {
        return Err(format!("there is no desktop {space}"));
    };
    if fullscreen {
        return Err("cannot place a column in or out of a fullscreen strip".into());
    }

    let kind = if let Some((entity, len, active, park_target)) = existing {
        PlaceTargetKind::Existing {
            entity,
            len,
            active,
            park_target,
        }
    } else if let Some(pending) = batch.created_strips.get(&(space, target_index)) {
        PlaceTargetKind::Pending {
            len: pending.strip.len(),
            active: pending.activate.is_some(),
        }
    } else {
        if config.renumber_workspaces() && target_index != next_number {
            return Err(format!(
                "workspace {} doesn't exist, and isn't the next one",
                target_index + 1
            ));
        }
        PlaceTargetKind::CreateNew
    };
    Ok(PlaceTarget { display, kind })
}

fn resolve_place_source(
    entity: Entity,
    floating: bool,
    workspaces: &RemovableStrips,
    batch: &LayoutBatch,
    windows: &Windows,
) -> Result<Option<SourceLocation>, String> {
    if floating {
        return Ok(None);
    }
    for item in workspaces.iter() {
        let Ok(from) = item.strip.index_of(entity) else {
            continue;
        };
        if item.strip.is_fullscreen() {
            return Err("cannot place a column in or out of a fullscreen strip".into());
        }
        let display = effective_row_display(item.entity, item.child_of, batch)
            .ok_or("source has no display")?;
        let column = item.strip.get(from).map_err(|_| "source column is gone")?;
        let is_stack = column.window_iter().count() > 1;
        let moved = batch.moved_rows.contains_key(&item.entity);
        let active = (item.active && !moved && !batch.replaces_space_activation(item.strip.id()))
            || batch.is_existing_activated(item.entity);
        let source_focus = batch.focused.filter(|_| active);
        let moved_focus =
            source_focus.filter(|focused| column.window_iter().any(|member| member == *focused));
        let neighbour = moved_focus.and_then(|focused| {
            item.strip
                .left_neighbour(focused)
                .or_else(|| item.strip.right_neighbour(focused))
        });
        let column_width = column.width(&|member| windows.moving_frame(member));
        let removed_left = !item.has_previous_position
            && !moved
            && source_focus.is_some_and(|focused| {
                item.strip
                    .index_of(focused)
                    .is_ok_and(|focused_index| from < focused_index)
            });
        return Ok(Some(SourceLocation::Existing {
            entity: item.entity,
            space: item.strip.id(),
            number: item.strip.virtual_index,
            display,
            from,
            is_stack,
            removed_left,
            column_width,
            moved_focus,
            neighbour,
        }));
    }
    for (&key, pending) in &batch.created_strips {
        let Ok(from) = pending.strip.index_of(entity) else {
            continue;
        };
        let is_stack = pending
            .strip
            .get(from)
            .is_ok_and(|col| col.window_iter().count() > 1);
        return Ok(Some(SourceLocation::Pending {
            key,
            display: pending.display,
            from,
            is_stack,
        }));
    }
    Err("window is not tiled".into())
}

fn resolve_place_onto(
    request: &PlaceRequest,
    target_index: u32,
    target_kind: &PlaceTargetKind,
    source_is_stack: bool,
    windows: &Windows,
    workspaces: &RemovableStrips,
    batch: &LayoutBatch,
) -> Result<Option<(Entity, Option<f64>)>, String> {
    let Some(onto) = request.onto else {
        return Ok(None);
    };
    let Some((_, onto_entity)) = windows.find(onto) else {
        return Err(format!("window {onto} is gone"));
    };
    if onto_entity == request.entity {
        return Ok(Some((onto_entity, None)));
    }
    if source_is_stack {
        return Err("a stack can't be stacked onto a column; take a window out of it first".into());
    }
    let inspect_strip = |strip: &LayoutStrip| -> Result<Option<f64>, String> {
        let col = strip
            .index_of(onto_entity)
            .map_err(|_| "that column isn't on that workspace".to_string())?;
        let column = strip
            .get(col)
            .map_err(|_| "that column isn't on that workspace".to_string())?;
        if matches!(column, Column::Fullscren(_)) {
            return Err("cannot place a column in or out of a fullscreen strip".into());
        }
        Ok(column
            .top()
            .and_then(|master| batch.width_ratio(master, windows)))
    };
    let share = match *target_kind {
        PlaceTargetKind::Existing {
            entity: target_entity,
            ..
        } => {
            let item = workspaces
                .get(target_entity)
                .map_err(|_| "that column isn't on that workspace")?;
            inspect_strip(item.strip)?
        }
        PlaceTargetKind::Pending { .. } => {
            let pending = batch
                .created_strips
                .get(&(request.space, target_index))
                .ok_or("that column isn't on that workspace")?;
            inspect_strip(&pending.strip)?
        }
        PlaceTargetKind::CreateNew => {
            return Err("that column isn't on that workspace".into());
        }
    };
    Ok(Some((onto_entity, share)))
}

#[allow(clippy::too_many_lines)]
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
    if env.batch.floated.contains(&request.entity) {
        return Err("window was floated in this batch".into());
    }
    let floating = unmanaged.is_some() && !env.batch.tiled.contains(&request.entity);

    let target = resolve_place_target(
        env.workspaces,
        env.batch,
        displays,
        request.space,
        target_index,
        env.config,
    )?;
    let source =
        resolve_place_source(request.entity, floating, env.workspaces, env.batch, windows)?;
    let source_is_stack = source.as_ref().is_some_and(SourceLocation::is_stack);
    let onto_target = resolve_place_onto(
        &request,
        target_index,
        &target.kind,
        source_is_stack,
        windows,
        env.workspaces,
        env.batch,
    )?;
    if let Some((onto_entity, _)) = onto_target
        && onto_entity == request.entity
    {
        return Ok(());
    }

    let source_space = source.as_ref().map(SourceLocation::display_and_space);
    validate_space_move(displays, source_space, (target.display, request.space))?;

    // Validate slot bounds before any mutation, and handle same-strip reorder directly.
    let slot = if onto_target.is_none() {
        match (&source, &target.kind) {
            (
                Some(SourceLocation::Existing {
                    entity: src_entity,
                    from,
                    moved_focus,
                    ..
                }),
                PlaceTargetKind::Existing {
                    entity: dst_entity,
                    len,
                    ..
                },
            ) if src_entity == dst_entity => {
                let slot = request.index.unwrap_or_else(|| len.saturating_sub(1));
                if slot >= *len {
                    return Err("column index is outside the destination".into());
                }
                if *from != slot {
                    let mut item = env
                        .workspaces
                        .get_mut(*src_entity)
                        .map_err(|_| "source workspace is gone")?;
                    item.strip.move_column(*from, slot);
                    if moved_focus.is_some() {
                        env.batch.ensure_visible = *moved_focus;
                    }
                    env.batch.notify_subscribers = true;
                }
                return Ok(());
            }
            (
                Some(SourceLocation::Pending { key, from, .. }),
                PlaceTargetKind::Pending { len, .. },
            ) if *key == (request.space, target_index) => {
                let slot = request.index.unwrap_or_else(|| len.saturating_sub(1));
                if slot >= *len {
                    return Err("column index is outside the destination".into());
                }
                if *from != slot
                    && let Some(pending) = env.batch.created_strips.get_mut(key)
                {
                    pending.strip.move_column(*from, slot);
                    env.batch.notify_subscribers = true;
                }
                return Ok(());
            }
            _ => {
                let target_len = target.len();
                let slot = request.index.unwrap_or(target_len);
                if slot > target_len {
                    return Err("invalid destination column slot".into());
                }
                slot
            }
        }
    } else {
        0
    };

    // Take the column out of its source strip and compensate any left removal.
    let (column, tabbed) = match &source {
        Some(SourceLocation::Existing {
            entity: src_entity,
            display: src_display,
            removed_left,
            column_width,
            ..
        }) => {
            let mut src_item = env
                .workspaces
                .get_mut(*src_entity)
                .map_err(|_| "source workspace is gone")?;
            let taken = src_item
                .strip
                .take_column(request.entity)
                .ok_or("source column is gone")?;
            if *removed_left
                && let Some(width) = column_width.filter(|width| *width > 0)
                && let Some(source_bounds) = displays.viewports.viewport(*src_display, env.config)
            {
                compensate_left_removal(
                    width,
                    &mut src_item.position,
                    src_item.reposition.as_deref_mut(),
                    src_item.scrolling.as_deref_mut(),
                    src_item.has_manual_offset,
                    source_bounds.min.x,
                    env.config,
                );
            }
            taken
        }
        Some(SourceLocation::Pending { key, .. }) => {
            let taken = env
                .batch
                .created_strips
                .get_mut(key)
                .and_then(|pending| pending.strip.take_column(request.entity))
                .ok_or("source column is gone")?;
            if env
                .batch
                .created_strips
                .get(key)
                .is_some_and(|pending| pending.strip.len() == 0 && pending.activate.is_none())
            {
                env.batch.created_strips.remove(key);
            }
            taken
        }
        None => {
            // Defensive cleanup if a floating window still sits in a strip.
            for mut item in env.workspaces.iter_mut() {
                if item.strip.contains(request.entity) {
                    item.strip.remove(request.entity);
                    break;
                }
            }
            (Column::Single(request.entity), None)
        }
    };
    let members: Vec<Entity> = column.window_iter().collect();

    // Insert into the destination strip (existing or buffered pending strip).
    let onto_share = onto_target.and_then(|(_, share)| share);
    if let Some((onto_entity, _)) = onto_target {
        match target.kind {
            PlaceTargetKind::Existing {
                entity: target_entity,
                ..
            } => {
                let mut item = env
                    .workspaces
                    .get_mut(target_entity)
                    .map_err(|_| "destination workspace is gone")?;
                let at = item
                    .strip
                    .index_of(onto_entity)
                    .map_err(|_| "that column isn't on that workspace")?;
                item.strip.insert_at(at + 1, request.entity);
                item.strip
                    .stack(request.entity)
                    .map_err(|_| "the layout refused the stack")?;
                item.position.set_changed();
            }
            PlaceTargetKind::Pending { .. } => {
                let pending = env
                    .batch
                    .created_strips
                    .get_mut(&(request.space, target_index))
                    .ok_or("destination workspace is gone")?;
                let at = pending
                    .strip
                    .index_of(onto_entity)
                    .map_err(|_| "that column isn't on that workspace")?;
                pending.strip.insert_at(at + 1, request.entity);
                pending
                    .strip
                    .stack(request.entity)
                    .map_err(|_| "the layout refused the stack")?;
            }
            PlaceTargetKind::CreateNew => unreachable!("onto validated against existing strip"),
        }
        if let Some(share) = onto_share {
            env.commands.set_width_share(request.entity, share);
            env.batch.record_width_share(request.entity, share);
        }
        env.commands.clear_full_width(request.entity);
        if target.is_active() {
            env.commands.reshuffle_around(request.entity);
        }
    } else {
        match target.kind {
            PlaceTargetKind::Existing {
                entity: target_entity,
                park_target,
                ..
            } => {
                let mut item = env
                    .workspaces
                    .get_mut(target_entity)
                    .map_err(|_| "destination workspace is gone")?;
                item.strip.insert_column(slot, column, tabbed);
                item.position.set_changed();
                if park_target
                    && env.batch.parked.insert(target_entity)
                    && let Ok((target_display_comp, _)) = displays.viewports.get(target.display)
                {
                    let previous = PreviousStripPosition {
                        origin: item.position.0,
                        focus: None,
                    };
                    item.position.0 = target_display_comp.bounds().max - PARKED_STRIP_SLIVER;
                    if let Ok(mut entity_commands) = env.commands.get_entity(target_entity) {
                        entity_commands
                            .try_insert(previous)
                            .try_remove::<(Scrolling, RepositionMarker)>();
                    }
                }
            }
            PlaceTargetKind::Pending { .. } | PlaceTargetKind::CreateNew => {
                let pending = env
                    .batch
                    .created_strips
                    .entry((request.space, target_index))
                    .or_insert_with(|| PendingStrip {
                        strip: LayoutStrip::new(request.space, target_index),
                        display: target.display,
                        focus: Some(request.entity),
                        activate: None,
                    });
                if pending.focus.is_none() {
                    pending.focus = Some(request.entity);
                }
                pending.strip.insert_column(slot, column, tabbed);
            }
        }
    }

    if floating {
        env.batch.tiled.insert(request.entity);
        env.batch
            .placed_floats
            .insert(request.entity, onto_target.is_some());
    } else if onto_target.is_some()
        && let Some(keep) = env.batch.placed_floats.get_mut(&request.entity)
    {
        *keep = true;
    }

    // Hand focus off when moving focus out of an active workspace.
    if let Some(SourceLocation::Existing {
        space: from_space,
        number: from_number,
        moved_focus: Some(_),
        neighbour,
        ..
    }) = &source
        && (*from_space != request.space || *from_number != target_index)
    {
        env.batch.ensure_visible = None;
        env.batch.set_focus(*neighbour, false);
    }

    // Cross-display width conversion and transit guard, plus same-display onto width sync.
    if floating {
        let float_crossing = windows.moving_frame(request.entity).is_none_or(|frame| {
            displays
                .viewports
                .get(target.display)
                .is_ok_and(|(d, _)| !d.bounds().contains(frame.center()))
        });
        if float_crossing {
            ColumnInTransit::spawn(vec![request.entity], env.commands);
        }
        if onto_share.is_some() {
            env.batch
                .immediate_width_sync
                .push((request.entity, target.display));
        }
    } else if let Some(src_display) = source.as_ref().map(SourceLocation::display) {
        if src_display != target.display {
            for &member in &members {
                let ratio = onto_share.or_else(|| env.batch.width_ratio(member, windows));
                env.batch
                    .cross_display
                    .entry(member)
                    .and_modify(|initial| {
                        if let Some(share) = onto_share {
                            initial.ratio = Some(share);
                        }
                    })
                    .or_insert(InitialColumnWidth {
                        display: src_display,
                        ratio,
                    });
            }
        } else if onto_share.is_some() {
            env.batch
                .immediate_width_sync
                .push((request.entity, target.display));
        }
    }

    env.batch.notify_subscribers = true;
    Ok(())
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

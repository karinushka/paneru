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
use objc2_core_graphics::CGDirectDisplayID;
use std::time::{Duration, Instant};
use tracing::debug;

use crate::commands::{Command, MoveFocus, schedule_cross_display_resize};
use crate::config::Config;
use crate::ecs::display::convert_widths;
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
    ActiveDisplayMarker, ActiveWorkspaceMarker, FocusedMarker, RepositionMarker,
    ReshuffleAroundMarker, ResizeAnchor, Scrolling, SelectedVirtualMarker, SpawnCommandsExt,
    Unmanaged,
};
use crate::events::{Event, Reply};
use crate::manager::{Origin, Size, WindowManager};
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

impl LayoutDisplays<'_, '_> {
    fn is_space_shown(&self, display_id: CGDirectDisplayID, space: WorkspaceId) -> bool {
        self.window_manager
            .active_display_space(display_id)
            .is_ok_and(|shown| shown == space)
    }
}

struct LayoutCtx<'a, 'ww, 'ws, 'rw, 'rs, 'dw, 'ds, 'cw, 'cs> {
    windows: &'a Windows<'ww, 'ws>,
    workspaces: &'a mut RemovableStrips<'rw, 'rs>,
    displays: &'a LayoutDisplays<'dw, 'ds>,
    config: &'a Config,
    batch: &'a mut LayoutBatch,
    commands: &'a mut Commands<'cw, 'cs>,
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

    fn row_display(&self, entity: Entity, child_of: Option<&ChildOf>) -> Option<Entity> {
        self.moved_rows
            .get(&entity)
            .copied()
            .or_else(|| child_of.map(ChildOf::parent))
    }

    fn is_row_active(&self, entity: Entity, space: WorkspaceId, item_active: bool) -> bool {
        (item_active
            && !self.moved_rows.contains_key(&entity)
            && !self.replaces_space_activation(space))
            || self.is_existing_activated(entity)
    }

    fn is_row_shown(&self, entity: Entity, item_active: bool, displays: &LayoutDisplays) -> bool {
        !self.moved_rows.contains_key(&entity)
            && (item_active || displays.selected.contains(entity))
    }

    fn finish(
        mut self,
        original_focus: Option<Entity>,
        workspaces: &RemovableStrips,
        displays: &LayoutDisplays,
        config: &Config,
        commands: &mut Commands,
    ) {
        let track_cross_display = !self.cross_display.is_empty();
        let mut created_columns: Vec<(Entity, Vec<Vec<Entity>>)> = Vec::new();
        for (_, pending) in std::mem::take(&mut self.created_strips) {
            let Some((raw, viewport)) = displays
                .viewports
                .bounds_and_viewport(pending.display, config)
            else {
                continue;
            };
            if track_cross_display {
                let columns = pending
                    .strip
                    .columns()
                    .map(|column| column.window_iter().collect())
                    .collect();
                created_columns.push((pending.display, columns));
            }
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

        if let Some(activation) = self.pending_activation.take() {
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

        for (&entity, &keep_width_share) in &self.placed_floats {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PlacedInStrip { keep_width_share });
                entity_commands.try_remove::<Unmanaged>();
            }
        }

        for &(entity, display_entity) in &self.immediate_width_sync {
            commands.queue(move |world: &mut World| {
                convert_widths(world, &[entity], display_entity, "place");
            });
        }

        if let Some(change) = self.focus_change.take() {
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
        if track_cross_display {
            self.finish_cross_display(workspaces, &created_columns, commands);
        }
    }

    fn finish_cross_display(
        &self,
        workspaces: &RemovableStrips,
        created_columns: &[(Entity, Vec<Vec<Entity>>)],
        commands: &mut Commands,
    ) {
        let finish_column = |display: Entity,
                             column_members: &mut dyn Iterator<Item = Entity>,
                             commands: &mut Commands| {
            let mut members = Vec::new();
            let mut ratio = None::<f64>;
            for window in column_members {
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
        };
        for item in workspaces.iter() {
            let Some(display) = self.row_display(item.entity, item.child_of) else {
                continue;
            };
            for column in item.strip.columns() {
                finish_column(display, &mut column.window_iter(), commands);
            }
        }
        for (display, columns) in created_columns {
            for members in columns {
                finish_column(*display, &mut members.iter().copied(), commands);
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
    {
        let mut ctx = LayoutCtx {
            windows: &windows,
            workspaces: &mut workspaces,
            displays: &displays,
            config: &config,
            batch: &mut batch,
            commands: &mut commands,
        };
        for (ops, reply) in batches {
            let mut outcomes = reply.as_ref().map(|_| Vec::with_capacity(ops.len()));
            for op in ops {
                let result = apply(&op, &mut ctx);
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

fn stack_onto_in_strip(
    strip: &mut LayoutStrip,
    entity: Entity,
    onto_entity: Entity,
    missing_target_err: &str,
) -> Result<usize, String> {
    let at = strip
        .index_of(onto_entity)
        .map_err(|_| missing_target_err.to_string())?;
    strip.insert_at(at + 1, entity);
    strip
        .stack(entity)
        .map_err(|_| "the layout refused the stack".to_string())?;
    Ok(at)
}

/// Applies one op, or explains why it could not be.
fn apply(
    op: &LayoutOp,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    // Resolve up front so every arm below can assume the window still exists.
    let entity = if let Some(window_id) = op.target() {
        let Some((_, entity)) = ctx.windows.find(window_id) else {
            return Err(format!("window {window_id} is gone"));
        };
        Some(entity)
    } else {
        None
    };

    match *op {
        LayoutOp::Focus(_) => {
            let entity = entity.expect("Focus names a window");
            ctx.batch.set_focus(Some(entity), true);
        }
        LayoutOp::Swap(_, other) => apply_swap(entity.expect("Swap names a window"), other, ctx)?,
        LayoutOp::MoveToWorkspace {
            workspace, follow, ..
        } => {
            let entity = entity.expect("MoveToWorkspace names a window");
            let Some(target_virtual_index) = workspace.checked_sub(1) else {
                return Err("workspaces are numbered from 1".into());
            };
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                entity_commands.try_insert(VirtualMoveMarker {
                    target_virtual_index,
                    move_focus: if follow {
                        MoveFocus::Follow
                    } else {
                        MoveFocus::Stay
                    },
                });
                ctx.batch.notify_subscribers = true;
            }
        }
        LayoutOp::Place {
            space,
            workspace,
            index,
            onto,
            ..
        } => apply_place(
            PlaceRequest {
                entity: entity.expect("Place names a window"),
                space,
                workspace,
                index,
                onto,
            },
            ctx,
        )?,
        LayoutOp::View {
            workspace,
            snap,
            space,
        } => apply_view((space, workspace, snap), ctx)?,
        LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        } => apply_move_workspace((space, workspace), (to_space, to_workspace), ctx)?,
        LayoutOp::SetFloating { floating, .. } => {
            apply_set_floating(entity.expect("SetFloating names a window"), floating, ctx);
        }
        LayoutOp::SetManaged { managed, .. } => {
            apply_set_floating(entity.expect("SetManaged names a window"), !managed, ctx);
        }
        LayoutOp::SetWidth { ratio, .. } => {
            apply_set_width(entity.expect("SetWidth names a window"), ratio, ctx)?;
        }
        LayoutOp::SetFrame { frame, .. } => {
            let entity = entity.expect("SetFrame names a window");
            // The layout engine owns a tiled window's geometry and will move
            // it back, so warn if the target isn't floated.
            if !ctx.batch.floated.contains(&entity)
                && ctx
                    .windows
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
            ctx.commands.reposition_entity(entity, origin);
            ctx.commands.resize_entity(entity, size);
            ctx.batch.notify_subscribers = true;
        }
        LayoutOp::Stack { onto, tabs, .. } => {
            apply_stack(entity.expect("Stack names a window"), onto, tabs, ctx)?;
        }
        LayoutOp::Unstack(_) => apply_unstack(entity.expect("Unstack names a window"), ctx)?,
    }
    Ok(())
}

fn apply_swap(
    entity: Entity,
    other: WinID,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    let Some((_, other_entity)) = ctx.windows.find(other) else {
        return Err(format!("window {other} is gone"));
    };
    if ctx.batch.floated.contains(&entity) || ctx.batch.floated.contains(&other_entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_entity, left, right)) = ctx.workspaces.iter().find_map(|item| {
        let left = item.strip.index_of(entity).ok()?;
        let right = item.strip.index_of(other_entity).ok()?;
        Some((item.entity, left, right))
    }) else {
        return Err("the two windows share no strip".into());
    };
    if left == right {
        return Ok(());
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("one of the windows is missing from its strip".into());
    };
    item.strip.swap(left, right);
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_set_floating(
    entity: Entity,
    floating: bool,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) {
    if floating {
        ctx.batch.floated.insert(entity);
        ctx.batch.tiled.remove(&entity);
        let was_placed_float = ctx.batch.placed_floats.remove(&entity).is_some();
        ctx.batch.immediate_width_sync.retain(|(e, _)| *e != entity);
        ctx.batch.cross_display.remove(&entity);
        ctx.batch.width_shares.remove(&entity);
        ctx.batch.created_strips.retain(|_, pending| {
            pending.strip.remove(entity);
            pending.strip.len() > 0 || pending.activate.is_some()
        });
        if was_placed_float {
            // `entity` still has `Unmanaged::Floating` (its removal was
            // deferred), so `On<Add<Unmanaged>>` won't fire to remove it
            // from the strip `Place` inserted it into.
            for mut item in ctx.workspaces.iter_mut() {
                if item.strip.contains(entity) {
                    item.strip.remove(entity);
                    break;
                }
            }
        }
    } else {
        ctx.batch.floated.remove(&entity);
    }
    set_floating(entity, floating, ctx.workspaces, ctx.commands);
    ctx.batch.notify_subscribers = true;
}

fn apply_set_width(
    entity: Entity,
    ratio: f64,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return Err("a width ratio must be positive".into());
    }
    if ctx.batch.floated.contains(&entity) {
        return Err("window was floated in this batch".into());
    }
    let (strip_ref, strip_display) = if let Some(item) = ctx
        .workspaces
        .iter()
        .find(|item| item.strip.contains(entity))
    {
        (
            item.strip,
            ctx.batch.row_display(item.entity, item.child_of),
        )
    } else if let Some(pending) = ctx
        .batch
        .created_strips
        .values()
        .find(|pending| pending.strip.contains(entity))
    {
        (&pending.strip, Some(pending.display))
    } else {
        return Err("the window is in no strip".into());
    };
    let Some(viewport) =
        strip_display.and_then(|display| ctx.displays.viewports.viewport(display, ctx.config))
    else {
        return Err("the strip is on no display".into());
    };
    let width = round_px(ratio * f64::from(viewport.width()));
    resize_column_width(strip_ref, entity, width, ratio, ctx.windows, ctx.commands);
    let members = strip_ref.column_members(entity);
    if members.is_empty() {
        ctx.batch.record_width_share(entity, ratio);
    } else {
        for member in members {
            ctx.batch.record_width_share(member, ratio);
        }
    }
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_stack(
    entity: Entity,
    onto: WinID,
    tabs: bool,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    let Some((_, onto_entity)) = ctx.windows.find(onto) else {
        return Err(format!("window {onto} is gone"));
    };
    if entity == onto_entity {
        return Err("cannot stack a window onto itself".into());
    }
    if ctx.batch.floated.contains(&entity) || ctx.batch.floated.contains(&onto_entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_entity, entity_index, onto_index, has_fullscreen, is_stack, is_tabbed)) =
        ctx.workspaces.iter().find_map(|item| {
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
        let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
            return Err("one of the windows is missing from its strip".into());
        };
        let active = ctx
            .batch
            .focused
            .filter(|&focused| item.strip.index_of(focused).ok() == Some(entity_index))
            .unwrap_or(onto_entity);
        if item.strip.toggle_tabbed_display(active).is_none() {
            return Err("the layout refused the stack".into());
        }
        ctx.commands.reshuffle_around(active);
        ctx.batch.notify_subscribers = true;
        return Ok(());
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("one of the windows is missing from its strip".into());
    };
    let strip = &mut item.strip;
    // `LayoutStrip::stack` joins a column onto its left neighbour, so first
    // bring the window, alone, to just right of `onto`'s column.
    strip.remove(entity);
    let index = stack_onto_in_strip(
        strip,
        entity,
        onto_entity,
        "the target window is missing from its strip",
    )?;
    if let Some(share) = strip
        .column(index)
        .and_then(Column::top)
        .and_then(|master| ctx.batch.width_ratio(master, ctx.windows))
    {
        ctx.commands.set_width_share(entity, share);
        ctx.batch.record_width_share(entity, share);
    }
    if tabs != strip.is_tabbed_display(entity) {
        let active = ctx
            .batch
            .focused
            .filter(|&focused| strip.index_of(focused).ok() == Some(index))
            .unwrap_or(onto_entity);
        strip.toggle_tabbed_display(active);
    }
    // As `window stack` does: a full-width window would keep its width
    // in a column it now shares.
    ctx.commands.clear_full_width(entity);
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_unstack(
    entity: Entity,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    if ctx.batch.floated.contains(&entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_entity, in_stack)) = ctx.workspaces.iter().find_map(|item| {
        let index = item.strip.index_of(entity).ok()?;
        let in_stack = matches!(item.strip.get(index), Ok(Column::Stack(_)));
        Some((item.entity, in_stack))
    }) else {
        return Err("the window is in no strip".into());
    };
    if !in_stack {
        return Err("the window is not in a stack".into());
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("the window is in no strip".into());
    };
    if item.strip.unstack(entity).is_err() {
        return Err("the window is not in a stack".into());
    }
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

struct ExistingRowInfo {
    entity: Entity,
    len: usize,
    active: bool,
    originally_shown: bool,
    park_target: bool,
}

struct SpaceInfo {
    any_on_space: bool,
    display: Option<Entity>,
    fullscreen: bool,
    next_number: u32,
    existing: Option<ExistingRowInfo>,
}

fn inspect_space(
    space: WorkspaceId,
    index: u32,
    workspaces: &RemovableStrips,
    displays: &LayoutDisplays,
    batch: &LayoutBatch,
) -> SpaceInfo {
    let mut display = None;
    let mut any_on_space = false;
    let mut fullscreen = false;
    let mut next_number = 0u32;
    let mut existing = None;

    for item in workspaces.iter() {
        if item.strip.id() != space {
            continue;
        }
        any_on_space = true;
        fullscreen |= item.strip.is_fullscreen();
        next_number = next_number.max(item.strip.virtual_index + 1);
        let is_shown = batch.is_row_shown(item.entity, item.active, displays);
        let item_display = batch.row_display(item.entity, item.child_of);
        if is_shown || display.is_none() {
            display = item_display.or(display);
        }
        if item.strip.virtual_index == index {
            let moved = batch.moved_rows.contains_key(&item.entity);
            let active = batch.is_row_active(item.entity, space, item.active);
            let park_target = !item.active
                && !active
                && !item.has_previous_position
                && !moved
                && !displays.selected.contains(item.entity);
            existing = Some(ExistingRowInfo {
                entity: item.entity,
                len: item.strip.len(),
                active,
                originally_shown: is_shown,
                park_target,
            });
        }
    }
    for (&(pending_space, pending_index), pending) in &batch.created_strips {
        if pending_space != space {
            continue;
        }
        any_on_space = true;
        next_number = next_number.max(pending_index + 1);
        display = display.or(Some(pending.display));
    }

    SpaceInfo {
        any_on_space,
        display,
        fullscreen,
        next_number,
        existing,
    }
}

fn apply_view(
    (space, workspace, snap): (Option<WorkspaceId>, u32, bool),
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    let Some(index) = workspace.checked_sub(1) else {
        return Err("workspaces are numbered from 1".into());
    };
    let target_space = match space {
        Some(space) => space,
        None => ctx
            .batch
            .active_space
            .or_else(|| {
                ctx.workspaces.iter().find_map(|item| {
                    let active = item.active && !ctx.batch.moved_rows.contains_key(&item.entity);
                    active.then(|| item.strip.id())
                })
            })
            .ok_or("no active workspace")?,
    };
    let info = inspect_space(target_space, index, ctx.workspaces, ctx.displays, ctx.batch);
    if !info.any_on_space {
        return Err(format!("no such space {target_space}"));
    }
    if info.fullscreen {
        return Err(format!("space {target_space} is fullscreen"));
    }
    let target_display = info
        .display
        .ok_or_else(|| format!("space {target_space} has no workspace on a display"))?;
    let (display, _) = ctx
        .displays
        .viewports
        .get(target_display)
        .map_err(|_| "target display is gone")?;
    if !ctx.displays.is_space_shown(display.id(), target_space) {
        return Err(format!("native Space {target_space} is not shown"));
    }
    let has_pending = ctx
        .batch
        .created_strips
        .contains_key(&(target_space, index));
    if ctx.config.renumber_workspaces()
        && info.existing.is_none()
        && !has_pending
        && index > info.next_number
    {
        return Err(format!(
            "space {target_space} has no workspace {}",
            index + 1
        ));
    }
    if let Some(row) = info.existing {
        let already_shown = ctx.batch.is_existing_activated(row.entity)
            || (row.originally_shown && !ctx.batch.replaces_space_activation(target_space));
        if already_shown {
            return Ok(());
        }
        ctx.batch.clear_pending_activation();
        let already_active_in_world = ctx
            .workspaces
            .get(row.entity)
            .is_ok_and(|item| item.active && !ctx.batch.moved_rows.contains_key(&row.entity))
            && ctx.displays.active_displays.contains(target_display);
        if !already_active_in_world {
            ctx.batch.pending_activation = Some(PendingActivation {
                space: target_space,
                target: ActivationTarget::Existing(row.entity),
                display: target_display,
                snap,
            });
        }
    } else {
        if ctx
            .batch
            .created_strips
            .get(&(target_space, index))
            .is_some_and(|pending| pending.activate.is_some())
        {
            return Ok(());
        }
        ctx.batch.clear_pending_activation();
        let pending = ctx
            .batch
            .created_strips
            .entry((target_space, index))
            .or_insert_with(|| PendingStrip {
                strip: LayoutStrip::new(target_space, index),
                display: target_display,
                focus: None,
                activate: None,
            });
        pending.activate = Some(snap);
        ctx.batch.pending_activation = Some(PendingActivation {
            space: target_space,
            target: ActivationTarget::Pending(index),
            display: target_display,
            snap,
        });
    }
    ctx.batch.active_space = Some(target_space);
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
                    from_display: batch.row_display(item.entity, item.child_of),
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
                .or_else(|| batch.row_display(item.entity, item.child_of));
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
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    let (Some(from), Some(to)) = (workspace.checked_sub(1), to_workspace.checked_sub(1)) else {
        return Err("workspaces are numbered from 1".into());
    };

    let info = inspect_move_workspace(space, from, to_space, ctx.workspaces, ctx.batch);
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
    let Some(from_display) = from_display else {
        return Err(format!("no display for space {space}"));
    };
    let Some(to_display) = info.to_display else {
        return Err(format!("no display for space {to_space}"));
    };
    if to_space == space && from == to {
        return Ok(());
    }
    if to_space != space {
        validate_space_move(
            ctx.displays,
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
        renumber_strip_space(ctx.workspaces, ctx.batch, space, &plan.source);
        ctx.batch.notify_subscribers = true;
        return Ok(());
    }

    renumber_strip_space(ctx.workspaces, ctx.batch, to_space, &plan.target);
    match moving {
        MovingWorkspace::Existing {
            entity: moved_entity,
            was_active,
            was_shown,
            ..
        } => {
            if ctx.batch.is_existing_activated(moved_entity) {
                ctx.batch.clear_pending_activation();
            }
            let neighbour = was_shown
                .then(|| pick_neighbour_strip(ctx.workspaces, space, moved_entity, from))
                .flatten();
            if let Ok(mut item) = ctx.workspaces.get_mut(moved_entity) {
                item.strip.set_id(to_space);
                item.strip.virtual_index = plan.moved;
            }
            ctx.batch.moved_rows.insert(moved_entity, to_display);
            if was_active {
                ctx.batch.active_space = Some(space);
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
            ctx.commands.queue(move |world: &mut World| {
                finish_cross_display_workspace_move(world, request);
            });
        }
        MovingWorkspace::Pending { from_display } => {
            move_pending_workspace(
                (space, from),
                (to_space, plan.moved),
                (from_display, to_display),
                ctx.windows,
                ctx.batch,
            );
        }
    }
    ctx.batch.notify_subscribers = true;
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
    let Some((source_display, source_space)) = source else {
        if !displays.is_space_shown(target_viewport.id(), target_space) {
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
    if !displays.is_space_shown(source_viewport.id(), source_space) {
        return Err("source native Space is not shown");
    }
    if cross_display && !displays.is_space_shown(target_viewport.id(), target_space) {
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
    index: u32,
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

fn resolve_place_target(
    ctx: &LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
    space: WorkspaceId,
    target_index: u32,
) -> Result<PlaceTarget, String> {
    let info = inspect_space(space, target_index, ctx.workspaces, ctx.displays, ctx.batch);
    let Some(display) = info.display else {
        return Err(format!("there is no desktop {space}"));
    };
    if info.fullscreen {
        return Err("cannot place a column in or out of a fullscreen strip".into());
    }

    let kind = if let Some(row) = info.existing {
        PlaceTargetKind::Existing {
            entity: row.entity,
            len: row.len,
            active: row.active,
            park_target: row.park_target,
        }
    } else if let Some(pending) = ctx.batch.created_strips.get(&(space, target_index)) {
        PlaceTargetKind::Pending {
            len: pending.strip.len(),
            active: pending.activate.is_some(),
        }
    } else {
        if ctx.config.renumber_workspaces() && target_index != info.next_number {
            return Err(format!(
                "workspace {} doesn't exist, and isn't the next one",
                target_index + 1
            ));
        }
        PlaceTargetKind::CreateNew
    };
    Ok(PlaceTarget {
        display,
        index: target_index,
        kind,
    })
}

fn resolve_place_source(
    entity: Entity,
    floating: bool,
    ctx: &LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<Option<SourceLocation>, String> {
    if floating {
        return Ok(None);
    }
    for item in ctx.workspaces.iter() {
        let Ok(from) = item.strip.index_of(entity) else {
            continue;
        };
        if item.strip.is_fullscreen() {
            return Err("cannot place a column in or out of a fullscreen strip".into());
        }
        let display = ctx
            .batch
            .row_display(item.entity, item.child_of)
            .ok_or("source has no display")?;
        let column = item.strip.get(from).map_err(|_| "source column is gone")?;
        let is_stack = column.window_iter().count() > 1;
        let moved = ctx.batch.moved_rows.contains_key(&item.entity);
        let active = ctx
            .batch
            .is_row_active(item.entity, item.strip.id(), item.active);
        let source_focus = ctx.batch.focused.filter(|_| active);
        let moved_focus =
            source_focus.filter(|focused| column.window_iter().any(|member| member == *focused));
        let neighbour = moved_focus.and_then(|focused| {
            item.strip
                .left_neighbour(focused)
                .or_else(|| item.strip.right_neighbour(focused))
        });
        let column_width = column.width(&|member| ctx.windows.moving_frame(member));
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
    for (&key, pending) in &ctx.batch.created_strips {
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
    target: &PlaceTarget,
    source_is_stack: bool,
    ctx: &LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<Option<(Entity, Option<f64>)>, String> {
    let Some(onto) = request.onto else {
        return Ok(None);
    };
    let Some((_, onto_entity)) = ctx.windows.find(onto) else {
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
            .and_then(|master| ctx.batch.width_ratio(master, ctx.windows)))
    };
    let share = match target.kind {
        PlaceTargetKind::Existing {
            entity: target_entity,
            ..
        } => {
            let item = ctx
                .workspaces
                .get(target_entity)
                .map_err(|_| "that column isn't on that workspace")?;
            inspect_strip(item.strip)?
        }
        PlaceTargetKind::Pending { .. } => {
            let pending = ctx
                .batch
                .created_strips
                .get(&(request.space, target.index))
                .ok_or("that column isn't on that workspace")?;
            inspect_strip(&pending.strip)?
        }
        PlaceTargetKind::CreateNew => {
            return Err("that column isn't on that workspace".into());
        }
    };
    Ok(Some((onto_entity, share)))
}

enum SameStripReorder {
    Existing {
        entity: Entity,
        moved_focus: Option<Entity>,
    },
    Pending((WorkspaceId, u32)),
}

fn try_same_strip_reorder(
    request: &PlaceRequest,
    source: Option<&SourceLocation>,
    target: &PlaceTarget,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<Option<()>, String> {
    let (reorder, from, len) = match (source, &target.kind) {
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
        ) if src_entity == dst_entity => (
            SameStripReorder::Existing {
                entity: *src_entity,
                moved_focus: *moved_focus,
            },
            *from,
            *len,
        ),
        (Some(SourceLocation::Pending { key, from, .. }), PlaceTargetKind::Pending { len, .. })
            if *key == (request.space, target.index) =>
        {
            (SameStripReorder::Pending(*key), *from, *len)
        }
        _ => return Ok(None),
    };
    let slot = request.index.unwrap_or_else(|| len.saturating_sub(1));
    if slot >= len {
        return Err("column index is outside the destination".into());
    }
    if from != slot {
        match reorder {
            SameStripReorder::Existing {
                entity,
                moved_focus,
            } => {
                let mut item = ctx
                    .workspaces
                    .get_mut(entity)
                    .map_err(|_| "source workspace is gone")?;
                item.strip.move_column(from, slot);
                if moved_focus.is_some() {
                    ctx.batch.ensure_visible = moved_focus;
                }
            }
            SameStripReorder::Pending(key) => {
                if let Some(pending) = ctx.batch.created_strips.get_mut(&key) {
                    pending.strip.move_column(from, slot);
                }
            }
        }
        ctx.batch.notify_subscribers = true;
    }
    Ok(Some(()))
}

fn take_place_source(
    entity: Entity,
    source: Option<&SourceLocation>,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(Column, Option<Entity>), String> {
    match source {
        Some(SourceLocation::Existing {
            entity: src_entity,
            display: src_display,
            removed_left,
            column_width,
            ..
        }) => {
            let mut src_item = ctx
                .workspaces
                .get_mut(*src_entity)
                .map_err(|_| "source workspace is gone")?;
            let taken = src_item
                .strip
                .take_column(entity)
                .ok_or("source column is gone")?;
            if *removed_left
                && let Some(width) = column_width.filter(|width| *width > 0)
                && let Some(source_bounds) =
                    ctx.displays.viewports.viewport(*src_display, ctx.config)
            {
                compensate_left_removal(
                    width,
                    &mut src_item.position,
                    src_item.reposition.as_deref_mut(),
                    src_item.scrolling.as_deref_mut(),
                    src_item.has_manual_offset,
                    source_bounds.min.x,
                    ctx.config,
                );
            }
            Ok(taken)
        }
        Some(SourceLocation::Pending { key, .. }) => {
            let taken = ctx
                .batch
                .created_strips
                .get_mut(key)
                .and_then(|pending| pending.strip.take_column(entity))
                .ok_or("source column is gone")?;
            if ctx
                .batch
                .created_strips
                .get(key)
                .is_some_and(|pending| pending.strip.len() == 0 && pending.activate.is_none())
            {
                ctx.batch.created_strips.remove(key);
            }
            Ok(taken)
        }
        None => {
            // Defensive cleanup if a floating window still sits in a strip.
            for mut item in ctx.workspaces.iter_mut() {
                if item.strip.contains(entity) {
                    item.strip.remove(entity);
                    break;
                }
            }
            Ok((Column::Single(entity), None))
        }
    }
}

fn insert_place_destination(
    request: &PlaceRequest,
    target: &PlaceTarget,
    onto_target: Option<(Entity, Option<f64>)>,
    slot: usize,
    (column, tabbed): (Column, Option<Entity>),
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    if let Some((onto_entity, onto_share)) = onto_target {
        match target.kind {
            PlaceTargetKind::Existing {
                entity: target_entity,
                ..
            } => {
                let mut item = ctx
                    .workspaces
                    .get_mut(target_entity)
                    .map_err(|_| "destination workspace is gone")?;
                stack_onto_in_strip(
                    &mut item.strip,
                    request.entity,
                    onto_entity,
                    "that column isn't on that workspace",
                )?;
                // Force `MovedStrips` to re-evaluate positions even when a moved
                // window lands at the same relative `LayoutPosition`.
                item.position.set_changed();
            }
            PlaceTargetKind::Pending { .. } => {
                let pending = ctx
                    .batch
                    .created_strips
                    .get_mut(&(request.space, target.index))
                    .ok_or("destination workspace is gone")?;
                stack_onto_in_strip(
                    &mut pending.strip,
                    request.entity,
                    onto_entity,
                    "that column isn't on that workspace",
                )?;
            }
            PlaceTargetKind::CreateNew => unreachable!("onto validated against existing strip"),
        }
        if let Some(share) = onto_share {
            ctx.commands.set_width_share(request.entity, share);
            ctx.batch.record_width_share(request.entity, share);
        }
        ctx.commands.clear_full_width(request.entity);
        if target.is_active() {
            ctx.commands.reshuffle_around(request.entity);
        }
        return Ok(());
    }

    match target.kind {
        PlaceTargetKind::Existing {
            entity: target_entity,
            park_target,
            ..
        } => {
            let mut item = ctx
                .workspaces
                .get_mut(target_entity)
                .map_err(|_| "destination workspace is gone")?;
            item.strip.insert_column(slot, column, tabbed);
            // Force `MovedStrips` to re-evaluate positions even when a moved
            // window lands at the same relative `LayoutPosition`.
            item.position.set_changed();
            if park_target
                && ctx.batch.parked.insert(target_entity)
                && let Ok((target_display_comp, _)) = ctx.displays.viewports.get(target.display)
            {
                let previous = PreviousStripPosition {
                    origin: item.position.0,
                    focus: None,
                };
                item.position.0 = target_display_comp.bounds().max - PARKED_STRIP_SLIVER;
                if let Ok(mut entity_commands) = ctx.commands.get_entity(target_entity) {
                    entity_commands
                        .try_insert(previous)
                        .try_remove::<(Scrolling, RepositionMarker)>();
                }
            }
        }
        PlaceTargetKind::Pending { .. } | PlaceTargetKind::CreateNew => {
            let pending = ctx
                .batch
                .created_strips
                .entry((request.space, target.index))
                .or_insert_with(|| PendingStrip {
                    strip: LayoutStrip::new(request.space, target.index),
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
    Ok(())
}

fn finish_place_side_effects(
    request: &PlaceRequest,
    target: &PlaceTarget,
    source: Option<&SourceLocation>,
    members: &[Entity],
    floating: bool,
    onto_target: Option<(Entity, Option<f64>)>,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) {
    let onto_share = onto_target.and_then(|(_, share)| share);
    if floating {
        ctx.batch.tiled.insert(request.entity);
        ctx.batch
            .placed_floats
            .insert(request.entity, onto_target.is_some());
    } else if onto_target.is_some()
        && let Some(keep) = ctx.batch.placed_floats.get_mut(&request.entity)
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
    }) = source
        && (*from_space != request.space || *from_number != target.index)
    {
        ctx.batch.ensure_visible = None;
        ctx.batch.set_focus(*neighbour, false);
    }

    // Cross-display width conversion and transit guard, plus same-display onto width sync.
    if floating {
        let float_crossing = ctx
            .windows
            .moving_frame(request.entity)
            .is_none_or(|frame| {
                ctx.displays
                    .viewports
                    .get(target.display)
                    .is_ok_and(|(d, _)| !d.bounds().contains(frame.center()))
            });
        if float_crossing {
            ColumnInTransit::spawn(vec![request.entity], ctx.commands);
        }
        if onto_share.is_some() {
            ctx.batch
                .immediate_width_sync
                .push((request.entity, target.display));
        }
    } else if let Some(src_display) = source.map(SourceLocation::display) {
        if src_display != target.display {
            for &member in members {
                let ratio = onto_share.or_else(|| ctx.batch.width_ratio(member, ctx.windows));
                ctx.batch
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
            ctx.batch
                .immediate_width_sync
                .push((request.entity, target.display));
        }
    }
}

fn apply_place(
    request: PlaceRequest,
    ctx: &mut LayoutCtx<'_, '_, '_, '_, '_, '_, '_, '_, '_>,
) -> Result<(), String> {
    let Some(target_index) = request.workspace.checked_sub(1) else {
        return Err("workspaces are numbered from 1".into());
    };
    let unmanaged = ctx
        .windows
        .get_managed(request.entity)
        .and_then(|(_, _, unmanaged)| unmanaged);
    match unmanaged {
        Some(Unmanaged::Minimized) => return Err("the window is minimized".into()),
        Some(Unmanaged::Hidden) => return Err("the window is hidden".into()),
        Some(Unmanaged::Floating) | None => {}
    }
    if ctx.batch.floated.contains(&request.entity) {
        return Err("window was floated in this batch".into());
    }
    let floating = unmanaged.is_some() && !ctx.batch.tiled.contains(&request.entity);

    let target = resolve_place_target(ctx, request.space, target_index)?;
    let source = resolve_place_source(request.entity, floating, ctx)?;
    let source_is_stack = source.as_ref().is_some_and(SourceLocation::is_stack);
    let onto_target = resolve_place_onto(&request, &target, source_is_stack, ctx)?;
    if let Some((onto_entity, _)) = onto_target
        && onto_entity == request.entity
    {
        return Ok(());
    }

    let source_space = source.as_ref().map(SourceLocation::display_and_space);
    validate_space_move(ctx.displays, source_space, (target.display, request.space))?;

    // Validate slot bounds before any mutation, and handle same-strip reorder directly.
    let slot = if onto_target.is_none() {
        if try_same_strip_reorder(&request, source.as_ref(), &target, ctx)?.is_some() {
            return Ok(());
        }
        let target_len = target.len();
        let slot = request.index.unwrap_or(target_len);
        if slot > target_len {
            return Err("invalid destination column slot".into());
        }
        slot
    } else {
        0
    };

    let taken = take_place_source(request.entity, source.as_ref(), ctx)?;
    let members: Vec<Entity> = taken.0.window_iter().collect();
    insert_place_destination(&request, &target, onto_target, slot, taken, ctx)?;
    finish_place_side_effects(
        &request,
        &target,
        source.as_ref(),
        &members,
        floating,
        onto_target,
        ctx,
    );

    ctx.batch.notify_subscribers = true;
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

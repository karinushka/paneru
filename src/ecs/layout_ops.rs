//! Replays a client or Lua handler's [`LayoutOp`]s against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

mod place;
mod workspace_ops;

use crate::types::windowset::LayoutOp;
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
    resize_column_width,
};
use crate::ecs::params::{LayoutMotion, Windows};
use crate::ecs::workspace::{
    PreviousStripPosition, SnapActivation, VirtualMoveMarker, clear_restore_focus_guards,
    spawn_restore_focus_guard,
};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, FocusedMarker, ReshuffleAroundMarker, ResizeAnchor,
    SelectedVirtualMarker, SpawnCommandsExt, Unmanaged,
};
use crate::events::{Event, Reply};
use crate::manager::{Origin, Size, WindowManager};
use crate::platform::{WinID, WorkspaceId};
use crate::types::wire::{OpOutcome, Response};
use crate::util::round_px;

use self::place::{PlaceRequest, apply_place};
use self::workspace_ops::{apply_move_workspace, apply_view};

#[derive(SystemParam)]
pub(crate) struct LayoutDisplays<'w, 's> {
    pub(super) viewports: DisplayViewports<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    pub(super) selected: Query<'w, 's, (), With<SelectedVirtualMarker>>,
    pub(super) active_displays: Query<'w, 's, (), With<ActiveDisplayMarker>>,
}

impl LayoutDisplays<'_, '_> {
    pub(super) fn is_space_shown(&self, display_id: CGDirectDisplayID, space: WorkspaceId) -> bool {
        self.window_manager
            .active_display_space(display_id)
            .is_ok_and(|shown| shown == space)
    }
}

pub(super) struct LayoutCtx<'a, 'ww, 'ws, 'rw, 'rs, 'dw, 'ds, 'cw, 'cs> {
    pub(super) windows: &'a Windows<'ww, 'ws>,
    pub(super) workspaces: &'a mut RemovableStrips<'rw, 'rs>,
    pub(super) displays: &'a LayoutDisplays<'dw, 'ds>,
    pub(super) config: &'a Config,
    pub(super) batch: &'a mut LayoutBatch,
    pub(super) commands: &'a mut Commands<'cw, 'cs>,
}

pub(super) struct PendingStrip {
    pub(super) strip: LayoutStrip,
    pub(super) display: Entity,
    pub(super) focus: Option<Entity>,
    /// Set if a later `LayoutOp::View` in the same batch activates this strip.
    pub(super) activate: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivationTarget {
    Existing(Entity),
    Pending(u32),
}

pub(super) struct PendingActivation {
    pub(super) space: WorkspaceId,
    pub(super) target: ActivationTarget,
    pub(super) display: Entity,
    pub(super) snap: bool,
}

pub(super) struct LayoutBatch {
    pub(super) floated: HashSet<Entity>,
    /// Floating windows tiled earlier in this batch so later ops see them as tiled.
    pub(super) tiled: HashSet<Entity>,
    /// Deferred floating→tiled transitions flushed after newly created strips
    /// are spawned so `window_managed_trigger` finds the placed strip.
    /// Value is `keep_width_share`.
    pub(super) placed_floats: HashMap<Entity, bool>,
    /// Same-display width syncs queued after `placed_floats` / `set_width_share`.
    pub(super) immediate_width_sync: Vec<(Entity, Entity)>,
    /// Deferred `WidthRatio` values written earlier in this batch so later ops
    /// read the updated share instead of stale component data.
    width_shares: HashMap<Entity, f64>,
    pub(super) parked: HashSet<Entity>,
    /// Strips re-homed across displays earlier in this batch: maps the strip
    /// entity to its new parent display so later ops see it parked there.
    pub(super) moved_rows: HashMap<Entity, Entity>,
    /// New workspaces created by `Place` or `View` in this batch, merged so
    /// multiple ops targeting the same `(space, virtual_index)` populate one strip.
    pub(super) created_strips: HashMap<(WorkspaceId, u32), PendingStrip>,
    /// Single deferred workspace activation for this batch (at most one strip
    /// can receive `ActiveWorkspaceMarker` in a tick).
    pub(super) pending_activation: Option<PendingActivation>,
    /// Space activated by a `View` or kept active by a `MoveWorkspace` earlier
    /// in this batch, overriding stale `ActiveWorkspaceMarker` queries.
    pub(super) active_space: Option<WorkspaceId>,
    pub(super) cross_display: HashMap<Entity, InitialColumnWidth>,
    /// Focus commands and marker changes are deferred. Keep the effective
    /// focus available to later ops and commit the last handoff once.
    pub(super) focused: Option<Entity>,
    focus_change: Option<FocusChange>,
    pub(super) ensure_visible: Option<Entity>,
    pub(super) notify_subscribers: bool,
}

struct FocusChange {
    window: Option<Entity>,
    raise: bool,
    /// The strip stays where it is, however little of the window shows.
    in_place: bool,
}

pub(super) struct InitialColumnWidth {
    pub(super) display: Entity,
    pub(super) ratio: Option<f64>,
}

impl LayoutBatch {
    pub(super) fn set_focus(&mut self, window: Option<Entity>, raise: bool) {
        self.focused = window;
        self.focus_change = Some(FocusChange {
            window,
            raise,
            in_place: false,
        });
    }

    fn set_focus_in_place(&mut self, window: Entity) {
        self.focused = Some(window);
        self.focus_change = Some(FocusChange {
            window: Some(window),
            raise: true,
            in_place: true,
        });
        // An earlier op's wish to have the window exposed, which this overrides.
        self.ensure_visible = None;
    }

    pub(super) fn width_ratio(&self, entity: Entity, windows: &Windows) -> Option<f64> {
        self.width_shares
            .get(&entity)
            .copied()
            .or_else(|| windows.width_ratio(entity))
    }

    pub(super) fn record_width_share(&mut self, entity: Entity, share: f64) {
        self.width_shares.insert(entity, share);
        if let Some(keep) = self.placed_floats.get_mut(&entity) {
            *keep = true;
        }
        if let Some(initial) = self.cross_display.get_mut(&entity) {
            initial.ratio = Some(share);
        }
    }

    pub(super) fn clear_pending_activation(&mut self) {
        if let Some(activation) = self.pending_activation.take()
            && let ActivationTarget::Pending(index) = activation.target
            && let Some(pending) = self.created_strips.get_mut(&(activation.space, index))
        {
            pending.activate = None;
        }
    }

    pub(super) fn is_existing_activated(&self, entity: Entity) -> bool {
        self.pending_activation
            .as_ref()
            .is_some_and(|activation| activation.target == ActivationTarget::Existing(entity))
    }

    pub(super) fn replaces_space_activation(&self, space: WorkspaceId) -> bool {
        self.pending_activation
            .as_ref()
            .is_some_and(|activation| activation.space == space)
    }

    pub(super) fn row_display(&self, entity: Entity, child_of: Option<&ChildOf>) -> Option<Entity> {
        self.moved_rows
            .get(&entity)
            .copied()
            .or_else(|| child_of.map(ChildOf::parent))
    }

    pub(super) fn is_row_active(
        &self,
        entity: Entity,
        space: WorkspaceId,
        item_active: bool,
    ) -> bool {
        (item_active
            && !self.moved_rows.contains_key(&entity)
            && !self.replaces_space_activation(space))
            || self.is_existing_activated(entity)
    }

    pub(super) fn is_row_shown(
        &self,
        entity: Entity,
        item_active: bool,
        displays: &LayoutDisplays,
    ) -> bool {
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
            // A guard left by an earlier focus would keep a later focus from
            // exposing its window, even if focus was cleared in between.
            clear_restore_focus_guards(commands);
            if let Some(window) = change.window {
                if change.in_place {
                    spawn_restore_focus_guard(window, commands);
                }
                commands.focus_entity(window, change.raise);
                // Re-focusing an already-focused window will not re-fire
                // `Added<FocusedMarker>`, so explicitly reshuffle to pull it
                // back into view if the strip was panned away.
                if change.raise
                    && !change.in_place
                    && Some(window) == original_focus
                    && self.ensure_visible != Some(window)
                    && !self.floated.contains(&window)
                {
                    commands.reshuffle_around(window);
                }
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

pub(super) fn stack_onto_in_strip(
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

pub(super) fn reject_minimized_or_hidden<'a>(
    windows: &'a Windows,
    entity: Entity,
) -> Result<Option<&'a Unmanaged>, String> {
    let unmanaged = windows
        .get_managed(entity)
        .and_then(|(_, _, unmanaged)| unmanaged);
    match unmanaged {
        Some(Unmanaged::Minimized) => Err("the window is minimized".into()),
        Some(Unmanaged::Hidden) => Err("the window is hidden".into()),
        Some(Unmanaged::Floating) | None => Ok(unmanaged),
    }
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
            reject_minimized_or_hidden(ctx.windows, entity)?;
            ctx.batch.set_focus(Some(entity), true);
        }
        LayoutOp::FocusInPlace(_) => {
            let entity = entity.expect("FocusInPlace names a window");
            reject_minimized_or_hidden(ctx.windows, entity)?;
            ctx.batch.set_focus_in_place(entity);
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
        if entity == other_entity {
            return Ok(());
        }
        // Validate stack-swap preconditions on `&LayoutStrip` before mutating
        // so a no-op (tabbed display, same native-tab group, or non-stack)
        // never triggers a spurious `Changed<LayoutStrip>`.
        let stack_positions = ctx.workspaces.get(strip_entity).ok().and_then(|item| {
            if item.strip.is_tabbed_display(entity) {
                return None;
            }
            let Column::Stack(stack) = item.strip.column(left)? else {
                return None;
            };
            let pos_a = stack.iter().position(|entry| entry.contains(entity))?;
            let pos_b = stack
                .iter()
                .position(|entry| entry.contains(other_entity))?;
            (pos_a != pos_b).then_some((pos_a, pos_b))
        });
        let Some((pos_a, pos_b)) = stack_positions else {
            return Ok(());
        };
        let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
            return Err("one of the windows is missing from its strip".into());
        };
        if let Some(Column::Stack(stack)) = item.strip.get_column_mut(left) {
            stack.swap(pos_a, pos_b);
            ctx.commands.reshuffle_around(entity);
            ctx.batch.notify_subscribers = true;
        }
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

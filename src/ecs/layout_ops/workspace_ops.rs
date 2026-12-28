//! `LayoutOp::View`, `LayoutOp::MoveWorkspace`, and shared space inspection.

use bevy::ecs::entity::Entity;
use bevy::ecs::world::World;

use crate::ecs::layout::{LayoutStrip, RemovableStrips};
use crate::ecs::params::Windows;
use crate::ecs::workspace::{CrossDisplayWorkspaceMove, finish_cross_display_workspace_move};
use crate::platform::WorkspaceId;
use crate::types::windowset::workspace_move;

use super::{
    ActivationTarget, InitialColumnWidth, LayoutBatch, LayoutCtx, LayoutDisplays,
    PendingActivation, PendingStrip,
};

pub(super) struct ExistingRowInfo {
    pub(super) entity: Entity,
    pub(super) len: usize,
    pub(super) active: bool,
    pub(super) originally_shown: bool,
    pub(super) park_target: bool,
}

pub(super) struct SpaceInfo {
    pub(super) any_on_space: bool,
    pub(super) display: Option<Entity>,
    pub(super) fullscreen: bool,
    pub(super) next_number: u32,
    pub(super) existing: Option<ExistingRowInfo>,
}

pub(super) fn inspect_space(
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

pub(super) fn apply_view(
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

pub(super) fn apply_move_workspace(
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

pub(super) fn validate_space_move(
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

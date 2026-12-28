//! `LayoutOp::Place`: column placement, same-strip reordering, and stacking.

use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::entity::Entity;

use crate::ecs::drag::ColumnInTransit;
use crate::ecs::layout::{Column, LayoutStrip, PARKED_STRIP_SLIVER, compensate_left_removal};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{RepositionMarker, Scrolling, SpawnCommandsExt, Unmanaged};
use crate::platform::{WinID, WorkspaceId};

use super::workspace_ops::{inspect_space, validate_space_move};
use super::{InitialColumnWidth, LayoutCtx, PendingStrip, stack_onto_in_strip};

pub(super) struct PlaceRequest {
    pub(super) entity: Entity,
    pub(super) space: WorkspaceId,
    pub(super) workspace: u32,
    pub(super) index: Option<usize>,
    pub(super) onto: Option<WinID>,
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

pub(super) fn apply_place(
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

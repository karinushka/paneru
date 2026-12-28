//! Orphaned workspace recovery and cross-display workspace rehoming.

use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, Or, With, Without};
use bevy::ecs::system::{Commands, Populated, Query, Res};
use bevy::ecs::world::World;
use std::collections::{BTreeMap, HashSet};
use tracing::{Level, debug, info, instrument, warn};

use crate::ecs::display::convert_widths;
use crate::ecs::drag::ColumnInTransit;
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::{
    ActiveWorkspaceMarker, EnsureVisibleMarker, FocusedMarker, ManualStripOffset,
    NativeFullscreenMarker, Position, RepositionMarker, Scrolling, SelectedVirtualMarker,
    SendMessageTrigger, Timeout,
};
use crate::events::Event;
use crate::manager::{Display, Origin, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

use super::PreviousStripPosition;

type OrphanStrips<'w, 's> = Populated<
    'w,
    's,
    (
        &'static LayoutStrip,
        Entity,
        Option<&'static Timeout>,
        Has<crate::ecs::display::OrphanTimeoutExpired>,
        Option<&'static ChildOf>,
    ),
    (
        Or<(
            With<Timeout>,
            With<crate::ecs::display::OrphanTimeoutExpired>,
        )>,
        Without<NativeFullscreenMarker>,
    ),
>;

#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn find_orphaned_workspaces(
    orphans: OrphanStrips,
    displays: Populated<(&Display, Entity)>,
    fullscreen: Query<&LayoutStrip, With<NativeFullscreenMarker>>,
    windows: Query<&Window>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let present = window_manager.present_displays();
    let mut rehomed = false;
    // The workspaces of each space no display lists, and whether any has
    // waited its time.
    let mut gone: BTreeMap<WorkspaceId, (Vec<Entity>, bool)> = BTreeMap::new();

    for (orphan, orphan_entity, timeout, has_expired, child) in &orphans {
        // Row 0 is the baseline row every space starts with, so re-parent it
        // like a populated strip rather than unexpectedly dropping workspace 1
        // across a display reconnect when empty-workspace reaping is off.
        if orphan.len() == 0 && orphan.virtual_index > 0 {
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_despawn();
            }
            info!("despawning empty orphan workspace {}", orphan.id());
            continue;
        }
        if child.is_some() {
            // Was reparented, remove timer.
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_remove::<(Timeout, crate::ecs::display::OrphanTimeoutExpired)>();
            }
            debug!(
                "layout strip {} was re-parented, removing timeout.",
                orphan.id()
            );
            continue;
        }

        // Find which display now owns this space ID.
        let target = present.iter().find_map(|(present_display, spaces)| {
            if spaces.iter().any(|&id| id == orphan.id()) {
                displays
                    .iter()
                    .find(|(d, _)| d.id() == present_display.id())
            } else {
                None
            }
        });
        let Some((target_display, target_entity)) = target else {
            let (rows, expired) = gone.entry(orphan.id()).or_default();
            rows.push(orphan_entity);
            *expired |= has_expired || timeout.is_some_and(|t| t.timer.is_finished());
            continue;
        };

        info!(
            "Re-parenting orphaned strip {} to display {}",
            orphan.id(),
            target_display.id(),
        );

        if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
            cmd.try_remove::<(Timeout, crate::ecs::display::OrphanTimeoutExpired)>()
                .try_insert(ChildOf(target_entity));
            commands.queue(move |world: &mut World| {
                rescale_reparented(world, orphan_entity, target_entity);
                crate::ecs::display::refresh_reparented_strip(world, orphan_entity);
            });
            rehomed = true;
        }
    }

    if !gone.is_empty() {
        let gone: Vec<(WorkspaceId, Vec<Entity>, bool, HashSet<WinID>)> = gone
            .into_iter()
            .map(|(space, (rows, expired))| {
                let ids = rows
                    .iter()
                    .filter_map(|row| orphans.get(*row).ok())
                    .flat_map(|(strip, ..)| strip.all_windows())
                    .filter_map(|entity| windows.get(entity).ok().map(|window| window.id()))
                    .collect();
                (space, rows, expired, ids)
            })
            .collect();
        let fullscreen_ids: HashSet<WorkspaceId> = fullscreen.iter().map(LayoutStrip::id).collect();
        rehomed |= adopt_gone_spaces(
            gone,
            &present,
            &fullscreen_ids,
            &displays,
            &window_manager,
            &mut commands,
        );
    }
    if rehomed {
        commands.trigger(SendMessageTrigger(Event::DisplayChanged));
    }
}

/// A space gone for good: its display was unplugged, and macOS has put its
/// windows on a space of a display still here. Its workspaces follow them
/// there whole. Nothing is concluded from a scan still under way.
fn adopt_gone_spaces(
    gone: Vec<(WorkspaceId, Vec<Entity>, bool, HashSet<WinID>)>,
    present: &[(Display, Vec<WorkspaceId>)],
    fullscreen: &HashSet<WorkspaceId>,
    displays: &Populated<(&Display, Entity)>,
    window_manager: &WindowManager,
    commands: &mut Commands,
) -> bool {
    let settled = !present.is_empty() && present.iter().all(|(_, spaces)| !spaces.is_empty());
    if !settled || gone.is_empty() {
        return false;
    }
    let desktop_list: Vec<(u32, WorkspaceId)> = present
        .iter()
        .flat_map(|(display, spaces)| {
            spaces
                .iter()
                .filter(|space| !fullscreen.contains(space))
                .map(|space| (display.id(), *space))
        })
        .collect();
    let fallback = window_manager
        .active_display_id()
        .ok()
        .and_then(|active| {
            let shown = window_manager.active_display_space(active).ok();
            shown
                .and_then(|space| {
                    desktop_list
                        .iter()
                        .copied()
                        .find(|&(display, candidate)| display == active && candidate == space)
                })
                .or_else(|| {
                    desktop_list
                        .iter()
                        .copied()
                        .find(|&(display, _)| display == active)
                })
        })
        .or_else(|| desktop_list.first().copied());
    let desktop_windows: Vec<(u32, WorkspaceId, HashSet<WinID>)> =
        if gone.iter().any(|(_, _, _, ids)| !ids.is_empty()) {
            desktop_list
                .iter()
                .filter_map(|&(display, space)| {
                    let ids: HashSet<WinID> = window_manager
                        .windows_in_workspace(space)
                        .ok()?
                        .into_iter()
                        .collect();
                    Some((display, space, ids))
                })
                .collect()
        } else {
            Vec::new()
        };
    let mut rehomed = false;
    for (space, rows, expired, ids) in gone {
        if ids.is_empty() && expired {
            info!("space {space} is gone, and none of its workspaces held a window");
            for row in rows {
                if let Ok(mut cmd) = commands.get_entity(row) {
                    cmd.try_despawn();
                }
            }
            continue;
        }
        let landed = landing(&desktop_windows, &ids);
        let Some((display_id, to_space)) = landed.or(fallback.filter(|_| expired)) else {
            debug!("space {space} is gone; waiting for its windows to land");
            continue;
        };
        let Some((_, to_display)) = displays.iter().find(|(d, _)| d.id() == display_id) else {
            continue;
        };
        let fallback_adopted = landed.is_none();
        if fallback_adopted {
            warn!("space {space} is gone, and its windows are on no space: to the active display");
        }
        commands.queue(move |world: &mut World| {
            adopt_orphans(world, space, &rows, to_space, to_display, fallback_adopted);
        });
        rehomed = true;
    }
    rehomed
}

/// The desktop, of those given as `(display, space, windows)`, holding the most of `ids`.
fn landing(
    desktops: &[(u32, WorkspaceId, HashSet<WinID>)],
    ids: &HashSet<WinID>,
) -> Option<(u32, WorkspaceId)> {
    if ids.is_empty() {
        return None;
    }
    desktops
        .iter()
        .filter_map(|(display, space, present_ids)| {
            let count = ids.iter().filter(|id| present_ids.contains(id)).count();
            (count > 0).then_some((*display, *space, count))
        })
        .max_by_key(|(_, _, count)| *count)
        .map(|(display, space, _)| (display, space))
}

/// Moves the workspaces of `space`, gone with its display, whole to
/// `to_space` on `to_display`, where their windows are: after that space's
/// own, in order, parked, as [`finish_cross_display_workspace_move`] sends one
/// to another display.
/// The one holding the focused window is shown; empty ones are not kept.
fn adopt_orphans(
    world: &mut World,
    space: WorkspaceId,
    rows: &[Entity],
    to_space: WorkspaceId,
    to_display: Entity,
    in_transit: bool,
) {
    let mut rows: Vec<_> = rows
        .iter()
        .filter_map(|&row| {
            let strip = world.get::<LayoutStrip>(row)?;
            (strip.id() == space && world.get::<ChildOf>(row).is_none()).then_some((
                row,
                strip.virtual_index,
                strip.len() == 0,
            ))
        })
        .collect();
    rows.sort_by_key(|(_, number, _)| *number);
    // A space with no window of its own, as a laptop's desktop is while a
    // monitor holds the work, takes the workspaces in its place: "1" is the
    // first of them, not an empty one before them.
    let own: Vec<_> = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
        )>()
        .iter(world)
        .filter(|(_, strip, ..)| strip.id() == to_space)
        .map(|(entity, strip, active, selected)| (entity, strip.len() == 0, active, selected))
        .collect();
    let blank = rows.iter().any(|(_, _, empty)| !empty)
        && !own.is_empty()
        && own.iter().all(|(_, empty, ..)| *empty);
    let mut replaced = (false, false);
    if blank {
        for (entity, _, active, selected) in own {
            replaced.0 |= active;
            replaced.1 |= selected;
            world.despawn(entity);
        }
    }
    let mut number = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == to_space)
        .map(|strip| strip.virtual_index + 1)
        .max()
        .unwrap_or_default();
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();

    let mut moved = Vec::new();
    let mut adopted_windows = Vec::new();
    let mut shown = None;
    let mut first = None;
    for (row, _, empty) in rows {
        if empty {
            world.despawn(row);
            continue;
        }
        if let Ok(mut entity) = world.get_entity_mut(row) {
            entity.remove::<(Timeout, crate::ecs::display::OrphanTimeoutExpired)>();
        }
        let windows = rehome_row(world, row, to_space, to_display, number);
        if focused.is_some_and(|focused| windows.contains(&focused)) {
            shown = Some(row);
        }
        if in_transit {
            adopted_windows.extend(windows);
        }
        first.get_or_insert(row);
        moved.push(number + 1);
        number += 1;
    }
    if in_transit && !adopted_windows.is_empty() {
        ColumnInTransit::spawn(adopted_windows, &mut world.commands());
    }
    if moved.is_empty() {
        info!("space {space} is gone, and none of its workspaces held a window");
    } else {
        info!(
            "space {space} is gone: its workspaces moved whole to space {to_space} on display {to_display}, as {moved:?}",
        );
    }
    let (was_active, was_selected) = replaced;
    if let Some(row) = shown.or(first.filter(|_| was_active)) {
        if let Ok(mut entity) = world.get_entity_mut(row) {
            entity.insert(ActiveWorkspaceMarker);
        }
    } else if was_selected && let Some(row) = first {
        show_selected_strip(world, row);
    }
    world.flush();
}

/// A workspace an orphan found its display again, not by `rehome_row`: its
/// windows take their share of the new display's width, as `rehome_row`'s do.
pub(crate) fn rescale_reparented(world: &mut World, row: Entity, to_display: Entity) {
    let Some(windows) = world
        .get::<LayoutStrip>(row)
        .filter(|strip| !strip.is_fullscreen())
        .map(LayoutStrip::all_windows)
    else {
        return;
    };
    convert_widths(world, &windows, to_display, "workspace found its display");
}

/// Deferred world-level work for a cross-display [`LayoutOp::MoveWorkspace`],
/// after `layout_ops` has validated the move and updated strip numbers.
pub(crate) struct CrossDisplayWorkspaceMove {
    pub(crate) moved: Entity,
    pub(crate) from_space: WorkspaceId,
    pub(crate) from_display: Entity,
    pub(crate) to_space: WorkspaceId,
    pub(crate) to_display: Entity,
    pub(crate) target_number: u32,
    pub(crate) was_active: bool,
    pub(crate) was_shown: bool,
    pub(crate) refill_first: bool,
    pub(crate) neighbour: Option<Entity>,
}

/// Completes a cross-display `LayoutOp::MoveWorkspace`: re-homes the strip onto
/// `to_display` (parked, widths rescaled), refills workspace 0 if the source
/// space was emptied, and hands active/shown state (and focus) to the source
/// space's replacement workspace.
pub(crate) fn finish_cross_display_workspace_move(
    world: &mut World,
    req: CrossDisplayWorkspaceMove,
) {
    let windows = rehome_row(
        world,
        req.moved,
        req.to_space,
        req.to_display,
        req.target_number,
    );
    ColumnInTransit::spawn(windows.clone(), &mut world.commands());

    if req.refill_first {
        let visibility = if req.was_shown && req.neighbour.is_none() {
            if req.was_active {
                StripVisibility::Active
            } else {
                StripVisibility::Selected
            }
        } else {
            StripVisibility::Parked
        };
        spawn_first_workspace(world, req.from_space, req.from_display, visibility);
    }

    let clear_parked_focus = |world: &mut World| {
        for &window in &windows {
            if let Ok(mut entity) = world.get_entity_mut(window) {
                entity.remove::<FocusedMarker>();
            }
        }
    };

    if let Some(neighbour) = req.neighbour {
        if req.was_active {
            let neighbour_first = world
                .get::<LayoutStrip>(neighbour)
                .and_then(LayoutStrip::first);
            if let Some(first) = neighbour_first {
                // Ensure `show_active_workspace` moves focus off the parked
                // strip even when `neighbour` was parked without a remembered
                // focus.
                let needs_fallback_focus = world
                    .get::<PreviousStripPosition>(neighbour)
                    .is_some_and(|prev| {
                        prev.focus.is_none_or(|f| {
                            world
                                .get::<LayoutStrip>(neighbour)
                                .is_none_or(|strip| !strip.contains(f))
                        })
                    });
                if needs_fallback_focus
                    && let Some(mut prev) = world.get_mut::<PreviousStripPosition>(neighbour)
                {
                    prev.focus = Some(first);
                }
            } else {
                clear_parked_focus(world);
            }
            // Shown, and focused, by `show_active_workspace`.
            if let Ok(mut entity) = world.get_entity_mut(neighbour) {
                entity.insert(ActiveWorkspaceMarker);
            }
        } else {
            show_selected_strip(world, neighbour);
        }
    } else if req.was_active {
        clear_parked_focus(world);
    }

    world.flush();
}

/// Re-parents workspace `row` to number `number` of `to_space`, on
/// `to_display`: what a workspace's move to another display does to the
/// workspace itself, whole.
///
/// It arrives parked, as its display's other workspaces are, its windows
/// taking their share of the new display's width. Returns its windows, for a
/// [`ColumnInTransit`] guard.
pub(crate) fn rehome_row(
    world: &mut World,
    row: Entity,
    to_space: WorkspaceId,
    to_display: Entity,
    number: u32,
) -> Vec<Entity> {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    let Ok(mut entity) = world.get_entity_mut(row) else {
        return Vec::new();
    };
    let crossing = entity
        .get::<ChildOf>()
        .is_none_or(|parent| parent.parent() != to_display);
    entity.remove::<(
        ActiveWorkspaceMarker,
        SelectedVirtualMarker,
        RepositionMarker,
        Scrolling,
        ManualStripOffset,
    )>();
    entity.insert(ChildOf(to_display));
    let windows = entity
        .get_mut::<LayoutStrip>()
        .map(|mut strip| {
            strip.set_id(to_space);
            strip.virtual_index = number;
            strip.all_windows()
        })
        .unwrap_or_default();
    if !entity.contains::<PreviousStripPosition>() {
        // Parked, to show from the new display's edge with the window it
        // had focused: the refresh below sets the origin.
        entity.insert(PreviousStripPosition {
            origin: Origin::default(),
            focus: focused.filter(|focused| windows.contains(focused)),
        });
    }
    if crossing {
        convert_widths(world, &windows, to_display, "workspace moved");
    }
    crate::ecs::display::refresh_reparented_strip(world, row);
    // Parked, it isn't to scroll into view for its focused window.
    for &window in &windows {
        if let Ok(mut entity) = world.get_entity_mut(window) {
            entity.remove::<EnsureVisibleMarker>();
        }
    }
    windows
}

fn show_selected_strip(world: &mut World, row: Entity) {
    if let Ok(mut entity) = world.get_entity_mut(row) {
        entity
            .remove::<PreviousStripPosition>()
            .insert(SelectedVirtualMarker);
        crate::ecs::display::refresh_reparented_strip(world, row);
    }
}

enum StripVisibility {
    Active,
    Selected,
    Parked,
}

/// Spawns an empty workspace 0 on `space` in place of one moved away.
fn spawn_first_workspace(
    world: &mut World,
    space: WorkspaceId,
    display: Entity,
    visibility: StripVisibility,
) {
    let Some((raw, viewport)) = crate::ecs::display::display_bounds_and_viewport(world, display)
    else {
        return;
    };
    let origin = match visibility {
        StripVisibility::Active | StripVisibility::Selected => viewport.min,
        StripVisibility::Parked => raw.max - PARKED_STRIP_SLIVER,
    };
    let mut first = world.spawn((
        LayoutStrip::new(space, 0),
        Position(origin),
        ChildOf(display),
    ));
    match visibility {
        StripVisibility::Active => first.insert(ActiveWorkspaceMarker),
        StripVisibility::Selected => first.insert(SelectedVirtualMarker),
        StripVisibility::Parked => first.insert(PreviousStripPosition {
            origin: viewport.min,
            focus: None,
        }),
    };
}

//! Empty virtual workspace reaping and virtual-index deduplication/compaction.

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::query::{Added, Changed, Has, With, Without};
use bevy::ecs::system::{Commands, ParamSet, Populated, Query, Res, Single};
use std::collections::{HashMap, HashSet};
use tracing::{debug, info};

use crate::ecs::drag::WindowDrag;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, NativeFullscreenMarker, SelectedVirtualMarker};
use crate::platform::WorkspaceId;

/// `p0`: strips added this tick. `p1`: rewrites indexes of strips sharing
/// their workspace. Must be a `ParamSet` since `p1` aliases `p0` mutably.
type RenumberStrips<'w, 's> = ParamSet<
    'w,
    's,
    (
        Query<'static, 'static, &'static LayoutStrip, Added<LayoutStrip>>,
        Query<'static, 'static, (Entity, &'static mut LayoutStrip)>,
    ),
>;

/// Marks a `LayoutStrip` that has held at least one window since it was created.
/// Used by `reap_emptied_virtual_workspaces` so strips populated during startup,
/// session restore, or while reaping was off are still reaped when later emptied.
#[derive(Component)]
pub(super) struct HadWindows;

/// Strips whose layout changed this tick that have not yet been marked [`HadWindows`].
type UnmarkedChangedStrips<'w, 's> =
    Populated<'w, 's, (Entity, &'static LayoutStrip), (Changed<LayoutStrip>, Without<HadWindows>)>;

/// Strips that previously held windows and changed this tick.
type ChangedPopulatedStrips<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
    (Changed<LayoutStrip>, With<HadWindows>),
>;

/// Resolves duplicate `virtual_index` values by reassigning each
/// duplicate to the lowest unused index on its workspace. Triggered by
/// `Added<LayoutStrip>` — the only event that can introduce a duplicate
/// (despawning a strip can leave a gap but never collides). Runs
/// independently of `reap_empty_workspaces` because without it, duplicate
/// indices silently break navigation: `switch_virtual_workspace_bind`
/// sorts rows by `virtual_index`, so two rows both at 0 mean South moves
/// between them while the OSD stays at "1" and North no-ops at the bottom
/// of the saturating sub.
///
/// Sources of duplicate creation we have to defend against:
/// - `LayoutStrip::fullscreen` pins `virtual_index` to 0 unconditionally.
/// - Restoration trusts whatever the saved state contained.
/// - Races in `handle_virtual_window_moves` between checking the target
///   and spawning a new strip for it.
///
/// Gaps in the index sequence are preserved — only duplicates get
/// renumbered. Single-strip configurations at non-zero indices stay
/// where they are.
pub(super) fn renumber_virtual_indexes(mut set: RenumberStrips) {
    let affected: HashSet<WorkspaceId> = set.p0().iter().map(LayoutStrip::id).collect();
    if affected.is_empty() {
        return;
    }

    let mut strips = set.p1();
    for workspace_id in affected {
        let mut rows = strips
            .iter_mut()
            .filter(|(_, strip)| strip.id() == workspace_id)
            .collect::<Vec<_>>();
        rows.sort_by_key(|(_, strip)| strip.virtual_index);

        let mut taken: HashSet<u32> = HashSet::new();
        let mut dups: Vec<usize> = Vec::new();
        for (i, (_, strip)) in rows.iter().enumerate() {
            if !taken.insert(strip.virtual_index) {
                dups.push(i);
            }
        }
        if dups.is_empty() {
            continue;
        }

        // Reassign each dup to the lowest free index, growing `taken` as
        // we go so the next dup doesn't pick the same slot.
        for i in dups {
            let mut probe = 0u32;
            while !taken.insert(probe) {
                probe += 1;
            }
            rows[i].1.virtual_index = probe;
        }
    }
}

/// Stamps [`HadWindows`] once on any strip that receives a window so
/// [`reap_emptied_virtual_workspaces`] knows it previously held windows even
/// if populated during startup, session restore, or while reaping was off.
pub(super) fn mark_populated_strips(strips: UnmarkedChangedStrips, mut commands: Commands) {
    for (entity, strip) in &strips {
        if strip.len() > 0
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_insert(HadWindows);
        }
    }
}

/// Removes a workspace as its last window leaves it, while another is shown:
/// otherwise it lingers, empty, until the active workspace next changes, and
/// next/previous step into it. Only one that has had windows goes: one made
/// empty (`default_workspaces`, a restore's place, a switch to a new number)
/// is somewhere to go, and stays until it's left, as `reap_empty_virtual_workspaces`
/// has it. Never one a display shows, and never the last strip on its space.
pub(super) fn reap_emptied_virtual_workspaces(
    drag: Res<WindowDrag>,
    changed_strips: ChangedPopulatedStrips,
    all_strips: Query<(Entity, &LayoutStrip)>,
    mut commands: Commands,
) {
    let mut despawned = HashSet::new();
    for (entity, strip, active, selected) in &changed_strips {
        if drag.keeps_strip(entity) {
            continue;
        }
        let has_sibling = || {
            all_strips.iter().any(|(other, other_strip)| {
                other != entity && !despawned.contains(&other) && other_strip.id() == strip.id()
            })
        };
        if strip.len() == 0
            && !active
            && !selected
            && has_sibling()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!(
                "reaping virtual workspace {} of space {}, emptied",
                strip.virtual_index,
                strip.id()
            );
            despawned.insert(entity);
            entity_commands.try_despawn();
        }
    }
}

pub(super) fn reap_empty_virtual_workspaces(
    drag: Res<WindowDrag>,
    changed: Single<Entity, Added<ActiveWorkspaceMarker>>,
    strips: Populated<(Entity, &LayoutStrip)>,
    mut commands: Commands,
) {
    let changed_entity = *changed;
    let Some(workspace_id) = strips.get(changed_entity).ok().map(|(_, strip)| strip.id()) else {
        return;
    };
    debug!("cleaning up virtual workspaces on space {workspace_id}");
    // Do not reap the strip that just became active. Switching/creating onto an
    // empty virtual workspace is intentional (e.g. South auto-create); only
    // empty rows left behind should be removed.
    for (entity, strip) in &strips {
        if strip.id() == workspace_id
            && entity != changed_entity
            && !drag.keeps_strip(entity)
            && strip.len() == 0
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_despawn();
        }
    }
}

/// What a session restore leaves behind, once it's over: the rows its windows
/// were taken from, empty and not shown. A restore only makes rows that have
/// windows, so these are all the empty ones a display doesn't show. A space
/// keeps its last row.
pub(super) fn reap_restored_leftovers(
    strips: Query<(
        Entity,
        &LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    )>,
    mut commands: Commands,
) {
    let mut rows: HashMap<WorkspaceId, usize> = HashMap::new();
    for (_, strip, _, _) in &strips {
        *rows.entry(strip.id()).or_default() += 1;
    }
    for (entity, strip, active, selected) in &strips {
        if strip.len() == 0
            && !active
            && !selected
            && let Some(left) = rows.get_mut(&strip.id())
            && *left > 1
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            *left -= 1;
            info!(
                "reaping virtual workspace {} of space {}, left empty by the restore",
                strip.virtual_index + 1,
                strip.id()
            );
            entity_commands.try_despawn();
        }
    }
}

pub(super) fn strips_need_compacting(
    changed: Query<(), Changed<LayoutStrip>>,
    mut removed: RemovedComponents<LayoutStrip>,
) -> bool {
    let any_removed = removed.read().count() > 0;
    !changed.is_empty() || any_removed
}

/// With `renumber_workspaces`, keeps each space's workspaces numbered 1, 2,
/// 3… in order, as Desktops are: one reaped, or moved away, and those after it
/// move down a number.
pub(super) fn compact_virtual_indexes(
    mut strips: Populated<(Entity, &mut LayoutStrip), Without<NativeFullscreenMarker>>,
) {
    let mut spaces: HashMap<WorkspaceId, Vec<(u32, Entity)>> = HashMap::new();
    for (entity, strip) in &strips {
        spaces
            .entry(strip.id())
            .or_default()
            .push((strip.virtual_index, entity));
    }
    for (space, mut rows) in spaces {
        rows.sort_unstable();
        for (number, (old, entity)) in (0u32..).zip(rows) {
            if old == number {
                continue;
            }
            info!(
                "workspace {} of space {space} is now {}",
                old + 1,
                number + 1
            );
            if let Ok((_, mut strip)) = strips.get_mut(entity) {
                strip.virtual_index = number;
            }
        }
    }
}

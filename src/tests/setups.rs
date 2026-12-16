use std::collections::BTreeMap;
use std::time::Duration;

use bevy::prelude::*;

use crate::config::{Config, MainOptions};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::setups::{DisplaySetups, setup_key};
use crate::events::Event;
use crate::manager::{Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

use super::*;

const RETURNED_EXT_WORKSPACE_ID: WorkspaceId = 31;
const SETTLE: Duration = Duration::from_secs(5);

fn ext_bounds() -> IRect {
    IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0)
}

fn strips_on(world: &mut World, space: WorkspaceId) -> Vec<(u32, Vec<WinID>)> {
    let strips = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == space)
        .map(|strip| (strip.virtual_index, strip.all_windows()))
        .collect::<Vec<_>>();
    strips
        .into_iter()
        .map(|(index, entities)| {
            let ids = entities
                .into_iter()
                .filter_map(|entity| world.get::<Window>(entity).map(|window| window.id()))
                .collect::<Vec<_>>();
            (index, ids)
        })
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .collect()
}

fn current_key(world: &World) -> String {
    setup_key(world.resource::<WindowManager>()).expect("a key for the connected displays")
}

fn saved(world: &World, key: &str) -> Option<crate::ecs::state::PaneruState> {
    world.resource::<DisplaySetups>().saved(key).cloned()
}

fn assert_width(world: &mut World, id: WinID, expected: i32) {
    let entity = find_window_entity(id, world);
    let width = world.get::<Window>(entity).expect("window").frame().width();
    assert!(
        (width - expected).abs() <= 2,
        "window {id}: expected width {expected}, got {width}"
    );
}

fn unplug(harness: &mut TestHarness) {
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .mock_state
        .update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
    harness
        .mock_state
        .update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(SETTLE);
}

#[allow(clippy::too_many_lines)]
#[test]
fn test_each_display_setup_gets_its_own_layout_back() {
    let config: Config = (
        MainOptions {
            remember_display_setups: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext_bounds(), vec![EXT_WORKSPACE_ID])
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(SETTLE);

    let dual = current_key(harness.world());
    assert!(
        saved(harness.world(), &dual).is_some(),
        "the dual setup is captured once its layout is quiet"
    );

    unplug(&mut harness);
    let laptop = current_key(harness.world());
    assert_ne!(laptop, dual);
    assert_eq!(
        strips_on(harness.world(), TEST_WORKSPACE_ID),
        vec![(0, vec![0, 1]), (1, vec![100, 101])],
        "with no saved laptop layout, the monitor's windows arrive as the next virtual workspace"
    );

    // This setup has no saved record: the base hot-plug path must scale widths.
    for id in [100, 101] {
        assert_width(
            harness.world(),
            id,
            crate::util::round_px(
                f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH)
                    * f64::from(TEST_DISPLAY_WIDTH),
            ),
        );
    }
    let world = harness.world();
    let first_row = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find_map(|(entity, strip)| {
            (strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0).then_some(entity)
        })
        .expect("the laptop's first row");
    world
        .get_mut::<LayoutStrip>(first_row)
        .expect("the laptop's first row")
        .swap(0, 1);
    // Save a deliberate laptop width that differs from the migration result.
    for id in [100, 101] {
        let entity = find_window_entity(id, world);
        world.entity_mut(entity).insert(crate::ecs::WidthRatio(
            333.0 / f64::from(TEST_DISPLAY_WIDTH),
        ));
        world
            .get_mut::<crate::ecs::Bounds>(entity)
            .expect("bounds")
            .0
            .x = 333;
    }
    harness.advance(SETTLE);
    let laptop_layout = saved(harness.world(), &laptop).expect("the laptop setup is captured");

    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        ext_bounds(),
        vec![RETURNED_EXT_WORKSPACE_ID],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(2));
    // The mock does not move a window to the space under its frame. macOS does.
    for window_id in [100, 101] {
        harness
            .mock_state
            .update_window(window_id, |w| w.workspace_id = RETURNED_EXT_WORKSPACE_ID);
    }
    harness.advance(SETTLE);

    let world = harness.world();
    assert_eq!(
        strips_on(world, RETURNED_EXT_WORKSPACE_ID),
        vec![(0, vec![100, 101])],
        "the monitor's windows return to it, on its new space, in their saved order"
    );
    assert_eq!(
        strips_on(world, TEST_WORKSPACE_ID).first(),
        Some(&(0, vec![0, 1])),
        "the laptop's first row returns to its dual-setup order"
    );
    for window_id in [100, 101] {
        assert_width(world, window_id, TEST_WINDOW_WIDTH);
        let entity = find_window_entity(window_id, world);
        let center = world
            .get::<Window>(entity)
            .expect("window")
            .frame()
            .center();
        assert!(
            ext_bounds().contains(center),
            "window {window_id} at {center:?} must be on the monitor"
        );
    }
    assert_eq!(
        saved(world, &laptop),
        Some(laptop_layout),
        "a capture on the dual setup never writes the laptop layout"
    );
    let ext_parked = world
        .query::<(
            &LayoutStrip,
            Option<&crate::ecs::workspace::PreviousStripPosition>,
        )>()
        .iter(world)
        .any(|(strip, prev)| strip.id() == RETURNED_EXT_WORKSPACE_ID && prev.is_some());
    assert!(
        !ext_parked,
        "the secondary display's active strip must not be marked as parked"
    );

    unplug(&mut harness);
    assert_eq!(
        strips_on(harness.world(), TEST_WORKSPACE_ID).first(),
        Some(&(0, vec![1, 0])),
        "the laptop's own order returns, not the order of the migration"
    );
    let world = harness.world();
    let row1_pos = world
        .query::<(&LayoutStrip, &crate::ecs::Position)>()
        .iter(world)
        .find_map(|(strip, pos)| {
            (strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1).then_some(pos.0)
        })
        .expect("restored parked row 1 on the laptop");
    assert_eq!(
        row1_pos.y,
        TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
        "parked row 1 must stay parked off-screen after width restoration"
    );
    for id in [100, 101] {
        assert_width(world, id, 333);
    }
    // LayoutOp::SetWidth from restoration wins once, without a later replay of
    // the hot-plug resize replacing it on reconciliation or capture.
    harness.advance(SETTLE);
    for id in [100, 101] {
        assert_width(harness.world(), id, 333);
    }
}

fn setups_config() -> Config {
    (
        MainOptions {
            remember_display_setups: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

fn replug(harness: &mut TestHarness, moved_to_ext: &[WinID]) {
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        ext_bounds(),
        vec![RETURNED_EXT_WORKSPACE_ID],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(2));
    for &window_id in moved_to_ext {
        harness
            .mock_state
            .update_window(window_id, |w| w.workspace_id = RETURNED_EXT_WORKSPACE_ID);
    }
    harness.advance(SETTLE);
}

fn tab_group_ids(world: &mut World, id: WinID) -> Option<(WorkspaceId, Vec<WinID>)> {
    let entity = find_window_entity(id, world);
    let (space, group) = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find_map(|strip| strip.tab_group(entity).map(|group| (strip.id(), group)))?;
    let ids = group
        .into_iter()
        .filter_map(|member| world.get::<Window>(member).map(|window| window.id()))
        .collect();
    Some((space, ids))
}

#[test]
fn test_setup_restore_keeps_new_native_tab_grouped_with_leader() {
    let mut harness = TestHarness::new()
        .with_config(setups_config())
        .with_display(EXT_DISPLAY_ID, ext_bounds(), vec![EXT_WORKSPACE_ID])
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(SETTLE);

    let dual = current_key(harness.world());
    assert!(saved(harness.world(), &dual).is_some());

    // Unplug to laptop so the next dock replays the dual snapshot (which only
    // recorded `Single(0)`, before tab 1 existed).
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .mock_state
        .update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(SETTLE);

    // Open native tab 1 inside window 0's tab group on the laptop.
    let leader_frame = {
        let world = harness.world();
        let leader = find_window_entity(0, world);
        world.get::<Window>(leader).expect("leader").frame()
    };
    let tab = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, leader_frame);
    harness.mock_state.window_visible(0, false);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![tab]));
    harness.advance(SETTLE);
    assert_eq!(
        tab_group_ids(harness.world(), 0),
        Some((TEST_WORKSPACE_ID, vec![1, 0])),
        "tab 1 must be grouped with leader 0 before re-docking"
    );

    replug(&mut harness, &[100]);

    let world = harness.world();
    assert_eq!(
        tab_group_ids(world, 0),
        Some((TEST_WORKSPACE_ID, vec![1, 0])),
        "restoring an older display setup that omits tab 1 must keep the live native tab group intact and preserve its active tab"
    );
    assert_eq!(
        strips_on(world, TEST_WORKSPACE_ID),
        vec![(0, vec![1, 0])],
        "tab 1 must not be left behind in a stray column"
    );
}

#[test]
fn test_setup_restore_keeps_live_native_tabs_grouped_against_stale_split_snapshot() {
    let mut harness = TestHarness::new()
        .with_config(setups_config())
        .with_display(EXT_DISPLAY_ID, ext_bounds(), vec![EXT_WORKSPACE_ID])
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(SETTLE);

    // Dual setup saved window 0 on TEST_WORKSPACE_ID and window 100 on
    // EXT_WORKSPACE_ID as separate `Single` columns across different Spaces.
    let dual = current_key(harness.world());
    assert!(saved(harness.world(), &dual).is_some());

    unplug(&mut harness);

    // Merge 0 and 100 into a single live native tab group (active tab 100) on row 0.
    {
        let world = harness.world();
        let e0 = find_window_entity(0, world);
        let e100 = find_window_entity(100, world);
        for mut strip in world.query::<&mut LayoutStrip>().iter_mut(world) {
            if strip.contains(e100) {
                strip.remove(e100);
            }
        }
        let mut strips = world.query::<&mut LayoutStrip>();
        let mut row0 = strips
            .iter_mut(world)
            .find(|strip| strip.contains(e0))
            .expect("strip holding window 0");
        row0.convert_to_tabs(e0, e100)
            .expect("group 100 into 0's native tab column");
    }
    harness.advance(SETTLE);
    assert_eq!(
        tab_group_ids(harness.world(), 0),
        Some((TEST_WORKSPACE_ID, vec![100, 0]))
    );

    replug(&mut harness, &[101]);

    let world = harness.world();
    let group = tab_group_ids(world, 0)
        .expect("live native tab group [100, 0] must not be split by stale Single entries");
    assert_eq!(group.1, vec![100, 0], "live active tab order stays intact");
    assert_eq!(
        tab_group_ids(world, 100),
        Some(group),
        "both tabs must remain in the exact same column and workspace"
    );
    let e0 = find_window_entity(0, world);
    let e100 = find_window_entity(100, world);
    let occurrences: usize = world
        .query::<&LayoutStrip>()
        .iter(world)
        .flat_map(LayoutStrip::all_windows)
        .filter(|&e| e == e0 || e == e100)
        .count();
    assert_eq!(occurrences, 2, "neither tab may be duplicated or dropped");
}

#[test]
fn test_setup_restore_does_not_fuse_detached_windows_from_stale_tabs_snapshot() {
    let mut harness = TestHarness::new()
        .with_config(setups_config())
        .with_display(EXT_DISPLAY_ID, ext_bounds(), vec![EXT_WORKSPACE_ID])
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    // Capture the dual setup while 0 and 1 are a native tab group.
    {
        let world = harness.world();
        let e0 = find_window_entity(0, world);
        let e1 = find_window_entity(1, world);
        let mut strips = world.query::<&mut LayoutStrip>();
        let mut row0 = strips
            .iter_mut(world)
            .find(|strip| strip.contains(e0))
            .expect("strip holding window 0");
        row0.convert_to_tabs(e0, e1).expect("group 1 into 0");
    }
    harness.advance(SETTLE);
    let dual = current_key(harness.world());
    assert!(saved(harness.world(), &dual).is_some());

    unplug(&mut harness);

    // Detach window 1 into its own standalone `Single` column on the laptop.
    {
        let world = harness.world();
        let e1 = find_window_entity(1, world);
        let mut strips = world.query::<&mut LayoutStrip>();
        let mut row0 = strips
            .iter_mut(world)
            .find(|strip| strip.contains(e1))
            .expect("strip holding window 1");
        row0.remove(e1);
        row0.append(e1);
    }
    harness.advance(SETTLE);
    assert_eq!(tab_group_ids(harness.world(), 0), None);
    assert_eq!(tab_group_ids(harness.world(), 1), None);

    replug(&mut harness, &[100, 101]);

    let world = harness.world();
    assert_eq!(
        tab_group_ids(world, 0),
        None,
        "stale SavedColumn::Tabs in a display setup must not fuse separate live windows"
    );
    assert_eq!(tab_group_ids(world, 1), None);
    assert_eq!(
        strips_on(world, TEST_WORKSPACE_ID),
        vec![(0, vec![1, 0])],
        "both detached windows stay on the restored strip in separate Single columns"
    );
}

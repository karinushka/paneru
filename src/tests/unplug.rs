use bevy::prelude::*;

use crate::ecs::layout::LayoutStrip;
use crate::events::Event;
use crate::manager::Display;
use crate::platform::WinID;
use crate::tests::{
    TEST_DISPLAY_ID, TEST_WORKSPACE_ID, assert_columns_fill, boards, monitor_with_workspaces,
};

/// Unplugs the other display as macOS does: it destroys its space, and puts
/// its windows on the space the test display shows. `space_first` says the
/// space's end is heard before the display's.
fn unplug(harness: &mut crate::tests::harness::TestHarness, space_first: bool) {
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    for window in [2, 3, 4] {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = TEST_WORKSPACE_ID);
    }
    let destroyed = Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    };
    let removed = Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    };
    let (first, then) = if space_first {
        (destroyed, removed)
    } else {
        (removed, destroyed)
    };
    harness.world().write_message(first);
    harness.advance(std::time::Duration::from_millis(600));
    harness.world().write_message(then);
}

/// Each window's width, as a share of its display's viewport.
fn width_shares(
    harness: &mut crate::tests::harness::TestHarness,
    windows: &[WinID],
    viewport: i32,
) -> Vec<f64> {
    windows
        .iter()
        .map(|&id| {
            let world = harness.world();
            let entity = crate::tests::harness::find_window_entity(id, world);
            let width = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0.x;
            f64::from(width) / f64::from(viewport)
        })
        .collect()
}

fn assert_unmanaged_none(harness: &mut crate::tests::harness::TestHarness, windows: &[WinID]) {
    for &id in windows {
        let world = harness.world();
        let entity = crate::tests::harness::find_window_entity(id, world);
        assert!(
            world.get::<crate::ecs::Unmanaged>(entity).is_none(),
            "window {id} floats"
        );
    }
}

fn test_unplug_moves_workspaces_whole(space_first: bool) {
    use crate::tests::{EXT_DISPLAY_WIDTH, TEST_DISPLAY_WIDTH};

    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);

    unplug(&mut harness, space_first);
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[2, 3], &[4]]);
    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], TEST_DISPLAY_WIDTH))
    {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }
}

#[test]
fn test_unplug_moves_a_displays_workspaces_whole() {
    test_unplug_moves_workspaces_whole(false);
}

#[test]
fn test_unplug_moves_workspaces_whole_when_their_space_ends_first() {
    test_unplug_moves_workspaces_whole(true);
}

#[test]
fn test_unplug_shows_the_workspace_worked_in() {
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.advance(std::time::Duration::from_secs(1));
    let before = boards(&mut harness);
    assert_eq!(
        before[1].1[2],
        (3, true, vec![vec![4]]),
        "the focused window's workspace is shown"
    );

    unplug(&mut harness, false);
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, false, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, true, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

#[test]
fn test_unplug_with_windows_on_no_space_moves_workspaces_after_a_wait() {
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])])],
        "they wait for their windows to land"
    );

    harness.advance(std::time::Duration::from_secs(30));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )],
        "then go to the active display"
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

fn test_unplug_asleep(wait: std::time::Duration) {
    use crate::tests::{EXT_DISPLAY_ID, TEST_DISPLAY_HEIGHT, TEST_DISPLAY_WIDTH};

    let mut harness = monitor_with_workspaces();
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(wait);
    let asleep = boards(&mut harness);
    assert_eq!(
        asleep,
        vec![
            (TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])]),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, true, vec![]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
        ],
        "no display listed is not applied"
    );

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    unplug(&mut harness, false);
    harness
        .world()
        .write_message(Event::SystemWoke { msg: String::new() });
    harness.world().write_message(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

#[test]
fn test_a_display_returning_to_its_space_rescales_its_windows() {
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let narrower = EXT_DISPLAY_WIDTH * 2 / 3;
    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(1));
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, narrower, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));

    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], narrower))
    {
        assert!(
            (old - new).abs() < 0.02,
            "a share of {old} became {new} on the display that returned"
        );
    }
}

#[test]
fn test_unplug_asleep_moves_workspaces_whole() {
    test_unplug_asleep(std::time::Duration::from_secs(2));
}

#[test]
fn test_unplug_asleep_for_long_moves_workspaces_whole() {
    test_unplug_asleep(std::time::Duration::from_secs(60));
}

fn test_unplug_with_the_lid_shut(lid_moves_windows: bool) {
    use crate::tests::{
        EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH,
    };

    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    if lid_moves_windows {
        for window in [0, 1] {
            harness
                .mock_state
                .update_window(window, |window| window.workspace_id = EXT_WORKSPACE_ID);
        }
    }
    harness.world().write_message(Event::DisplayRemoved {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.set_ax_asleep(true);
    for window in 0..5 {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = 0);
        harness.mock_state.set_window_unordered(window, true);
    }
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(2));

    harness.mock_state.set_ax_asleep(false);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    for window in 0..5 {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = TEST_WORKSPACE_ID);
        harness.mock_state.set_window_unordered(window, false);
    }
    harness
        .world()
        .write_message(Event::SystemWoke { msg: String::new() });
    harness.world().write_message(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    let after = boards(&mut harness);
    assert_eq!(after.len(), 1, "one display: {after:?}");
    let rows = &after[0].1;
    let windows = |rows: &[(u32, bool, Vec<Vec<WinID>>)]| {
        rows.iter()
            .flat_map(|(_, _, columns)| columns.iter().flatten().copied())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        windows(rows),
        (0..5).collect(),
        "every window is in a row: {after:?}"
    );
    assert!(
        rows.iter()
            .any(|(_, _, columns)| columns == &vec![vec![2, 3]])
            && rows.iter().any(|(_, _, columns)| columns == &vec![vec![4]]),
        "the monitor's workspaces are whole: {after:?}"
    );
    assert_unmanaged_none(&mut harness, &[0, 1, 2, 3, 4]);
    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], TEST_DISPLAY_WIDTH))
    {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }
}

#[test]
fn test_unplug_with_the_lid_shut_keeps_workspaces_whole() {
    test_unplug_with_the_lid_shut(false);
}

#[test]
fn test_unplug_with_the_lid_shut_after_its_windows_came_keeps_workspaces_whole() {
    test_unplug_with_the_lid_shut(true);
}

#[test]
fn test_unplug_while_locked_keeps_workspaces_whole() {
    use crate::events::DestroySource;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_screen_locked(true);
    for window_id in [2, 3, 4] {
        for source in [
            DestroySource::SpaceNotification,
            DestroySource::Accessibility,
        ] {
            harness
                .world()
                .write_message(Event::WindowDestroyed { window_id, source });
        }
    }
    harness.advance(std::time::Duration::from_millis(200));
    unplug(&mut harness, true);
    harness.advance(std::time::Duration::from_secs(3));
    harness.mock_state.set_screen_locked(false);
    harness.advance(std::time::Duration::from_secs(3));

    let after = boards(&mut harness);
    assert_eq!(after.len(), 1, "one display: {after:?}");
    let rows = &after[0].1;
    assert!(
        rows.iter()
            .any(|(_, _, columns)| columns == &vec![vec![2, 3]])
            && rows.iter().any(|(_, _, columns)| columns == &vec![vec![4]]),
        "the monitor's workspaces are whole: {after:?}"
    );
    assert_unmanaged_none(&mut harness, &[0, 1, 2, 3, 4]);
}

#[test]
fn test_a_window_closed_while_locked_is_swept_after_unlock() {
    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(3);
    harness.advance(std::time::Duration::from_secs(2));
    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(std::time::Duration::from_secs(3));

    let after = boards(&mut harness);
    let windows = after
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .flat_map(|(_, _, columns)| columns.iter().flatten().copied())
        .collect::<Vec<WinID>>();
    assert!(!windows.contains(&3), "window 3 is gone: {after:?}");
    assert!(windows.contains(&2), "its neighbour stays: {after:?}");
}

#[test]
fn test_replug_leaves_the_moved_workspaces_where_they_are() {
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    unplug(&mut harness, false);
    harness.advance(std::time::Duration::from_secs(3));

    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID + 1],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    let after = boards(&mut harness);
    assert_eq!(
        after,
        vec![
            (
                TEST_DISPLAY_ID,
                vec![
                    (1, true, vec![vec![0], vec![1]]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
            (EXT_DISPLAY_ID, vec![(1, true, vec![])]),
        ]
    );
}

#[test]
fn test_orphaned_fullscreen_strip_despawns_on_timeout_without_leaking() {
    use crate::ecs::{NativeFullscreenMarker, Position, Timeout};
    use crate::manager::Origin;
    use crate::tests::harness::find_window_entity;
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    let fs_space = EXT_WORKSPACE_ID + 99;
    {
        let world = harness.world();
        let ext_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == EXT_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("ext display");
        let ext_strip = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, s)| s.id() == EXT_WORKSPACE_ID)
            .map(|(e, _)| e)
            .expect("ext strip");
        let w4 = find_window_entity(4, world);
        world.spawn((
            LayoutStrip::fullscreen(fs_space, w4),
            Position(Origin::default()),
            ChildOf(ext_display),
            NativeFullscreenMarker {
                layout_strip: ext_strip,
                workspace_id: EXT_WORKSPACE_ID,
                index: 0,
            },
        ));
    }

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(32));

    let world = harness.world();
    let leftover_fs = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == fs_space)
        .count();
    assert_eq!(
        leftover_fs, 0,
        "expired orphaned fullscreen strip must be despawned"
    );
    let leftover_timeouts = world
        .query_filtered::<&LayoutStrip, With<Timeout>>()
        .iter(world)
        .count();
    assert_eq!(
        leftover_timeouts, 0,
        "no orphaned strip may retain an expired Timeout indefinitely"
    );
}

#[test]
fn test_timeout_fallback_orphan_adoption_prefers_shown_space_and_clears_timeout() {
    use crate::ecs::display::OrphanTimeoutExpired;
    use crate::ecs::{Position, Timeout};
    use crate::manager::Origin;
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    let second_space = TEST_WORKSPACE_ID + 88;
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, second_space, false);
    {
        let world = harness.world();
        let test_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == TEST_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(second_space, 0),
            Position(Origin::default()),
            ChildOf(test_display),
        ));
    }
    harness.mock_state.set_active_display(TEST_DISPLAY_ID);

    // Unplug EXT_DISPLAY without moving its windows onto any surviving Space so
    // fallback adoption triggers once the orphan wait expires.
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(32));

    let world = harness.world();
    let adopted_to_second = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == second_space && s.len() > 0)
        .count();
    assert_eq!(
        adopted_to_second, 2,
        "fallback adoption should land on the active display's currently shown Space ({second_space})"
    );
    let leftover_timeouts = world
        .query_filtered::<&LayoutStrip, With<Timeout>>()
        .iter(world)
        .count();
    let leftover_expired = world
        .query_filtered::<&LayoutStrip, With<OrphanTimeoutExpired>>()
        .iter(world)
        .count();
    assert_eq!(
        (leftover_timeouts, leftover_expired),
        (0, 0),
        "adopted orphans must clear Timeout and OrphanTimeoutExpired"
    );
}

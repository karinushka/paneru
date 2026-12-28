use bevy::ecs::hierarchy::ChildOf;
use bevy::prelude::*;

use crate::config::Config;
use crate::ecs::SelectedVirtualMarker;
use crate::ecs::layout::LayoutStrip;
use crate::events::Event;
use crate::manager::Display;
use crate::tests::{
    Boards, TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID,
    active_row, animated, apply_layout, assert_columns_fill, back_to_the_test_display, boards,
    extract_query_state, focus_crossing_to_the_test_display, focus_on_the_monitor, monitor_boards,
    monitor_with_workspaces, place, reaping, renumbering, view, workspace_numbers,
};

#[test]
fn test_the_first_workspace_emptied_while_active_is_reaped_on_leaving() {
    use crate::commands::{Command, Direction, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Put window 0 on workspace 2 while staying on workspace 1 (which still has window 1).
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Close window 1 while workspace 1 is active: empty workspace 1 stays while shown.
    harness.mock_state.os_vanish_window(1);
    harness
        .app
        .world_mut()
        .write_message(Event::WindowDestroyed {
            window_id: 1,
            source: crate::events::DestroySource::SpaceNotification,
        });
    harness.advance(std::time::Duration::from_millis(200));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let before = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(before.active.virtual_workspace_number, Some(1));
    assert_eq!(before.virtual_workspaces[0].windows, []);

    // Leaving reaps workspace 1 and preserves workspace 2’s number.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Virtual(Direction::South)),
    });
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let after = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(after.active.virtual_workspace_number, Some(2));
    assert_eq!(
        after
            .virtual_workspaces
            .iter()
            .filter(|row| !row.windows.is_empty())
            .flat_map(|row| row.windows.iter().map(|window| window.window_id))
            .collect::<Vec<_>>(),
        vec![0],
    );
}

/// Windows 1 and 2 sent to workspaces 2 and 3, staying on 1, then window 1
/// brought back: workspace 2 is left empty, behind the active one's back.
fn empty_the_second(harness: &mut crate::tests::harness::TestHarness) {
    empty_the_second_with(harness, &mut |_| true);
}

/// As `empty_the_second`, with `before` done to the world as the last window
/// leaves.
fn empty_the_second_with(
    harness: &mut crate::tests::harness::TestHarness,
    before: &mut dyn FnMut(&mut World) -> bool,
) {
    use crate::commands::Command;
    use crate::types::windowset::LayoutOp;

    harness.advance(std::time::Duration::from_millis(100));
    for (window, workspace) in [(1, 2), (2, 3)] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
                window,
                workspace,
                follow: false,
            }]),
        });
        harness.advance(std::time::Duration::from_millis(200));
    }
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
    assert!(before(harness.world()));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 1,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
}

#[test]
fn test_a_workspace_emptied_behind_the_active_one_is_reaped_and_the_numbers_keep_their_gap() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    empty_the_second(&mut harness);

    // Three stays three: a script that remembered "3" still finds its
    // windows there.
    assert_eq!(workspace_numbers(harness.world()), vec![1, 3]);

    // And the next one down is three, over the gap.
    harness.app.world_mut().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Virtual(
            crate::commands::Direction::South,
        )),
    });
    harness.advance(std::time::Duration::from_millis(300));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(3));
}

#[test]
fn test_a_workspace_emptied_behind_the_active_one_is_reaped_and_the_numbers_close_up() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(3);
    empty_the_second(&mut harness);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Virtual(
            crate::commands::Direction::South,
        )),
    });
    harness.advance(std::time::Duration::from_millis(300));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_an_emptied_workspace_stays_with_reaping_off() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(3);
    empty_the_second(&mut harness);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
}

#[test]
fn test_the_active_workspace_stays_when_its_last_window_closes() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.mock_state.os_close_window(1);
    harness.advance(std::time::Duration::from_millis(300));

    // Shown and empty: what the display shows is still there.
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_a_workspace_shown_on_its_display_stays_when_emptied() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    // As another display's shown workspace is marked once it's not the
    // active one.
    let mut select_second = |world: &mut World| {
        let second = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
            .map(|(entity, _)| entity);
        if let Some(entity) = second {
            world.entity_mut(entity).insert(SelectedVirtualMarker);
        }
        second.is_some()
    };
    empty_the_second_with(&mut harness, &mut select_second);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
}

#[test]
fn test_a_workspace_made_empty_stays() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(1);
    harness.advance(std::time::Duration::from_millis(100));
    // Viewing a number past the last makes it, empty, and shows it; viewing
    // the first again leaves it to the existing reap, which takes it then.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::View {
            workspace: 2,
            snap: true,
            space: None,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_the_first_workspace_emptied_behind_the_active_one_is_reaped() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move window 1 to workspace 2 and follow it, leaving window 0 on hidden workspace 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Closing the last window on hidden workspace 1 reaps workspace 1 right away.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_the_first_workspace_emptied_is_reaped_and_the_rest_close_up() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move window 1 to workspace 2 and follow it, leaving window 0 on hidden workspace 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Closing the last window on hidden workspace 1 reaps it and closes workspace 2 up to 1.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_only_the_next_workspace_number_is_made_when_renumbered() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(1);
    harness.advance(std::time::Duration::from_millis(100));
    for index in [6, 2] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualNumber(index)),
        });
        harness.advance(std::time::Duration::from_millis(300));
        assert_eq!(workspace_numbers(harness.world()), vec![1]);
    }
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualNumber(1)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_turning_renumbering_on_closes_the_gaps_there_are() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    empty_the_second(&mut harness);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 3]);

    harness.world().insert_resource(renumbering());
    harness.advance(std::time::Duration::from_millis(100));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_virtual_move_north_and_first_follow_existing_rows_without_row_zero() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move both windows to workspace 2 so workspace 1 is reaped, leaving only [2].
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);

    // On a lone workspace 2, North and First must be no-ops rather than spawning workspace 1.
    for dir in [Direction::North, Direction::First] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualMove(dir, MoveFocus::Follow)),
        });
        harness.advance(std::time::Duration::from_millis(200));
        assert_eq!(workspace_numbers(harness.world()), vec![2]);
        let state = extract_query_state(harness.world()).expect("query state extraction");
        assert_eq!(state.active.virtual_workspace_number, Some(2));
    }

    // Create workspace 4 with a gap at 3, then VirtualMove(North) crosses the gap to 2.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2, 4]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::North, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));

    // Create workspace 4 again, then VirtualMove(First) lands on first existing row (2).
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2, 4]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::First, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));

    // Explicit VirtualMoveNumber(0) still recreates workspace 1 on demand.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(0, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_virtual_move_north_and_first_follow_renumbered_rows() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move both windows to workspace 2 so workspace 1 is reaped and 2 closes up to 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);

    // On a lone workspace 1, North and First are no-ops.
    for dir in [Direction::North, Direction::First] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualMove(dir, MoveFocus::Follow)),
        });
        harness.advance(std::time::Duration::from_millis(200));
        assert_eq!(workspace_numbers(harness.world()), vec![1]);
        let state = extract_query_state(harness.world()).expect("query state extraction");
        assert_eq!(state.active.virtual_workspace_number, Some(1));
    }

    // Skipping past the next number does nothing.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);

    // Creating workspace 2 (the next number) works, and North/First return to 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::North, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::First, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

fn after_command(
    harness: &mut crate::tests::harness::TestHarness,
    operation: crate::commands::Operation,
) -> Boards {
    harness.world().write_message(Event::Command {
        command: crate::commands::Command::Window(operation),
    });
    harness.advance(std::time::Duration::from_secs(1));
    boards(harness)
}

#[test]
fn test_a_workspace_made_by_number_goes_on_its_spaces_display() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(&mut harness, crate::commands::Operation::VirtualNumber(1)),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_made_by_moving_south_goes_on_its_spaces_display() {
    use crate::commands::{Direction, Operation};

    let config: Config = (
        crate::config::MainOptions {
            animation_speed: Some(15.0),
            create_virtual_workspace_automatically: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = focus_crossing_to_the_test_display(config);
    assert_eq!(
        after_command(&mut harness, Operation::Virtual(Direction::South)),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_added_goes_on_its_spaces_display() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(&mut harness, crate::commands::Operation::VirtualAdd),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_made_by_sending_a_window_goes_on_its_spaces_display() {
    use crate::commands::{MoveFocus, Operation};

    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(
            &mut harness,
            Operation::VirtualMoveNumber(1, MoveFocus::Stay)
        ),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, true, vec![vec![1]]), (2, false, vec![vec![0]])]
            ),
            monitor_boards(),
        ]
    );
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0]]);
}

#[test]
fn test_a_new_space_starts_on_the_display_that_lists_it() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    let space = TEST_WORKSPACE_ID + 100;
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, space],
    );
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: space });
    harness.advance(std::time::Duration::from_millis(100));

    let world = harness.world();
    let displays: Vec<(Entity, u32)> = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect();
    let on = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == space)
        .and_then(|(_, parent)| {
            displays
                .iter()
                .find(|(entity, _)| *entity == parent.parent())
                .map(|(_, id)| *id)
        });
    assert_eq!(on, Some(TEST_DISPLAY_ID));
}

#[test]
fn test_a_workspace_a_window_stays_out_of_is_left_out_of_sight() {
    use crate::commands::{MoveFocus, Operation};
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(100));
    after_command(
        &mut harness,
        Operation::VirtualMoveNumber(1, MoveFocus::Stay),
    );
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(std::time::Duration::from_secs(1));
    assert_eq!(
        (
            back_to_the_test_display(&mut harness),
            active_row(&mut harness)
        ),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 1))
        )
    );
}

/// With the test display focused, the monitor's `shown` row must be the one
/// it actually shows (its third workspace), not its lowest-numbered one: the
/// bug this guards against picked the latter because every parked row's
/// windows kept a sliver of overlap and answered the old geometry guess
/// `true` too.
#[test]
fn test_query_state_shown_follows_the_display_not_the_lowest_number() {
    use crate::tests::EXT_WORKSPACE_ID;

    let mut harness = focus_on_the_monitor();
    let state = extract_query_state(harness.world()).expect("query state extraction");

    let row = |space, number| {
        state
            .virtual_workspaces
            .iter()
            .find(|workspace| workspace.native_workspace_id == space && workspace.number == number)
            .unwrap_or_else(|| panic!("workspace {space}/{number} missing from query state"))
    };

    assert!(!row(EXT_WORKSPACE_ID, 1).shown, "parked, not shown");
    assert!(!row(EXT_WORKSPACE_ID, 2).shown, "parked, not shown");
    assert!(row(EXT_WORKSPACE_ID, 3).shown, "the monitor's own view");
    assert!(
        row(EXT_WORKSPACE_ID, 3).active,
        "and the OS-focused display"
    );

    // The test display has no OS focus, so its workspace can't be `active`,
    // but it is still the one showing there, and `shown` must say so.
    assert!(row(TEST_WORKSPACE_ID, 1).shown);
    assert!(!row(TEST_WORKSPACE_ID, 1).active);
    assert!(!row(TEST_WORKSPACE_ID, 2).shown);
}

#[test]
fn test_reap_emptied_reaps_strip_populated_before_reaping_enabled() {
    use crate::tests::harness::TestHarness;

    // Populate two workspaces while reap_empty_workspaces is off, then switch
    // to workspace 2, enable reaping via config update, and empty workspace 1.
    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(&mut harness, vec![place(1, 2, None, None), view(None, 2)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    *harness.world().resource_mut::<Config>() = reaping(true);
    harness.app.update();

    // Closing window 0 on parked workspace 1 (populated before reaping was on)
    // must reap workspace 1 immediately via HadWindows.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
}

#[test]
fn test_virtual_move_south_crosses_gap_without_auto_create() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    // Create workspace 4 with a gap at 2..=3, staying on workspace 1.
    apply_layout(&mut harness, vec![place(1, 4, None, None)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 4]);

    // Moving sole remaining window on workspace 1 South crosses the gap to 4
    // rather than creating workspace 2 in the gap.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::South, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 4]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(4));
}

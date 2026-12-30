use std::time::Duration;

use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;

use crate::commands::{Command, Direction, MouseMove, MoveFocus, Operation};
use crate::config::{Config, MainOptions};
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::{ActiveWorkspaceMarker, DockPosition, FocusedMarker, Timeout};
use crate::events::Event;
use crate::manager::{Display, Origin, Size, Window};
use crate::platform::WinID;
use crate::{
    assert_focused, assert_not_on_workspace, assert_on_workspace, assert_window_at,
    assert_window_size,
};

use super::*;

#[test]
fn test_multi_display_lifecycle() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
        Event::DisplayAdded {
            display_id: TEST_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(1, |world, state| {
            assert!(
                world
                    .query::<&Display>()
                    .iter(world)
                    .any(|display| display.id() == TEST_DISPLAY_ID)
            );
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(2, |world, mut state| {
            assert!(
                world
                    .query::<&Display>()
                    .iter(world)
                    .all(|display| display.id() != TEST_DISPLAY_ID),
                "display should be despawned"
            );

            let workspace_entity = {
                world
                    .query::<(Entity, &LayoutStrip)>()
                    .iter(world)
                    .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                    .expect("the workspace should survive")
                    .0
            };
            let workspace = world.entity(workspace_entity);
            assert!(
                workspace.get::<Timeout>().is_some(),
                "orphaned workspace should have a timeout"
            );
            assert!(
                workspace.get::<ChildOf>().is_none(),
                "orphaned workspace should have no parent"
            );
            state.add_display(
                TEST_DISPLAY_ID,
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
                vec![TEST_WORKSPACE_ID],
            );
        })
        .on_iteration(3, |world, _state| {
            let new_display_entity = world
                .query::<(Entity, &Display)>()
                .iter(world)
                .find(|(_, display)| display.id() == TEST_DISPLAY_ID)
                .expect("display should be spawned again")
                .0;

            let workspace_entity = {
                world
                    .query::<(Entity, &LayoutStrip)>()
                    .iter(world)
                    .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                    .expect("the workspace should survive")
                    .0
            };
            let workspace = world.entity(workspace_entity);
            assert!(
                workspace.get::<Timeout>().is_none(),
                "re-parented workspace should no longer have a timeout"
            );
            let child_of: &ChildOf = workspace
                .get::<ChildOf>()
                .expect("re-parented workspace should have a parent");
            assert_eq!(
                child_of.parent(),
                new_display_entity,
                "workspace should be child of the new display"
            );
        })
        .run(commands);
}

#[test]
fn test_multi_workspace_orphaning() {
    let mut commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
    ];
    commands.extend((0..6).map(|_| Event::Command {
        command: Command::PrintState,
    }));

    let workspaces = vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1];
    let harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            workspaces,
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    harness
        .on_iteration(1, |world, state| {
            let display_entity = world
                .query::<(Entity, &Display)>()
                .iter(world)
                .find(|(_, display)| display.id() == TEST_DISPLAY_ID)
                .expect("the source display should exist")
                .0;

            let workspace_entities = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .filter_map(|(entity, strip)| (strip.id() != EXT_WORKSPACE_ID).then_some(entity))
                .collect::<Vec<_>>();
            assert_eq!(workspace_entities.len(), 2, "should have two workspaces");

            for &ws in &workspace_entities {
                let child_of: &ChildOf = world
                    .entity(ws)
                    .get::<ChildOf>()
                    .expect("workspace should have parent");
                assert_eq!(child_of.parent(), display_entity);
            }
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(8, |world, _state| {
            let workspace_entities = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .filter_map(|(entity, strip)| (strip.id() != EXT_WORKSPACE_ID).then_some(entity))
                .collect::<Vec<_>>();
            for &ws in &workspace_entities {
                let entity: EntityRef = world.entity(ws);
                assert!(
                    entity.get::<Timeout>().is_some(),
                    "each workspace should have a timeout"
                );
                assert!(
                    entity.get::<ChildOf>().is_none(),
                    "each workspace should have no parent"
                );
            }
        })
        .run(commands);
}

#[test]
fn test_multi_display_no_height_crosstalk() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, ext_frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 200, frame);

    let ext_usable_height = EXT_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayChanged,
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, _state| {
            assert_window_size!(world, 100, TEST_WINDOW_WIDTH, ext_usable_height);
        })
        .on_iteration(2, |world, _state| {
            use crate::ecs::ActiveWorkspaceMarker;
            let mut strip_query =
                world.query_filtered::<&mut LayoutStrip, Without<ActiveWorkspaceMarker>>();
            for mut strip in strip_query.iter_mut(world) {
                strip.set_changed();
            }
        })
        .on_iteration(4, move |world, _state| {
            assert_window_size!(world, 100, TEST_WINDOW_WIDTH, ext_usable_height);
        })
        .run(commands);
}

#[test]
fn test_next_display_inserts_into_target_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .on_iteration(1, move |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, move |world, _state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(commands);
}

/// Moving a window to another display resizes it to the new display a moment
/// later. A Center pressed before that resize must still leave the window
/// centered once the resize lands.
#[test]
fn test_center_right_after_next_display_survives_the_delayed_resize() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(8.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH / 2, 700);
        });
    for id in [1, 2] {
        harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, -EXT_DISPLAY_HEIGHT, 800, -100);
        });
    }
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(20));
    // macOS reports the window on the other display's Space and that display
    // as active once the move lands.
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Center),
    });
    harness.advance(Duration::from_secs(3));

    // Half of the 1024 px display is half of the 1920 px display.
    let width = EXT_DISPLAY_WIDTH / 2;
    let left = (EXT_DISPLAY_WIDTH - width) / 2;
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        (frame.min.x, frame.max.x),
        (left, left + width),
        "the window must stay centered after the delayed resize, got {frame:?}"
    );
}

#[test]
fn test_layout_op_place_carries_the_tabbed_column_without_following() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Stack {
                window: 2,
                onto: 1,
                tabs: true,
            },
            LayoutOp::Focus(0),
        ]),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let first = find_window_entity(1, world);
    let second = find_window_entity(2, world);
    let active_tab = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap()
        .active_tab(first)
        .unwrap();
    assert_focused!(world, 0);

    // The target is addressed by its Space and may still be unfocused.
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    let moved = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == EXT_WORKSPACE_ID)
        .unwrap();
    assert_eq!(moved.index_of(first).unwrap(), 0);
    assert_eq!(moved.index_of(second).unwrap(), 0);
    assert_eq!(moved.active_tab(first), Some(active_tab));
    assert_not_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 2, TEST_WORKSPACE_ID);
    assert_focused!(world, 0);
    assert!(world.get::<Window>(active_tab).unwrap().frame().min.x >= TEST_DISPLAY_WIDTH);
}

#[test]
fn test_layout_op_unstack_then_place_moves_only_one_window() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: 2,
            onto: 1,
            tabs: false,
        }]),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let first = find_window_entity(1, world);
    let second = find_window_entity(2, world);
    let source = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    assert_eq!(
        source.index_of(first).unwrap(),
        source.index_of(second).unwrap()
    );

    world.write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Unstack(2),
            LayoutOp::Place {
                window: 2,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: Some(0),
                onto: None,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 1, EXT_WORKSPACE_ID);
    assert_on_workspace!(world, 2, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 2, TEST_WORKSPACE_ID);
    let frame = world.get::<Window>(second).unwrap().frame();
    assert!(frame.min.y < 0);
    assert_eq!(
        frame.width(),
        TEST_WINDOW_WIDTH * EXT_DISPLAY_WIDTH / TEST_DISPLAY_WIDTH
    );
}

#[test]
fn test_layout_op_place_leaves_the_column_when_native_space_is_inactive() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1],
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID, EXT_WORKSPACE_ID + 1],
        );
    harness.advance(Duration::from_millis(500));
    for inactive_space in [TEST_WORKSPACE_ID + 1, EXT_WORKSPACE_ID + 1] {
        let world = harness.world();
        assert!(
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.id() == inactive_space)
        );
        world.write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::Place {
                window: 0,
                space: inactive_space,
                workspace: 1,
                index: Some(0),
                onto: None,
            }]),
        });
        harness.advance(Duration::from_millis(900));
        let world = harness.world();
        assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        assert_not_on_workspace!(world, 0, inactive_space);
    }
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, TEST_WORKSPACE_ID + 1, false);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
}

#[test]
fn test_layout_op_place_parks_an_unselected_workspace_on_either_display() {
    use crate::types::windowset::LayoutOp;

    for (space, parked_x) in [
        (TEST_WORKSPACE_ID, TEST_DISPLAY_WIDTH),
        (EXT_WORKSPACE_ID, TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH),
    ] {
        let config = Config::try_from("default_workspaces = 2\n").unwrap();
        let mut harness = TestHarness::new()
            .with_config(config)
            .with_windows(2)
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(
                    TEST_DISPLAY_WIDTH,
                    0,
                    TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                    EXT_DISPLAY_HEIGHT,
                ),
                vec![EXT_WORKSPACE_ID],
            );
        harness.advance(Duration::from_millis(500));
        for (window, index) in [(0, 0), (1, 1)] {
            let world = harness.world();
            world.write_message(Event::Command {
                command: Command::Layout(vec![LayoutOp::Focus(window)]),
            });
            harness.advance(Duration::from_millis(250));
            assert_focused!(harness.world(), window);
            harness.world().write_message(Event::Command {
                command: Command::Layout(vec![LayoutOp::Place {
                    window,
                    space,
                    workspace: 2,
                    index: Some(index),
                    onto: None,
                }]),
            });
            harness.advance(Duration::from_millis(900));
            let world = harness.world();
            let entity = find_window_entity(window, world);
            let mut strips = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            assert!(strips.iter(world).any(|(strip, active)| active
                && strip.id() == TEST_WORKSPACE_ID
                && strip.virtual_index == 0));
            assert!(strips.iter(world).any(|(strip, active)| !active
                && strip.id() == space
                && strip.virtual_index == 1
                && strip.contains(entity)));
            let frame = world.get::<Window>(entity).unwrap().frame();
            assert!(
                frame.min.x >= parked_x - PARKED_STRIP_SLIVER,
                "hidden window frame: {frame:?}"
            );
            if index == 0 {
                assert_focused!(world, 1);
            } else {
                assert!(
                    world
                        .query_filtered::<Entity, With<FocusedMarker>>()
                        .iter(world)
                        .next()
                        .is_none()
                );
            }
        }
    }
}

#[test]
fn test_layout_op_place_left_of_focus_keeps_the_focused_window_stationary() {
    use crate::types::windowset::LayoutOp;

    let config = Config::try_from("default_workspaces = 2\n").unwrap();
    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 4);
    let focused = find_window_entity(4, world);
    let left = find_window_entity(3, world);
    let strip = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .unwrap();
    assert!(strip.index_of(left).unwrap() < strip.index_of(focused).unwrap());
    let x = world.get::<Window>(focused).unwrap().frame().min.x;
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 3,
            space: TEST_WORKSPACE_ID,
            workspace: 2,
            index: Some(0),
            onto: None,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 4);
    assert_eq!(world.get::<Window>(focused).unwrap().frame().min.x, x);
    assert!(
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.virtual_index == 1 && strip.contains(left))
    );
}

#[test]
fn test_layout_op_place_keeps_a_reordered_focused_column_visible() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(6);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 0);
    let focused = find_window_entity(0, world);
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: Some(5),
            onto: None,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    let strip = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .unwrap();
    assert_eq!(strip.index_of(focused).unwrap(), 5);
    assert_focused!(world, 0);
    let frame = world.get::<Window>(focused).unwrap().frame();
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "{frame:?}"
    );
}

#[test]
fn test_layout_op_place_rejects_a_fullscreen_strip() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let window = find_window_entity(0, world);
    let mut strips = world.query::<&mut LayoutStrip>();
    let mut source = strips
        .iter_mut(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    *source = LayoutStrip::fullscreen(TEST_WORKSPACE_ID, window);
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }]),
    });
    harness.app.update();
    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
}

#[test]
fn test_layout_op_place_batch_round_trip_preserves_width() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(600));
    let entity = find_window_entity(1, harness.world());
    let width = harness
        .world()
        .get::<Window>(entity)
        .unwrap()
        .frame()
        .width();
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 1,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: Some(0),
                onto: None,
            },
            LayoutOp::Place {
                window: 1,
                space: TEST_WORKSPACE_ID,
                workspace: 1,
                index: Some(1),
                onto: None,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_eq!(world.get::<Window>(entity).unwrap().frame().width(), width);
}

#[test]
fn test_layout_op_place_batch_does_not_focus_an_offscreen_neighbour() {
    use crate::types::windowset::LayoutOp;

    let config = Config::try_from("default_workspaces = 2\n").unwrap();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(250));
    assert_focused!(harness.world(), 0);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: TEST_WORKSPACE_ID,
                workspace: 2,
                index: Some(0),
                onto: None,
            },
            LayoutOp::Place {
                window: 1,
                space: TEST_WORKSPACE_ID,
                workspace: 2,
                index: Some(1),
                onto: None,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    let focused = world
        .query_filtered::<&Window, With<FocusedMarker>>()
        .iter(world)
        .map(|w| w.id())
        .collect::<Vec<_>>();
    assert!(
        focused.is_empty(),
        "parked windows holding focus: {focused:?}"
    );
}

#[test]
fn test_layout_op_place_batch_saves_startup_workspace_origin_once() {
    use crate::ecs::Position;
    use crate::ecs::workspace::PreviousStripPosition;
    use crate::types::windowset::LayoutOp;

    let config = Config::try_from("default_workspaces = 2\n").unwrap();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(
                TEST_DISPLAY_WIDTH,
                0,
                TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                EXT_DISPLAY_HEIGHT,
            ),
            vec![EXT_WORKSPACE_ID],
        );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(2)]),
    });
    harness.advance(Duration::from_millis(250));
    assert_focused!(harness.world(), 2);
    let world = harness.world();
    let target = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.id() == EXT_WORKSPACE_ID && strip.virtual_index == 1)
        .unwrap()
        .0;
    assert!(world.get::<PreviousStripPosition>(target).is_none());
    let original = world.get::<Position>(target).unwrap().0;
    world.write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 2,
                index: Some(0),
                onto: None,
            },
            LayoutOp::Place {
                window: 1,
                space: EXT_WORKSPACE_ID,
                workspace: 2,
                index: Some(1),
                onto: None,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let saved = harness
        .world()
        .get::<PreviousStripPosition>(target)
        .unwrap();
    assert_eq!(saved.origin, original);
}

#[test]
fn test_layout_op_place_then_set_width_keeps_the_requested_width() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(250));
    assert_focused!(harness.world(), 0);
    let neighbour_entity = find_window_entity(1, harness.world());
    let neighbour_width = harness
        .world()
        .get::<Window>(neighbour_entity)
        .unwrap()
        .frame()
        .width();

    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: Some(0),
                onto: None,
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.5,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    assert_focused!(world, 1);
    let placed_entity = find_window_entity(0, world);
    assert_eq!(
        world.get::<Window>(placed_entity).unwrap().frame().width(),
        EXT_DISPLAY_WIDTH / 2,
        "delayed cross-display resize must not overwrite SetWidth from the same batch"
    );
    assert_eq!(
        world
            .get::<Window>(neighbour_entity)
            .unwrap()
            .frame()
            .width(),
        neighbour_width,
        "SetWidth after moving the focused window must not resize its remaining neighbour"
    );
}

/// A window macOS filled covers its display and ignores the edge padding, so
/// it is wider than the tiled viewport. Moved to another display, it fits
/// that display's viewport instead of keeping the extra width past its edge.
#[test]
fn test_next_display_fits_a_filled_window_to_the_target_viewport() {
    const PADDING: u16 = 40;
    let config: Config = (
        MainOptions {
            padding_left: Some(PADDING),
            padding_right: Some(PADDING),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness
        .mock_state
        .os_move_window(0, Origin::new(0, TEST_MENUBAR_HEIGHT));
    harness.mock_state.os_resize_window(
        0,
        Size::new(
            TEST_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT,
        ),
    );
    harness.advance(Duration::from_secs(1));

    harness.run(vec![Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    }]);
    harness.advance(Duration::from_secs(1));

    let padding = i32::from(PADDING);
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        (frame.min.x, frame.max.x),
        (padding, EXT_DISPLAY_WIDTH - padding),
        "the filled window must fit the target viewport, got {frame:?}"
    );
}

#[test]
fn test_send_next_display_stays_on_source() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 101, frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 100, frame);

    let commands = vec![
        Event::MenuOpened { window_id: 101 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToNextDisplay(MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, _state| {
            assert_on_workspace!(world, 100, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, move |world, state| {
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 100, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .run(commands);
}

#[test]
fn test_mouse_to_next_display() {
    let commands = vec![
        Event::MenuOpened { window_id: 101 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let display_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);

    // harness
    //     .mock_state
    //     .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 101, frame);
    // harness
    //     .mock_state
    //     .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 100, frame);
    TestHarness::new()
        .with_display(EXT_DISPLAY_ID, display_bounds, vec![EXT_WORKSPACE_ID])
        .with_window(100, |data| {
            data.pid = TEST_PROCESS_ID;
            data.workspace_id = TEST_WORKSPACE_ID;
            data.frame = frame;
        })
        .on_iteration(1, move |world, state| {
            let entity = find_window_entity(100, world);
            let window = world.get::<Window>(entity).expect("need window");
            assert_eq!(state.cursor_position(), window.frame().center());
        })
        .on_iteration(3, move |world, state| {
            let mut query = world.query::<(&Display, Option<&DockPosition>)>();
            let (display, dock) = query
                .iter(world)
                .find(|display| display.0.id() == EXT_DISPLAY_ID)
                .expect("need display");
            let config = world.resource::<Config>();
            let bounds = display.actual_display_bounds(dock, config);
            assert_eq!(state.cursor_position(), bounds.center());
        })
        .run(commands);
}

/// Regression test: paneru's init pass must not drag windows that live on
/// inactive displays onto the active display. `apply_window_properties`
/// initially appends every observed window to the active strip; if the
/// layout writers run before `finish_setup` has reassigned them, they
/// cache active-display coordinates into `Position` and `commit_window_position`
/// later pushes those to macOS, moving the windows.
#[test]
fn test_init_keeps_windows_on_their_real_displays() {
    // Internal (test) display is active. Window 100 lives on the external
    // display's space, window 200 lives on the active display's space.

    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 200, ext_frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, frame);

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(0, move |world, _state| {
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 100, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 200, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 200, EXT_WORKSPACE_ID);
            // The OS frame for window 100 must stay within the external
            // display's vertical bounds (negative y); if init moved it
            // onto the active display the frame would land at y >= 0.
            assert_window_at!(world, 100, ext_origin.x, ext_origin.y);
        })
        .run(commands);
}

/// Waking from sleep (or a resolution/configuration change) with a monitor
/// gone should reconcile the ECS display set against the OS even though no
/// per-display `DisplayRemoved` flag arrives: the vanished display is removed
/// and its workspace is orphaned.
#[test]
fn test_wake_reconciles_unplugged_display() {
    let harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    // A window on the external display so its workspace strip actually exists.
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, ext_frame);

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::SystemWoke { msg: String::new() },
    ];

    harness
        .on_iteration(1, |world, state| {
            let displays = world
                .query_filtered::<Entity, With<Display>>()
                .iter(world)
                .count();
            assert_eq!(displays, 2, "should start with two displays");

            // Unplug the external display behind paneru's back — no
            // DisplayRemoved event is sent, mimicking a wake-from-sleep.
            state.remove_display(EXT_DISPLAY_ID);
        })
        .on_iteration(2, |world, _state| {
            let displays = world
                .query_filtered::<Entity, With<Display>>()
                .iter(world)
                .count();
            assert_eq!(displays, 1, "reconcile should despawn the vanished display");

            // The external display's workspace must be orphaned, not lost.
            let orphan = world
                .query::<(&LayoutStrip, Option<&ChildOf>, Has<Timeout>)>()
                .iter(world)
                .find(|(strip, _, _)| strip.id() == EXT_WORKSPACE_ID)
                .map(|(_, child, timeout)| (child.is_some(), timeout));
            let (has_parent, has_timeout) =
                orphan.expect("external workspace strip should still exist");
            assert!(!has_parent, "orphaned workspace should have no parent");
            assert!(has_timeout, "orphaned workspace should carry a timeout");
        })
        .run(commands);
}

#[test]
fn test_display_configuration_reapplies_layout_after_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();

    let new_height = TEST_DISPLAY_HEIGHT - 100;
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(120, 0, TEST_DISPLAY_WIDTH + 120, new_height),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });

    harness.advance(Duration::from_millis(200));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(display.bounds().min.x, 0, "wait for the display to settle");

    harness.advance(Duration::from_secs(1));
    let updated = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();
    assert_eq!(updated.min.x, original.min.x + 120);
    assert_eq!(updated.height(), new_height - TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_display_configuration_catches_late_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original_x = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame()
        .min
        .x;
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // The first settled scan still sees the old display configuration.
    harness.advance(Duration::from_millis(600));

    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(90, 0, TEST_DISPLAY_WIDTH + 90, TEST_DISPLAY_HEIGHT),
    );
    harness.advance(Duration::from_millis(1300));

    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(display.bounds().min.x, 90);
    assert_eq!(
        world.get::<Window>(window_entity).unwrap().frame().min.x,
        original_x + 90
    );
}

#[test]
fn test_empty_display_list_keeps_layout_and_stops_retrying_until_display_returns() {
    use crate::ecs::display::DisplayReconcileState;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // Advance past the full bounded retry schedule (350ms + 1s + 1s + 2s + 4s = 8.35s).
    harness.advance(Duration::from_secs(10));

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<Display>>()
        .single(world)
        .unwrap();
    let strip_entity = world
        .query_filtered::<Entity, With<LayoutStrip>>()
        .single(world)
        .unwrap();
    assert_eq!(
        world.get::<ChildOf>(strip_entity).unwrap().parent(),
        display_entity
    );
    let reconcile = world.resource::<DisplayReconcileState>();
    assert!(
        reconcile.is_idle(),
        "reconcile must stop polling once retries are exhausted"
    );
    assert!(
        !reconcile.is_settling(),
        "reconcile must not remain stuck in settling state while idle"
    );

    // A returning display wakes reconciliation via a display event.
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.world().write_message::<Event>(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(Duration::from_millis(600));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        100,
        "display event should wake reconciliation and apply the recovered display"
    );
}

#[test]
fn test_empty_display_list_recovers_within_slow_dock_retry_window() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // Still within the extended 8.35s backoff window (past the old 3.35s cap).
    harness.advance(Duration::from_secs(5));

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(4));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        100,
        "extended bounded retry should catch a slow dock before going idle"
    );
}

#[test]
fn test_unplug_rehomes_workspace_and_window_on_surviving_display() {
    let mut harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let frame = IRect::from_corners(
        ext_origin,
        ext_origin + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, frame);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let main = world.query::<(&Display, Entity)>().single(world).unwrap().1;
    let external_parent = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .map(|(_, child)| child.parent())
        .expect("external workspace should remain managed");
    assert_eq!(external_parent, main);
    let window_entity = find_window_entity(100, world);
    let window = world.get::<Window>(window_entity).unwrap();
    assert!(window.frame().min.y >= TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_late_space_rehome_reapplies_window_frame() {
    let mut harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(
            ext_origin,
            ext_origin + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
        ),
    );
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(Duration::from_millis(650));

    let world = harness.world();
    let orphan = world
        .query::<(&LayoutStrip, Option<&ChildOf>)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .expect("external workspace should be retained");
    assert!(orphan.1.is_none(), "workspace should await its new display");

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(1200));

    let world = harness.world();
    let external_parent = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .map(|(_, child)| child.parent())
        .expect("external workspace should be reparented");
    let main = world.query::<(&Display, Entity)>().single(world).unwrap().1;
    assert_eq!(external_parent, main);
    let window_entity = find_window_entity(100, world);
    assert!(world.get::<Window>(window_entity).unwrap().frame().min.y >= TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_wake_reapplies_window_frame_without_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();

    harness.mock_state.update_window(0, |window| {
        window.frame.min.x += 200;
        window.frame.max.x += 200;
    });
    harness
        .world()
        .write_message::<Event>(Event::SystemWoke { msg: String::new() });
    harness.advance(Duration::from_secs(1));

    let restored = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();
    assert_eq!(restored, original);
}

#[test]
fn test_vertical_swap_within_stack_stays_on_display() {
    // Regression test: with a display arranged *below* the active one, a
    // `Swap(South)` inside a stack used to swap the two windows and then
    // immediately send the focused one to the display below, because the
    // "is there anything left to swap with?" check ran against the layout
    // after the swap had already happened.
    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(
            0,
            TEST_DISPLAY_HEIGHT,
            EXT_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::South)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(4, |world, state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .on_iteration(6, |world, state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 1, EXT_WORKSPACE_ID);
            assert_eq!(
                state.active_display(),
                TEST_DISPLAY_ID,
                "swapping inside a stack must not move focus to another display"
            );
        })
        .run(commands);
}

#[test]
fn test_hidden_stack_stays_off_the_display_below() {
    // Regression test: hiding a virtual workspace parks its strip at the
    // display's bottom-right corner. Windows below the strip origin - the
    // lower members of a stack - used to land past the bottom edge entirely,
    // inside the display underneath, which macOS then adopts them onto. The
    // window came back on the wrong display once the workspace was shown
    // again.
    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(
            0,
            TEST_DISPLAY_HEIGHT,
            EXT_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(4, |world, _state| {
            // Hidden, but still parked on their own display: every window keeps
            // its origin above the top edge of the display below.
            let mut query = world.query::<&crate::manager::Window>();
            for window in query.iter(world) {
                let frame = window.frame();
                assert!(
                    frame.min.y < TEST_DISPLAY_HEIGHT,
                    "window {} parked at {:?}, inside the display below",
                    window.id(),
                    frame
                );
                assert_eq!(
                    frame.min.y,
                    TEST_DISPLAY_HEIGHT - PARKED_STRIP_SLIVER,
                    "window {} should park on the corner sliver",
                    window.id()
                );
            }
        })
        .on_iteration(6, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 1, EXT_WORKSPACE_ID);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 0, 394);
        })
        .run(commands);
}

/// Paneru's exit cleanup centers each window on its own display. A hidden
/// workspace's windows are parked at the display's bottom-right corner, so
/// their centers lie in the display below; they used to be centered there.
#[test]
fn test_exit_keeps_hidden_windows_on_their_display() {
    use bevy::ecs::system::RunSystemOnce as _;

    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(
            0,
            TEST_DISPLAY_HEIGHT,
            EXT_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );

    let commands = vec![
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            // Run just the frame-restoration system before checking the layout.
            world.write_message(AppExit::Success);
            world
                .run_system_once(crate::ecs::systems::cleanup_on_exit)
                .expect("the exit cleanup runs");
            world.resource_mut::<Messages<AppExit>>().clear();

            let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
            let mut query = world.query::<&crate::manager::Window>();
            for window in query.iter(world) {
                let frame = window.frame();
                assert!(
                    display.contains(frame.min) && display.contains(frame.max),
                    "window {} centered at {:?}, off its own display",
                    window.id(),
                    frame
                );
            }
        })
        .run(commands);
}

/// Focusing a window on another display and coming back must not re-derive the
/// strip offset on the display we left: the centering the user asked for there
/// is still what they want to see when they return.
#[test]
fn test_center_survives_display_round_trip() {
    let config: Config = (
        MainOptions {
            auto_center: Some(false),
            continuous_swipe: Some(false),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let centered = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;
    let window_x = |world: &mut World, id: WinID| -> i32 {
        let mut query = world.query::<&Window>();
        query
            .iter(world)
            .find(|window| window.id() == id)
            .expect("window not found")
            .frame()
            .min
            .x
    };

    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: center it on the main display.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: focus moves to the window on the external display.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: and back to window 0.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        })
        .on_iteration(1, move |world, state| {
            assert_eq!(window_x(world, 0), centered, "window 0 must be centered");
            state.focus_window(100);
        })
        .on_iteration(2, move |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(3, move |world, _state| {
            assert_eq!(
                window_x(world, 0),
                centered,
                "returning from another display must not undo the centering"
            );
        })
        .run(commands);
}

#[test]
fn focusing_another_display_without_switching_its_workspace_does_not_flash() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    // The focus event can arrive before the active-display notification.
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut active =
        world.query_filtered::<&LayoutStrip, With<crate::ecs::ActiveWorkspaceMarker>>();
    assert_eq!(active.single(world).unwrap().id(), EXT_WORKSPACE_ID);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "focus on another display must not flash on the original display"
    );

    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "recognizing the new display must not turn focus into a workspace popup"
    );

    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "returning to an unchanged strip must also stay quiet"
    );

    harness.mock_state.activate_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(messages.iter(world).next().is_none());
}

#[test]
fn focus_south_to_another_display_does_not_flash() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(
                0,
                TEST_DISPLAY_HEIGHT,
                EXT_DISPLAY_WIDTH,
                TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
            ),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::South)),
        },
    ]);

    let world = harness.world();
    let mut active =
        world.query_filtered::<&LayoutStrip, With<crate::ecs::ActiveWorkspaceMarker>>();
    assert_eq!(active.single(world).unwrap().id(), EXT_WORKSPACE_ID);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "focus_south across displays must not create a workspace popup"
    );
}

#[test]
fn popup_waits_until_the_destination_display_is_active() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    let target = {
        let world = harness.world();
        let display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find_map(|(entity, display)| (display.id() == EXT_DISPLAY_ID).then_some(entity))
            .expect("external display");
        world
            .spawn((
                LayoutStrip::new(EXT_WORKSPACE_ID, 1),
                crate::ecs::Position(Origin::new(0, -EXT_DISPLAY_HEIGHT)),
                ChildOf(display),
            ))
            .id()
    };

    // Workspace activation arrives while the original display is still marked active.
    harness
        .world()
        .entity_mut(target)
        .insert(crate::ecs::ActiveWorkspaceMarker);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "the popup must not render on the old display"
    );

    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).any(|message| message.0 == "2"),
        "the pending workspace change should flash after display recognition"
    );
}

/// An empty row 0 must survive its display going away. Despawning it left the
/// space renumbered from "2" — the menu bar lists only the rows that exist —
/// with no switch or reap path that recreates row 0.
#[test]
fn test_empty_baseline_row_survives_display_removal() {
    let mut commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
    ];
    commands.extend((0..6).map(|_| Event::Command {
        command: Command::PrintState,
    }));
    commands.push(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });

    TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .on_iteration(0, |world, state| {
            let strips = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
                .map(|strip| strip.virtual_index)
                .collect::<Vec<_>>();
            assert_eq!(strips, vec![0], "the space starts with an empty row 0");
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(7, |world, mut state| {
            let entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("empty row 0 should be orphaned, not despawned")
                .0;
            assert!(
                world.entity(entity).get::<Timeout>().is_some(),
                "orphaned row 0 should carry a timeout"
            );
            state.add_display(
                TEST_DISPLAY_ID,
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
                vec![TEST_WORKSPACE_ID],
            );
        })
        .on_iteration(8, |world, _state| {
            let entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("row 0 should still exist after the display returns")
                .0;
            assert!(
                world.entity(entity).get::<ChildOf>().is_some(),
                "row 0 should be re-parented to the returning display"
            );
        })
        .run(commands);
}

#[test]
fn test_fix_window_size_on_focus_only_after_display_change() {
    use crate::ecs::{Bounds, VerifyWindowSize};

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::DisplayChanged,
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |_world, state| {
            // Silently change window 1's OS width without emitting WindowResized.
            state.update_window(1, |window| {
                window.frame.max.x = window.frame.min.x + 600;
            });
        })
        .on_iteration(1, |world, _state| {
            let win1 = find_window_entity(1, world);
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                TEST_WINDOW_WIDTH,
                "ordinary focus changes must not poll AX to re-read window size"
            );
            assert!(world.get::<VerifyWindowSize>(win1).is_none());
        })
        .on_iteration(2, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            assert!(
                world.get::<VerifyWindowSize>(win0).is_some()
                    && world.get::<VerifyWindowSize>(win1).is_some(),
                "DisplayChanged only attaches VerifyWindowSize without immediately polling AX"
            );
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                TEST_WINDOW_WIDTH,
                "already-focused window is not re-read until it next gains focus"
            );
        })
        .on_iteration(3, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            assert!(
                world.get::<VerifyWindowSize>(win0).is_none(),
                "focusing window 0 consumes its VerifyWindowSize marker"
            );
            assert!(
                world.get::<VerifyWindowSize>(win1).is_some(),
                "window 1 keeps VerifyWindowSize until it gains focus"
            );
        })
        .on_iteration(4, |world, _state| {
            let win1 = find_window_entity(1, world);
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                600,
                "focusing window 1 with VerifyWindowSize refreshes its Bounds from AX"
            );
            assert!(
                world.get::<VerifyWindowSize>(win1).is_none(),
                "window 1's VerifyWindowSize marker is removed after checking"
            );
        })
        .run(commands);
}

#[test]
fn test_attach_display_moves_virtual_workspace_together() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::DisplayAdded {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(4);
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(5, |world, mut state| {
            // Before attaching EXT_DISPLAY_ID: [0, 1] on v0, [2, 3] on v1.
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let win3 = find_window_entity(3, world);

            let v0 = world
                .query::<&LayoutStrip>()
                .iter(world)
                .find(|s| s.id() == TEST_WORKSPACE_ID && s.virtual_index == 0)
                .expect("v0 on TEST_WORKSPACE_ID");
            assert_eq!(v0.all_windows(), vec![win0, win1]);

            let v1 = world
                .query::<&LayoutStrip>()
                .iter(world)
                .find(|s| s.id() == TEST_WORKSPACE_ID && s.virtual_index == 1)
                .expect("v1 on TEST_WORKSPACE_ID");
            assert_eq!(v1.all_windows(), vec![win2, win3]);

            // Attach EXT_DISPLAY_ID and report both windows 2 and 3 on EXT_WORKSPACE_ID.
            state.add_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            );
            state.update_window(2, |w| w.workspace_id = EXT_WORKSPACE_ID);
            state.update_window(3, |w| w.workspace_id = EXT_WORKSPACE_ID);
        })
        .on_iteration(6, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let win3 = find_window_entity(3, world);

            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                main_strips,
                vec![(0, vec![win0, win1])],
                "source display should only have v0 with [0, 1] after v1 moved away"
            );

            let ext_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                ext_strips,
                vec![(0, vec![win2, win3])],
                "new display should receive [2, 3] together in its first virtual workspace v0"
            );
        })
        .run(commands);
}

#[test]
fn test_attach_display_only_moves_windows_reported_by_os() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::DisplayAdded {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(4);
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(5, |_world, mut state| {
            // Attach EXT_DISPLAY_ID, but macOS only reports window 2 (not 3) on EXT_WORKSPACE_ID.
            state.add_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            );
            state.update_window(2, |w| w.workspace_id = EXT_WORKSPACE_ID);
        })
        .on_iteration(6, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let win3 = find_window_entity(3, world);

            let mut main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            main_strips.sort_by_key(|(idx, _)| *idx);
            assert_eq!(
                main_strips,
                vec![(0, vec![win0, win1]), (1, vec![win3])],
                "window 3 was not reported on the new display and must stay on v1 of main display"
            );

            let ext_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                ext_strips,
                vec![(0, vec![win2])],
                "only window 2 should move to the new display"
            );
        })
        .run(commands);
}

#[test]
fn test_attach_display_compacts_emptied_first_virtual_workspace() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::DisplayAdded {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(4);
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(5, |_world, mut state| {
            // Attach EXT_DISPLAY_ID and move [0, 1] from v0 of TEST_WORKSPACE_ID to EXT_WORKSPACE_ID.
            state.add_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            );
            state.update_window(0, |w| w.workspace_id = EXT_WORKSPACE_ID);
            state.update_window(1, |w| w.workspace_id = EXT_WORKSPACE_ID);
        })
        .on_iteration(6, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let win3 = find_window_entity(3, world);

            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                main_strips,
                vec![(0, vec![win2, win3])],
                "emptied v0 on source display must be removed and v1 compacted to v0"
            );

            let ext_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(ext_strips, vec![(0, vec![win0, win1])]);
        })
        .run(commands);
}

#[test]
fn test_remove_display_appends_strip_as_next_virtual_workspace() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |_world, state| {
            // Unplug EXT_DISPLAY_ID; macOS moves windows 100 and 101 to TEST_WORKSPACE_ID.
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(1, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);

            let mut main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            main_strips.sort_by_key(|(idx, _)| *idx);
            assert_eq!(
                main_strips,
                vec![(0, vec![win0, win1]), (1, vec![win100, win101])],
                "windows from removed display must become the next virtual workspace (v1) on surviving display, not merged into v0"
            );

            let leftover_ext = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .count();
            assert_eq!(
                leftover_ext, 0,
                "emptied orphan strip from removed display should be despawned"
            );
        })
        .run(commands);
}

#[test]
fn test_remove_display_populates_empty_first_workspace_on_surviving_display() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |_world, state| {
            // TEST_WORKSPACE_ID has no windows (empty v0); EXT_DISPLAY_ID has [100, 101].
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(1, |world, _state| {
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);

            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                main_strips,
                vec![(0, vec![win100, win101])],
                "surviving display with empty v0 must have no empty first workspace after receiving strip from removed display"
            );
        })
        .run(commands);
}

#[test]
fn test_mouse_to_next_display_preserves_selected_virtual_workspace() {
    use crate::assert_focused;
    use crate::commands::{Direction, MoveFocus, Operation};
    use crate::ecs::{ActiveWorkspaceMarker, SelectedVirtualMarker};
    use bevy::ecs::query::Has;

    let config = Config::try_from("default_workspaces = 3\n").unwrap();
    let display_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        // Move window 100 to VW 2 (virtual_index 1) while staying on VW 1 (virtual_index 0) with window 101.
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        // Switch to VW 2 (virtual_index 1) and back to VW 1 (virtual_index 0) on the primary display.
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::South)),
        },
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::North)),
        },
        // Move mouse/focus to the secondary display.
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        },
        // Move mouse/focus back to the primary display: must land on VW 1 (window 101), not VW 2 (window 100).
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, display_bounds, vec![EXT_WORKSPACE_ID])
        .with_workspace_window(100, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(200, EXT_WORKSPACE_ID, |data| {
            data.frame = IRect::from_corners(
                Origin::new(0, -EXT_DISPLAY_HEIGHT),
                Origin::new(TEST_WINDOW_WIDTH, -EXT_DISPLAY_HEIGHT + TEST_WINDOW_HEIGHT),
            );
        })
        .on_iteration(3, |world, _state| {
            let selected_primary: Vec<u32> = world
                .query::<(&LayoutStrip, Has<SelectedVirtualMarker>)>()
                .iter(world)
                .filter_map(|(s, sel)| {
                    (s.id() == TEST_WORKSPACE_ID && sel).then_some(s.virtual_index)
                })
                .collect();
            assert_eq!(
                selected_primary,
                vec![0],
                "VW 1 must remain selected on primary display"
            );
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 200);
        })
        .on_iteration(5, |world, _state| {
            assert_focused!(world, 101);
            let active_virtual: Option<u32> = world
                .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
                .iter(world)
                .next()
                .map(|s| s.virtual_index);
            assert_eq!(
                active_virtual,
                Some(0),
                "returning to primary display must keep VW 1 active"
            );
        })
        .run(commands);
}

#[test]
fn test_horizontal_mouse_warp_also_warps_a_drag() {
    let config: Config = (
        MainOptions {
            horizontal_mouse_warp: Some(1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let above = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    let approach = objc2_core_foundation::CGPoint {
        x: f64::from(TEST_DISPLAY_WIDTH - 20),
        y: f64::from(TEST_DISPLAY_HEIGHT / 2),
    };
    let edge = objc2_core_foundation::CGPoint {
        x: f64::from(TEST_DISPLAY_WIDTH - 1),
        y: f64::from(TEST_DISPLAY_HEIGHT / 2),
    };
    let modifiers = crate::platform::Modifiers::empty();
    for (first, second) in [
        (
            Event::MouseMoved {
                point: approach,
                modifiers,
            },
            Event::MouseMoved {
                point: edge,
                modifiers,
            },
        ),
        (
            Event::MouseDragged {
                button: crate::events::MouseButton::Left,
                point: approach,
                modifiers,
            },
            Event::MouseDragged {
                button: crate::events::MouseButton::Left,
                point: edge,
                modifiers,
            },
        ),
    ] {
        let label = format!("{second:?}");
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ];
        TestHarness::new()
            .with_config(config.clone())
            .with_windows(1)
            .with_display(EXT_DISPLAY_ID, above, vec![EXT_WORKSPACE_ID])
            .on_iteration(1, move |world, _state| {
                world.write_message(first.clone());
                world.write_message(second.clone());
            })
            .on_iteration(2, move |_world, state| {
                let cursor = state.cursor_position();
                assert!(
                    above.contains(cursor),
                    "{label} at the right edge left the pointer at {cursor:?}"
                );
            })
            .run(commands);
    }
}

/// A window's width is kept as a share of its own display, not of the one
/// with focus: 400 wide on the 1920 monitor is 400/1920 of it, though the
/// laptop has focus.
#[test]
fn test_a_window_keeps_its_share_of_its_own_display() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(ext_origin, ext_origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        200,
        IRect::from_corners(Origin::new(0, 0), Size::new(0, 0) + size),
    );

    let commands = vec![
        Event::MenuOpened { window_id: 200 },
        Event::MenuOpened { window_id: 200 },
        Event::MenuOpened { window_id: 200 },
    ];
    harness
        .on_iteration(2, |world, _state| {
            let ratio = crate::tests::harness::width_share(100, world);
            let expected = f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH);
            assert!(
                (ratio - expected).abs() < 0.001,
                "400 of the monitor's 1920 is a share of {expected}, not {ratio}"
            );
        })
        .run(commands);
}

/// Unplugs `EXT_DISPLAY_ID`, which holds window 100, after focusing window 100
/// (`focus_removed` is true) or window 0 on the surviving display. macOS moves
/// window 100 to the surviving display, where it becomes a second row.
fn remove_display_holding_window_100(
    focus_removed: bool,
    verify: impl FnMut(&mut World, MockState) + 'static,
) {
    let focused = if focus_removed { 100 } else { 0 };
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: focused },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(0, move |_world, state| {
            if focus_removed {
                state.activate_display(EXT_DISPLAY_ID);
            }
            state.set_focused_window(focused);
        })
        .on_iteration(1, move |world, state| {
            crate::assert_focused!(world, focused);
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(2, verify)
        .run(commands);
}

/// Each row on the surviving display, in `virtual_index` order: its windows,
/// and whether it is active, selected, and parked.
fn surviving_rows(world: &mut World) -> Vec<(Vec<WinID>, bool, bool, bool)> {
    use crate::ecs::workspace::PreviousStripPosition;
    use crate::ecs::{ActiveWorkspaceMarker, SelectedVirtualMarker};

    let ids: std::collections::HashMap<Entity, WinID> = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect();
    let mut rows: Vec<_> = world
        .query::<(
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
            Has<PreviousStripPosition>,
        )>()
        .iter(world)
        .filter(|(strip, ..)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, active, selected, parked)| {
            (
                strip.virtual_index,
                strip.all_windows().iter().map(|e| ids[e]).collect(),
                active,
                selected,
                parked,
            )
        })
        .collect();
    rows.sort_by_key(|(index, ..)| *index);
    rows.into_iter()
        .map(|(_, windows, active, selected, parked)| (windows, active, selected, parked))
        .collect()
}

#[test]
fn test_remove_focused_display_shows_the_focused_window() {
    remove_display_holding_window_100(true, |world, state| {
        crate::assert_focused!(world, 100);
        let focused = state.create_window(100).frame();
        for id in [0, 1] {
            let frame = state.create_window(id).frame();
            assert!(
                frame.intersect(focused).is_empty(),
                "window {id} at {frame:?} overlaps the focused window at {focused:?}"
            );
        }
        let expected_width = crate::util::round_px(
            f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH)
                * f64::from(TEST_DISPLAY_WIDTH),
        );
        assert_eq!(
            focused,
            IRect::new(0, TEST_MENUBAR_HEIGHT, expected_width, TEST_DISPLAY_HEIGHT),
            "the focused window takes the first slot of the shown row at its preserved width share"
        );
    });
}

/// Unplugging a smaller focused display must still commit growing width-ratio
/// resizes on the tick `ActiveDisplayMarker` is transitioning.
#[test]
fn test_remove_smaller_focused_display_grows_migrated_window() {
    const SMALL_WIDTH: i32 = 640;
    const SMALL_HEIGHT: i32 = 480;
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: 100 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -SMALL_HEIGHT, SMALL_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(0, |_world, state| {
            state.activate_display(EXT_DISPLAY_ID);
            state.set_focused_window(100);
        })
        .on_iteration(1, |world, state| {
            crate::assert_focused!(world, 100);
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(2, |world, state| {
            let expected_width = crate::util::round_px(
                f64::from(TEST_WINDOW_WIDTH) / f64::from(SMALL_WIDTH)
                    * f64::from(TEST_DISPLAY_WIDTH),
            );
            assert_hotplug_window_width(world, 100, expected_width);
            assert_eq!(
                state.create_window(100).frame(),
                IRect::new(0, TEST_MENUBAR_HEIGHT, expected_width, TEST_DISPLAY_HEIGHT)
            );
        })
        .run(commands);
}

#[test]
fn test_remove_unfocused_display_keeps_the_shown_row() {
    remove_display_holding_window_100(false, |world, state| {
        crate::assert_focused!(world, 0);
        assert_eq!(
            surviving_rows(world),
            vec![
                (vec![0, 1], true, true, false),
                (vec![100], false, false, true)
            ],
        );
        let parked_y = TEST_DISPLAY_HEIGHT - PARKED_STRIP_SLIVER;
        assert_eq!(state.create_window(100).frame().min.y, parked_y);
        assert!(state.create_window(0).frame().min.y < parked_y);
    });
}

#[test]
fn test_remove_display_keeps_windows_whose_space_is_destroyed() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |world, state| {
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
            world.write_message(Event::SpaceDestroyed {
                space_id: EXT_WORKSPACE_ID,
            });
        })
        .on_iteration(1, |world, _state| {
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);
            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert!(
                main_strips
                    .iter()
                    .any(|(_, windows)| windows.contains(&win100) && windows.contains(&win101)),
                "windows from the destroyed space must land in a strip on the surviving display: {main_strips:?}"
            );
            for id in [100, 101] {
                assert_hotplug_window_width(world, id,
                    crate::util::round_px(f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH)
                        * f64::from(TEST_DISPLAY_WIDTH)));
            }
        })
        .run(commands);
}

#[test]
fn test_remove_display_keeps_windows_when_the_space_goes_after_the_display() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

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
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let win100 = find_window_entity(100, world);
    let win101 = find_window_entity(101, world);
    let main_strips: Vec<(u32, Vec<Entity>)> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == TEST_WORKSPACE_ID)
        .map(|s| (s.virtual_index, s.all_windows()))
        .collect();
    assert!(
        main_strips
            .iter()
            .any(|(_, windows)| windows == &vec![win100, win101]),
        "windows from the destroyed space must keep their order on the surviving display: {main_strips:?}"
    );
    for id in [100, 101] {
        assert_hotplug_window_width(
            world,
            id,
            crate::util::round_px(
                f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH)
                    * f64::from(TEST_DISPLAY_WIDTH),
            ),
        );
    }
}

#[test]
fn test_destroyed_space_on_a_present_display_is_not_orphaned() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.advance(Duration::from_millis(100));

    let world = harness.world();
    let leftover = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
        .count();
    assert_eq!(
        leftover, 0,
        "a space destroyed on a connected display is dropped, as before"
    );
}

fn hotplug_viewport_width(world: &mut World, display_id: u32) -> i32 {
    let mut displays = world.query::<(&Display, Option<&DockPosition>)>();
    let (display, dock) = displays
        .iter(world)
        .find(|(display, _)| display.id() == display_id)
        .expect("display must exist");
    display
        .actual_display_bounds(dock, world.resource::<Config>())
        .width()
}

fn assert_hotplug_window_width(world: &mut World, id: WinID, expected_width: i32) {
    let entity = find_window_entity(id, world);
    let bounds = world.get::<crate::ecs::Bounds>(entity).expect("bounds");
    let frame = world.get::<Window>(entity).expect("window").frame();
    assert!(
        (bounds.0.x - expected_width).abs() <= 2,
        "#430: migrated tiled width must preserve its viewport share: expected {expected_width}, got {}",
        bounds.0.x
    );
    assert!(
        (frame.width() - expected_width).abs() <= 2,
        "the committed window width must also be {expected_width}, got {}",
        frame.width()
    );
}

fn assert_hotplug_width_and_order(world: &mut World, expected_width: i32) {
    let local = find_window_entity(0, world);
    let first = find_window_entity(100, world);
    let second = find_window_entity(101, world);
    let mut strips = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .map(|strip| (strip.virtual_index, strip.all_windows()))
        .collect::<Vec<_>>();
    strips.sort_by_key(|(index, _)| *index);
    assert_eq!(strips, vec![(0, vec![local]), (1, vec![first, second])]);
    let first_x = world
        .get::<crate::ecs::LayoutPosition>(first)
        .expect("layout")
        .0
        .x;
    let second_x = world
        .get::<crate::ecs::LayoutPosition>(second)
        .expect("layout")
        .0
        .x;
    assert!(
        second_x >= first_x + expected_width - 2,
        "columns must not overlap after resizing"
    );
    for id in [100, 101] {
        assert_hotplug_window_width(world, id, expected_width);
    }
}

fn hotplug_config(remember_setups: bool) -> Config {
    (
        MainOptions {
            remember_display_setups: Some(remember_setups),
            disable_native_tabs: Some(true),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// The share an unplugged display's windows keep is the one they were given,
/// not that of the width an app with a larger least width shows.
#[test]
fn test_hotplug_keeps_the_share_not_the_width_an_app_shows() {
    let mut harness = hotplug_harness(hotplug_config(false));
    set_hotplug_widths(&mut harness, 0.6);
    for id in [100, 101] {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        world.entity_mut(entity).insert(crate::ecs::WidthRatio(0.3));
    }
    unplug_hotplug_windows(&mut harness, &[100, 101], true);
    let viewport = hotplug_viewport_width(harness.world(), TEST_DISPLAY_ID);
    for id in [100, 101] {
        let width = harness.mock_state.create_window(id).frame().width();
        assert_eq!(width, crate::util::round_px(0.3 * f64::from(viewport)));
    }
}

fn hotplug_harness(config: Config) -> TestHarness {
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness
}

fn set_hotplug_widths(harness: &mut TestHarness, ratio: f64) -> i32 {
    let source_width = crate::util::round_px(
        ratio * f64::from(hotplug_viewport_width(harness.world(), EXT_DISPLAY_ID)),
    );
    let expected_width = crate::util::round_px(
        ratio * f64::from(hotplug_viewport_width(harness.world(), TEST_DISPLAY_ID)),
    );
    for id in [100, 101] {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        world
            .entity_mut(entity)
            .insert(crate::ecs::WidthRatio(ratio));
        world
            .get_mut::<crate::ecs::Bounds>(entity)
            .expect("bounds")
            .0
            .x = source_width;
    }
    harness.advance(Duration::from_millis(500));
    for id in [100, 101] {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        assert_eq!(
            world.get::<Window>(entity).expect("window").frame().width(),
            source_width
        );
    }
    expected_width
}

fn unplug_hotplug_windows(harness: &mut TestHarness, ids: &[WinID], space_destroyed_first: bool) {
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    let space_destroyed = Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    };
    let display_removed = Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    };
    let (first_event, second_event, delay) = if space_destroyed_first {
        (space_destroyed, display_removed, Duration::from_millis(100))
    } else {
        // Let reconciliation remove the Display entity before SpaceDestroyed.
        (display_removed, space_destroyed, Duration::from_millis(600))
    };
    harness.world().write_message(first_event);
    harness.advance(delay);
    for &id in ids {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = TEST_WORKSPACE_ID);
    }
    harness.world().write_message(second_event);
    // Use the harness's normal 20 ms clock through both reconciliation passes.
    harness.advance(Duration::from_secs(3));
}

fn check_hotplug_width_ratio(ratio: f64, space_destroyed_first: bool, remember_setups: bool) {
    let mut harness = hotplug_harness(hotplug_config(remember_setups));
    let expected_width = set_hotplug_widths(&mut harness, ratio);
    unplug_hotplug_windows(&mut harness, &[100, 101], space_destroyed_first);
    assert_hotplug_width_and_order(harness.world(), expected_width);

    harness.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));
    assert_hotplug_width_and_order(harness.world(), expected_width);

    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_secs(2));
    assert_hotplug_width_and_order(harness.world(), expected_width);
}

#[test]
fn test_hotplug_preserves_full_viewport_width() {
    for space_first in [true, false] {
        for remember in [false, true] {
            check_hotplug_width_ratio(1.0, space_first, remember);
        }
    }
}

#[test]
fn test_hotplug_preserves_half_viewport_width() {
    for space_first in [true, false] {
        for remember in [false, true] {
            check_hotplug_width_ratio(0.5, space_first, remember);
        }
    }
}

#[test]
fn test_hotplug_preserves_oversized_viewport_width() {
    check_hotplug_width_ratio(1.5, true, false);
}

fn padded_hotplug_harness() -> TestHarness {
    let config = Config::try_from(
        "[options]\ndisable_native_tabs = true\nanimation_speed = 12.0\n[padding]\nleft = 17\nright = 31\ntop = 14\nbottom = 22\n[bindings]",
    ).expect("valid padding configuration");
    let mut harness = hotplug_harness(config);
    let world = harness.world();
    let displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect::<Vec<_>>();
    for (entity, id) in displays {
        world.entity_mut(entity).insert(if id == EXT_DISPLAY_ID {
            DockPosition::Right(156)
        } else {
            DockPosition::Left(92)
        });
    }
    harness
}

#[test]
fn test_hotplug_preserves_width_with_dock_and_padding() {
    for ratio in [0.5, 1.0, 1.5] {
        let mut harness = padded_hotplug_harness();
        let expected_width = set_hotplug_widths(&mut harness, ratio);
        unplug_hotplug_windows(&mut harness, &[100, 101], true);
        assert_hotplug_width_and_order(harness.world(), expected_width);
    }
}

#[test]
fn test_hotplug_fullwidth_toggle_restores_viewport_share() {
    let mut harness = padded_hotplug_harness();
    let expected_half = set_hotplug_widths(&mut harness, 0.5);
    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_millis(500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FullWidth),
    }]);
    harness.advance(Duration::from_secs(1));
    let source_width = hotplug_viewport_width(harness.world(), EXT_DISPLAY_ID);
    let target_width = hotplug_viewport_width(harness.world(), TEST_DISPLAY_ID);
    let world = harness.world();
    let entity = find_window_entity(100, world);
    assert_eq!(
        world.get::<Window>(entity).expect("window").frame().width(),
        source_width
    );

    unplug_hotplug_windows(&mut harness, &[100, 101], false);
    let world = harness.world();
    let entity = find_window_entity(100, world);
    assert!(world.get::<crate::ecs::FullWidthMarker>(entity).is_some());
    assert!(
        (world.get::<Window>(entity).expect("window").frame().width() - target_width).abs() <= 2
    );
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_millis(500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FullWidth),
    }]);
    harness.advance(Duration::from_secs(1));
    assert_hotplug_width_and_order(harness.world(), expected_half);
}

#[test]
fn test_hotplug_preserves_stack_and_tabs() {
    use crate::ecs::layout::{Column, StackItem};
    for space_first in [true, false] {
        let mut harness = hotplug_harness(hotplug_config(false));
        for id in [102, 103, 104] {
            let window = harness.mock_state.spawn_window(
                TEST_PROCESS_ID,
                EXT_WORKSPACE_ID,
                id,
                IRect::new(
                    0,
                    -EXT_DISPLAY_HEIGHT,
                    TEST_WINDOW_WIDTH,
                    -EXT_DISPLAY_HEIGHT + 500,
                ),
            );
            harness
                .world()
                .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
        }
        harness.advance(Duration::from_millis(500));
        let expected = set_hotplug_widths(&mut harness, 0.5);
        let world = harness.world();
        let windows = (100..=104)
            .map(|id| find_window_entity(id, world))
            .collect::<Vec<_>>();
        let strip_entity = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find_map(|(entity, strip)| (strip.id() == EXT_WORKSPACE_ID).then_some(entity))
            .expect("source strip");
        let mut strip = world.get_mut::<LayoutStrip>(strip_entity).expect("strip");
        strip.stack(windows[2]).expect("stack");
        strip.stack(windows[3]).expect("stack");
        strip.convert_to_tabs(windows[1], windows[2]).expect("tabs");
        // Give every member the same half-viewport column width.
        for entity in &windows {
            world
                .entity_mut(*entity)
                .insert(crate::ecs::WidthRatio(0.5));
            world
                .get_mut::<crate::ecs::Bounds>(*entity)
                .expect("bounds")
                .0
                .x = EXT_DISPLAY_WIDTH / 2;
        }
        harness.advance(Duration::from_millis(500));
        unplug_hotplug_windows(&mut harness, &[100, 101, 102, 103, 104], space_first);
        let world = harness.world();
        let strip = world
            .query::<&LayoutStrip>()
            .iter(world)
            .find(|strip| strip.contains(windows[0]))
            .expect("migrated strip");
        assert_eq!(strip.id(), TEST_WORKSPACE_ID);
        assert_eq!(strip.len(), 3);
        assert!(matches!(strip.get(0).unwrap(), Column::Single(entity) if entity == windows[0]));
        assert!(matches!(strip.get(1).unwrap(), Column::Stack(items)
            if items == vec![StackItem::Tabs(vec![windows[2], windows[1]]), StackItem::Single(windows[3])]));
        assert!(matches!(strip.get(2).unwrap(), Column::Single(entity) if entity == windows[4]));
        for entity in windows {
            assert!(
                (world.get::<Window>(entity).expect("window").frame().width() - expected).abs()
                    <= 2
            );
        }
    }
}

#[test]
fn test_hotplug_reparents_a_surviving_space_once() {
    let mut harness = hotplug_harness(hotplug_config(false));
    let expected = set_hotplug_widths(&mut harness, 0.5);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_millis(600));
    assert_eq!(
        harness
            .world()
            .query_filtered::<&LayoutStrip, With<crate::ecs::Timeout>>()
            .iter(harness.app.world())
            .count(),
        1
    );
    // macOS later assigns the original Space ID to the remaining display.
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(3));
    for id in [100, 101] {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        assert!(
            (world.get::<Window>(entity).expect("window").frame().width() - expected).abs() <= 2
        );
        assert_on_workspace!(world, id, EXT_WORKSPACE_ID);
    }
    assert_eq!(
        harness
            .world()
            .query_filtered::<&LayoutStrip, With<crate::ecs::Timeout>>()
            .iter(harness.app.world())
            .count(),
        0
    );
}

#[test]
fn test_hotplug_leaves_floating_and_native_fullscreen_widths_alone() {
    use crate::ecs::{Bounds, NativeFullscreenMarker, Position, Unmanaged};
    let mut harness = hotplug_harness(hotplug_config(false));
    for id in [102, 103] {
        let window = harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            EXT_WORKSPACE_ID,
            id,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, 700, -EXT_DISPLAY_HEIGHT + 500),
        );
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness.advance(Duration::from_millis(500));
    let expected = set_hotplug_widths(&mut harness, 0.5);
    let world = harness.world();
    let floating = find_window_entity(102, world);
    let fullscreen = find_window_entity(103, world);
    let (strip_entity, display_entity) = world
        .query::<(Entity, &LayoutStrip, &ChildOf)>()
        .iter(world)
        .find_map(|(entity, strip, parent)| {
            (strip.id() == EXT_WORKSPACE_ID).then_some((entity, parent.parent()))
        })
        .expect("source strip");
    world.entity_mut(floating).insert(Unmanaged::Floating);
    let mut strip = world.get_mut::<LayoutStrip>(strip_entity).expect("strip");
    strip.remove(fullscreen);
    world.spawn((
        LayoutStrip::fullscreen(30, fullscreen),
        NativeFullscreenMarker {
            layout_strip: strip_entity,
            workspace_id: EXT_WORKSPACE_ID,
            index: 2,
        },
        ChildOf(display_entity),
        Position(Origin::new(0, -EXT_DISPLAY_HEIGHT)),
    ));
    harness.mock_state.update_window(103, |window| {
        window.workspace_id = 30;
        window.is_full_screen = true;
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let original =
        [floating, fullscreen].map(|entity| world.get::<Bounds>(entity).expect("bounds").0.x);
    unplug_hotplug_windows(&mut harness, &[100, 101, 102, 103], true);
    let world = harness.world();
    assert_hotplug_width_and_order(world, expected);
    for (entity, width) in [floating, fullscreen].into_iter().zip(original) {
        assert_eq!(world.get::<Bounds>(entity).expect("bounds").0.x, width);
        assert_eq!(
            world.get::<Window>(entity).expect("window").frame().width(),
            width
        );
    }
}

#[test]
fn test_hotplug_consumes_each_width_once_when_windows_arrive_late() {
    let mut harness = hotplug_harness(hotplug_config(false));
    let expected = set_hotplug_widths(&mut harness, 0.5);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.advance(Duration::from_millis(100));
    harness
        .mock_state
        .update_window(100, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    // Finish the first resize animation, before the one-second verification pass.
    harness.advance(Duration::from_millis(1100));
    let world = harness.world();
    let entity = find_window_entity(100, world);
    assert!((world.get::<Window>(entity).expect("window").frame().width() - expected).abs() <= 2);
    harness
        .mock_state
        .update_window(101, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.advance(Duration::from_secs(3));
    let world = harness.world();
    for id in [100, 101] {
        let entity = find_window_entity(id, world);
        assert!(
            (world.get::<Window>(entity).expect("window").frame().width() - expected).abs() <= 2
        );
        assert_on_workspace!(world, id, TEST_WORKSPACE_ID);
    }
}

#[test]
fn test_hotplug_orphan_timeout_expires_and_adopts_with_rescaled_widths() {
    let mut harness = hotplug_harness(hotplug_config(false));
    let expected = set_hotplug_widths(&mut harness, 0.5);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(1));
    let world = harness.world();
    assert_eq!(
        world
            .query_filtered::<&LayoutStrip, With<crate::ecs::Timeout>>()
            .iter(world)
            .count(),
        1
    );
    harness.advance(Duration::from_secs(31));
    let world = harness.world();
    assert_eq!(
        world
            .query_filtered::<&LayoutStrip, With<crate::ecs::Timeout>>()
            .iter(world)
            .count(),
        0
    );
    assert_eq!(
        world
            .query_filtered::<&LayoutStrip, With<crate::ecs::display::OrphanTimeoutExpired>>()
            .iter(world)
            .count(),
        0
    );
    for id in [100, 101] {
        let entity = find_window_entity(id, world);
        assert!(
            (world.get::<Window>(entity).expect("window").frame().width() - expected).abs() <= 2
        );
        assert_on_workspace!(world, id, TEST_WORKSPACE_ID);
    }
}

const THIRD_DISPLAY_ID: u32 = 3;
const THIRD_WORKSPACE_ID: u64 = 30;

fn ext_display_bounds() -> IRect {
    IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0)
}

fn third_display_bounds() -> IRect {
    IRect::new(
        0,
        TEST_DISPLAY_HEIGHT,
        EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    )
}

/// The harness adds the external display first, so it is the "next" display.
fn with_stacked_displays(harness: TestHarness) -> TestHarness {
    harness
        .with_display(EXT_DISPLAY_ID, ext_display_bounds(), vec![EXT_WORKSPACE_ID])
        .with_display(
            THIRD_DISPLAY_ID,
            third_display_bounds(),
            vec![THIRD_WORKSPACE_ID],
        )
}

fn window_commands(operation: Operation) -> Vec<Event> {
    vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(operation),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ]
}

#[test]
fn test_display_move_targets_the_named_display() {
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(1, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, |world, _state| {
            assert_on_workspace!(world, 0, THIRD_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(window_commands(Operation::ToDisplay(
            THIRD_DISPLAY_ID,
            MoveFocus::Follow,
        )));
}

#[test]
fn test_display_send_moves_the_window_and_keeps_the_source_active() {
    with_stacked_displays(TestHarness::new().with_windows(2))
        .on_iteration(2, |world, state| {
            assert_on_workspace!(world, 0, THIRD_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .run(window_commands(Operation::ToDisplay(
            THIRD_DISPLAY_ID,
            MoveFocus::Stay,
        )));
}

#[test]
fn test_display_move_to_an_unknown_display_keeps_the_window() {
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(3, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(window_commands(Operation::ToDisplay(99, MoveFocus::Follow)));
}

#[test]
fn test_vertical_swap_moves_to_the_nearest_display_in_that_direction() {
    for (direction, workspace, other) in [
        (Direction::South, THIRD_WORKSPACE_ID, EXT_WORKSPACE_ID),
        (Direction::North, EXT_WORKSPACE_ID, THIRD_WORKSPACE_ID),
    ] {
        with_stacked_displays(TestHarness::new().with_windows(1))
            .on_iteration(3, move |world, _state| {
                assert_on_workspace!(world, 0, workspace);
                assert_not_on_workspace!(world, 0, other);
                assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            })
            .run(window_commands(Operation::Swap(direction)));
    }
}

#[test]
fn test_vertical_focus_moves_the_pointer_to_the_nearest_display_in_that_direction() {
    for (direction, bounds) in [
        (Direction::South, third_display_bounds()),
        (Direction::North, ext_display_bounds()),
    ] {
        let label = format!("{direction:?}");
        with_stacked_displays(TestHarness::new().with_windows(1))
            .on_iteration(3, move |_world, state| {
                let cursor = state.cursor_position();
                assert!(
                    bounds.contains(cursor),
                    "focus {label} left the pointer at {cursor:?}, outside {bounds:?}"
                );
            })
            .run(window_commands(Operation::Focus(direction)));
    }
}

/// Regression: moving a window to an empty display right after a focus change
/// (whose OS `WindowFocused` arrives asynchronously) must not let a mid-flight
/// `SpaceChanged` or stale `DisplayChanged` yank the window back via
/// `detect_moved_windows` while `SkyLight` still lists it on the source Space.
#[test]
fn test_next_display_survives_delayed_focus_and_space_changed() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(12.0),
            focus_follows_mouse: Some(true),
            mouse_follows_focus: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    // Focus left and back so the strip is still settling and the OS focus
    // notification for window 3 is queued asynchronously.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(30));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.advance(Duration::from_millis(20));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(20));

    // Before SkyLight migrates window 3 out of TEST_WORKSPACE_ID, the OS
    // delivers SpaceChanged (and even a transient DisplayChanged still naming
    // Display 1). ColumnInTransit must keep window 3 on the destination strip.
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_millis(20));
    {
        let world = harness.world();
        let active_disp = world
            .query_filtered::<&Display, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display")
            .id();
        let active_ws = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active workspace")
            .id();
        assert_eq!(active_disp, EXT_DISPLAY_ID);
        assert_eq!(active_ws, EXT_WORKSPACE_ID);
    }

    // Even if macOS transiently reports Display 1 active while Display 2 is
    // empty, re-activating TEST_WORKSPACE_ID must not steal window 3 back.
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_on_workspace!(world, 3, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 3, TEST_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(3).frame();
    assert!(
        ext_bounds.contains(frame.center()),
        "window 3 must finish on Display 2 ({ext_bounds:?}), got {frame:?}"
    );
    assert_eq!(
        frame.width(),
        750,
        "window 3 should keep its 400/1024 proportion on 1920px Display 2"
    );
}

/// Regression: sending a window to an empty display while a `FullWidth`
/// toggle-off resize is still animating must keep the window on the target
/// display (even when `WindowFocused` + `SpaceChanged` arrive mid-flight) and
/// scale its intended post-toggle width rather than its transient frame width.
#[test]
fn test_next_display_after_fullwidth_toggle_keeps_target_display_and_intended_width() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(12.0),
            focus_follows_mouse: Some(true),
            mouse_follows_focus: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    // Expand to FullWidth and toggle back to normal size, then send mid-resize.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::FullWidth),
    });
    harness.advance(Duration::from_millis(50));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::FullWidth),
    });
    harness.advance(Duration::from_millis(20));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_on_workspace!(world, 3, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 3, TEST_WORKSPACE_ID);
    let active_disp = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display")
        .id();
    let active_ws = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace")
        .id();
    assert_eq!(active_disp, EXT_DISPLAY_ID);
    assert_eq!(active_ws, EXT_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(3).frame();
    assert_eq!(
        frame.width(),
        750,
        "window 3 must carry its intended pre-FullWidth ratio (400/1024 -> 750px), got {frame:?}"
    );
}

/// Regression: `ToNextDisplay(MoveFocus::Stay)` must guard the moving window
/// with `ColumnInTransit` so display migration or workspace reactivation while
/// the window is mid-flight cannot pull it back onto the source display.
#[test]
fn test_next_display_send_survives_reconciliation_in_transit() {
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        ext_bounds,
        vec![EXT_WORKSPACE_ID],
    );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Stay)),
    });
    harness.advance(Duration::from_millis(20));

    // SkyLight still lists window 0 in TEST_WORKSPACE_ID while it animates.
    crate::ecs::display::migrate_moved_windows_across_displays(harness.world());
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// Regression: moving a window to an empty display updates both active markers
/// immediately, allowing an immediate send-back without losing the window or
/// letting the first move's 150ms `refresh_size` apply the other display's size.
#[test]
fn test_next_display_rapid_round_trip_keeps_window_and_skips_stale_resize() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        ext_bounds,
        vec![EXT_WORKSPACE_ID],
    );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(50));
    {
        let world = harness.world();
        assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
        let active_disp = world
            .query_filtered::<&Display, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display")
            .id();
        let active_ws = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active workspace")
            .id();
        assert_eq!(active_disp, EXT_DISPLAY_ID);
        assert_eq!(active_ws, EXT_WORKSPACE_ID);
    }

    // Bounce straight back before the first move's 150ms refresh_size fires.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    let active_disp = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display")
        .id();
    let active_ws = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace")
        .id();
    assert_eq!(active_disp, TEST_DISPLAY_ID);
    assert_eq!(active_ws, TEST_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        frame.height(),
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT,
        "stale refresh_size from Display 2 must not resize window 0 back to Display 2's height: {frame:?}"
    );
}

const EAST_DISPLAY_ID: u32 = 3;
const EAST_WORKSPACE_ID: u64 = 30;
const EAST_DISPLAY_BOUNDS: IRect = IRect {
    min: IVec2::new(TEST_DISPLAY_WIDTH, 0),
    max: IVec2::new(TEST_DISPLAY_WIDTH + 1440, 900),
};
const NORTH_DISPLAY_BOUNDS: IRect = IRect {
    min: IVec2::new(0, -EXT_DISPLAY_HEIGHT),
    max: IVec2::new(EXT_DISPLAY_WIDTH, 0),
};

/// Parses `argv` the way `paneru send-cmd` does.
fn send_cmd(argv: &str) -> Event {
    let argv = argv.split(' ').collect::<Vec<_>>();
    let command = crate::types::commands::parse_command(&argv)
        .unwrap_or_else(|err| panic!("{argv:?}: {err}"));
    Event::Command { command }
}

/// The laptop display with one monitor above it (window 100) and one to its
/// right (window 300).
fn harness_with_displays_north_and_east() -> TestHarness {
    TestHarness::new()
        .with_display(EXT_DISPLAY_ID, NORTH_DISPLAY_BOUNDS, vec![EXT_WORKSPACE_ID])
        .with_display(
            EAST_DISPLAY_ID,
            EAST_DISPLAY_BOUNDS,
            vec![EAST_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |data| {
            data.frame = IRect::new(0, -EXT_DISPLAY_HEIGHT, TEST_WINDOW_WIDTH, -200);
        })
        .with_workspace_window(300, EAST_WORKSPACE_ID, |data| {
            data.frame = IRect::new(
                EAST_DISPLAY_BOUNDS.min.x,
                0,
                EAST_DISPLAY_BOUNDS.min.x + TEST_WINDOW_WIDTH,
                EAST_DISPLAY_BOUNDS.max.y,
            );
        })
}

#[test]
fn test_focus_display_follows_the_physical_arrangement() {
    use crate::assert_focused;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        send_cmd("window focusdisplay west"),
        send_cmd("window focusdisplay east"),
        Event::Command {
            command: Command::PrintState,
        },
        send_cmd("window focusdisplay west"),
        Event::Command {
            command: Command::PrintState,
        },
        send_cmd("window focusdisplay north"),
    ];

    harness_with_displays_north_and_east()
        .on_iteration(1, |world, state| {
            assert_focused!(world, 0);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 300);
            assert!(EAST_DISPLAY_BOUNDS.contains(state.cursor_position()));
            // macOS reports the display change once a window there has focus.
            state.activate_display(EAST_DISPLAY_ID);
        })
        .on_iteration(4, |world, state| {
            assert_focused!(world, 0);
            assert!(
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT)
                    .contains(state.cursor_position())
            );
            state.activate_display(TEST_DISPLAY_ID);
        })
        .on_iteration(6, |world, state| {
            assert_focused!(world, 100);
            assert!(NORTH_DISPLAY_BOUNDS.contains(state.cursor_position()));
        })
        .run(commands);
}

#[test]
fn test_move_display_follows_the_physical_arrangement() {
    use crate::assert_focused;

    for (direction, workspace, bounds) in [
        ("north", EXT_WORKSPACE_ID, NORTH_DISPLAY_BOUNDS),
        ("east", EAST_WORKSPACE_ID, EAST_DISPLAY_BOUNDS),
    ] {
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            send_cmd("window movedisplay west"),
            send_cmd(&format!("window movedisplay {direction}")),
        ];

        harness_with_displays_north_and_east()
            .on_iteration(1, |world, _state| {
                assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            })
            .on_iteration(2, move |world, state| {
                assert_on_workspace!(world, 0, workspace);
                assert!(
                    bounds.contains(state.cursor_position()),
                    "the pointer follows the window to the {direction} display"
                );
                for other in [TEST_WORKSPACE_ID, EXT_WORKSPACE_ID, EAST_WORKSPACE_ID] {
                    if other != workspace {
                        assert_not_on_workspace!(world, 0, other);
                    }
                }
                assert_focused!(world, 0);
            })
            .run(commands);
    }
}

/// While the screen is locked, macOS moves windows across spaces when monitors
/// sleep or disconnect and emits destroy notifications for them; ignoring those
/// avoids dropping live windows before the real close sweep runs on unlock.
#[test]
fn test_window_destroyed_ignored_while_screen_locked() {
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.set_screen_locked(true);
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility,
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));
    harness.mock_state.set_screen_locked(false);
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// While macOS reports no displays (e.g. lid-closed transition), space-change
/// destroy notifications must not tear down windows that are still alive.
#[test]
fn test_window_destroyed_ignored_while_displays_unsettled() {
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility,
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// A window that genuinely closes while the screen is locked stays until unlock,
/// then is removed by the unordered-window sweep once the app list settles.
#[test]
fn test_window_closed_while_screen_locked_is_swept_after_unlock() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert_on_workspace!(harness.world(), 1, TEST_WORKSPACE_ID);

    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(Duration::from_secs(3));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert!(
        !world.query::<&Window>().iter(world).any(|w| w.id() == 1),
        "window 1 should be despawned after unlock"
    );
}

/// A floating window (`Unmanaged::Floating`, not in any `LayoutStrip`) that
/// closes while the screen is locked must still be reaped once unlocked.
#[test]
fn test_floating_window_closed_while_screen_locked_is_swept_after_unlock() {
    use crate::ecs::Unmanaged;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating)),
            "test setup: window 1 must be floating"
        );
    }

    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "floating window 1 stays while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "floating window 1 should be despawned after unlock"
    );
}

/// A minimized window (excluded from the steady-state unordered sweep) whose
/// destroy event is deferred while locked must still be reaped once unlocked.
#[test]
fn test_minimized_window_closed_while_screen_locked_is_swept_after_unlock() {
    use crate::ecs::Unmanaged;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.os_minimize_window(1, true);
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Minimized)),
            "test setup: window 1 must be minimized"
        );
    }

    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "minimized window 1 stays while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "minimized window 1 should be despawned after unlock"
    );
}

/// While the screen is locked, `cleanup_unordered_windows` must stay idle rather
/// than emitting a dropped `Event::WindowDestroyed` every second (which would
/// spam Lua listeners and state broadcasts) or polling AX IPC.
#[test]
fn test_cleanup_unordered_windows_silent_while_screen_locked() {
    #[derive(Resource, Default)]
    struct DestroyCount(usize);

    fn count_destroys(mut events: MessageReader<Event>, mut count: ResMut<DestroyCount>) {
        for event in events.read() {
            if matches!(event, Event::WindowDestroyed { .. }) {
                count.0 += 1;
            }
        }
    }

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.init_resource::<DestroyCount>();
    harness.app.add_systems(PostUpdate, count_destroys);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(1);
    // Let the initial two OS close events flush through the bus.
    harness.advance(Duration::from_millis(100));
    harness.world().resource_mut::<DestroyCount>().0 = 0;

    // Advance past several 1-second CLOSED_WINDOW_CHECK_FREQ ticks while locked.
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        harness.world().resource::<DestroyCount>().0,
        0,
        "cleanup_unordered_windows must not emit WindowDestroyed while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(Duration::from_secs(2));
    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "window 1 should be despawned after unlock"
    );
}

/// While any present display reports zero spaces (mid-reconfiguration), destroy
/// notifications must be ignored so live windows survive, and the deferred
/// liveness marker must expire cleanly once displays settle.
#[test]
fn test_window_destroyed_ignored_when_display_has_no_spaces() {
    use crate::ecs::PendingDestroyCheck;
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![],
    );
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility,
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            world.get::<PendingDestroyCheck>(entity).is_some(),
            "suppressed destroy must attach PendingDestroyCheck while unsettled"
        );
    }

    // Give the external display a space so topology settles.
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(4));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    let entity = find_window_entity(1, world);
    assert!(
        world.get::<PendingDestroyCheck>(entity).is_none(),
        "PendingDestroyCheck must expire cleanly on a live window once settled"
    );
}

/// `window_destroyed_trigger` must short-circuit `displays_unsettled()` when
/// locked, never call `present_displays()`, and evaluate the locked/unsettled
/// guard at most once per tick across a burst of destroy events.
#[test]
fn test_window_destroyed_short_circuits_and_caches_display_check() {
    use crate::events::DestroySource;
    use crate::manager::{MockWindowManagerApi, WindowManager};

    // Case 1: locked — neither `displays_unsettled()` nor `present_displays()`
    // is called, and `screen_locked()` is checked once for the whole burst.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(100));

        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked().times(1).returning(|| true);
        wm.expect_displays_unsettled().never();
        wm.expect_present_displays().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));

        for window_id in [0, 1] {
            harness.world().write_message(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility,
            });
        }
        harness.app.update();
    }

    // Case 2: unlocked with unsettled displays — both `screen_locked()` and
    // `displays_unsettled()` are called once for the whole burst, and
    // `present_displays()` (which queries menubar height) is never called.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(100));

        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked().times(1).returning(|| false);
        wm.expect_displays_unsettled().times(1).returning(|| true);
        wm.expect_present_displays().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));

        for window_id in [0, 1] {
            harness.world().write_message(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility,
            });
        }
        harness.app.update();
    }
}

/// In steady state (unlocked, all windows ordered in, no deferred destroys),
/// the periodic `cleanup_unordered_windows` sweep must not query
/// `displays_unsettled()` or `present_displays()`.
#[test]
fn test_cleanup_unordered_windows_skips_present_displays_when_all_windows_ordered() {
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(100));

    let mut wm = MockWindowManagerApi::new();
    wm.expect_screen_locked().returning(|| false);
    wm.expect_window_is_unordered().returning(|_| false);
    wm.expect_displays_unsettled().never();
    wm.expect_present_displays().never();
    harness.world().insert_resource(WindowManager(Box::new(wm)));

    // Advance past two 5-second UNORDERED_WINDOW_SWEEP_FREQ ticks.
    harness.advance(Duration::from_secs(11));
}

/// Live windows on an inactive native macOS Space (both managed strip windows
/// and floating windows) report `SLSWindowIsOrderedIn == 0`. The periodic
/// `cleanup_unordered_windows` sweep must skip them without calling
/// `displays_unsettled()`, `present_displays()`, or probing AX `is_alive()`,
/// while still sweeping dead floating windows that have left all Spaces.
#[test]
fn test_cleanup_unordered_windows_skips_inactive_native_space_windows() {
    use crate::ecs::Unmanaged;
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let inactive_space = TEST_WORKSPACE_ID + 1;
    let mut harness = TestHarness::new()
        .with_workspace_window(10, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(20, inactive_space, |_| {})
        .with_workspace_window(30, inactive_space, |_| {});
    harness
        .mock_state
        .add_space_on_display(TEST_DISPLAY_ID, inactive_space, false);
    harness.run(vec![
        Event::MenuOpened { window_id: 10 },
        Event::DisplayChanged,
    ]);
    harness.advance(Duration::from_millis(100));

    // Mark window 30 (on the inactive native Space) as floating (`Unmanaged::Floating`).
    {
        let world = harness.world();
        let floating_entity = find_window_entity(30, world);
        world
            .entity_mut(floating_entity)
            .insert(Unmanaged::Floating);
        let mut strips = world.query::<&mut LayoutStrip>();
        for mut strip in strips.iter_mut(world) {
            strip.remove(floating_entity);
        }
    }

    // Both windows on the inactive native Space report unordered while alive.
    // Neither `displays_unsettled()` nor `present_displays()` may be called.
    {
        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked().returning(|| false);
        wm.expect_window_is_unordered()
            .returning(|id| id == 20 || id == 30);
        wm.expect_displays_unsettled().never();
        wm.expect_present_displays().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));
    }
    harness.advance(Duration::from_secs(6));

    {
        let world = harness.world();
        assert_on_workspace!(world, 10, TEST_WORKSPACE_ID);
        assert_on_workspace!(world, 20, inactive_space);
        assert!(
            world.query::<&Window>().iter(world).any(|w| w.id() == 30),
            "live floating window on inactive Space must survive"
        );
    }

    // Restore default mock WindowManager, then close floating window 30 silently
    // (removing it from WindowServer without emitting WindowDestroyed). Because
    // `spaces_for_window(30)` is now empty, the 5-second sweep must reap it.
    let restored_wm = harness.mock_state.create_window_manager();
    harness
        .world()
        .insert_resource(WindowManager(Box::new(restored_wm)));
    harness.mock_state.os_vanish_window(30);
    harness.advance(Duration::from_secs(6));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 30),
        "dead floating window no longer on any Space must be reaped"
    );
    assert_on_workspace!(harness.world(), 20, inactive_space);
}

/// Stripping `RunFixedMainLoop` and `SpawnScene` from `MainScheduleOrder` must
/// keep `Messages<Event>` double-buffering active on every frame (via
/// `ShouldUpdateMessages::Always`) so events do not accumulate unboundedly.
#[test]
fn test_strip_unused_schedules_preserves_message_double_buffering() {
    use bevy::app::{MainScheduleOrder, RunFixedMainLoop, SpawnScene};
    use bevy::ecs::message::{MessageRegistry, Messages, ShouldUpdateMessages};
    use bevy::ecs::schedule::ScheduleLabel as _;

    let mut harness = TestHarness::new().with_windows(1);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    {
        let world = harness.world();
        let order = world.resource::<MainScheduleOrder>();
        assert!(!order.labels.contains(&RunFixedMainLoop.intern()));
        assert!(!order.labels.contains(&SpawnScene.intern()));
        assert_eq!(
            world.resource::<MessageRegistry>().should_update,
            ShouldUpdateMessages::Always
        );
    }

    harness
        .world()
        .write_message(Event::MenuOpened { window_id: 0 });
    assert_eq!(harness.world().resource::<Messages<Event>>().len(), 1);

    // Double-buffered messages live two frames and are dropped by frame 3.
    harness.app.update();
    harness.app.update();
    harness.app.update();
    assert_eq!(
        harness.world().resource::<Messages<Event>>().len(),
        0,
        "Messages<Event> must flush each frame without RunFixedMainLoop"
    );
}

#[test]
fn test_unlock_re_parks_hidden_workspace_windows_despite_stale_frame_cache() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;
    assert!(
        parked_origin.x >= TEST_DISPLAY_WIDTH - PARKED_STRIP_SLIVER
            && parked_origin.y >= TEST_DISPLAY_HEIGHT - PARKED_STRIP_SLIVER,
        "window 0 should start parked at the bottom-right corner, got {parked_origin:?}"
    );

    harness.mock_state.set_screen_locked(true);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(2));

    // macOS pulls the parked window onto the visible display while its cached
    // origin in WindowOS still matches the corner (`cached_origin`).
    harness.mock_state.set_screen_locked(false);
    harness.mock_state.update_window(0, |window| {
        window.cached_origin = Some(parked_origin);
        window.frame = IRect::from_corners(
            Origin::new(100, 50),
            Origin::new(100, 50) + window.frame.size(),
        );
    });
    harness.world().write_message(Event::ScreenUnlocked);
    harness.advance(Duration::from_secs(2));

    let restored = harness.mock_state.create_window(0).frame().min;
    assert!(
        restored.x >= TEST_DISPLAY_WIDTH - PARKED_STRIP_SLIVER
            && restored.y >= TEST_DISPLAY_HEIGHT - PARKED_STRIP_SLIVER,
        "unlock reconcile must re-park window 0 despite stale frame cache, got {restored:?}"
    );
}

#[test]
fn test_wake_reapplies_window_frame_with_stale_frame_cache() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let original = harness.mock_state.create_window(0).frame();

    harness.mock_state.update_window(0, |window| {
        window.cached_origin = Some(original.min);
        window.frame.min.x += 200;
        window.frame.max.x += 200;
    });
    harness
        .world()
        .write_message::<Event>(Event::SystemWoke { msg: String::new() });
    harness.advance(Duration::from_secs(1));

    let restored = harness.mock_state.create_window(0).frame();
    assert_eq!(restored, original);
}

#[test]
fn test_parked_window_move_escape_is_reparked_without_looping() {
    use crate::ecs::{Position, ReparkSuppressed, VerifyWindowPosition};

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;
    assert!(parked_origin.x >= TEST_DISPLAY_WIDTH - PARKED_STRIP_SLIVER);

    harness.mock_state.os_move_window(0, Origin::new(100, 50));
    harness.advance(Duration::from_secs(1));

    let entity_0 = find_window_entity(0, harness.world());
    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        parked_origin
    );
    assert_eq!(
        harness
            .world()
            .get::<Position>(entity_0)
            .expect("window position")
            .0,
        parked_origin
    );
    assert!(
        harness.world().get::<ReparkSuppressed>(entity_0).is_none(),
        "successful re-park must not suppress future escapes at the same coordinate"
    );

    // If an app keeps refusing moves at the same escaped coordinate, bounded
    // verification finishes after 3 attempts and suppresses repeated echoes.
    harness.mock_state.take_reposition_calls(0);
    harness.mock_state.update_window(0, |window| {
        window.drops_moves = 10;
    });
    harness.mock_state.os_move_window(0, Origin::new(100, 50));
    harness.advance(Duration::from_secs(1));

    assert_eq!(
        harness.mock_state.take_reposition_calls(0),
        3,
        "refusing app must exhaust the 3 bounded verification attempts"
    );
    assert!(
        harness
            .world()
            .get::<VerifyWindowPosition>(entity_0)
            .is_none(),
        "verification must terminate after its bounded retries"
    );
    assert_eq!(
        harness.world().get::<ReparkSuppressed>(entity_0).copied(),
        Some(ReparkSuppressed(Origin::new(100, 50))),
    );
    assert_eq!(
        harness
            .world()
            .get::<Position>(entity_0)
            .expect("window position")
            .0,
        parked_origin
    );

    // A duplicate WindowMoved at the same escaped coordinate must not restart verification.
    harness.mock_state.os_move_window(0, Origin::new(100, 50));
    harness.app.update();
    for event in harness.mock_state.drain_events() {
        harness.world().write_message(event);
    }
    harness.app.update();
    assert!(
        harness
            .world()
            .get::<VerifyWindowPosition>(entity_0)
            .is_none(),
        "repeated WindowMoved at same coordinate must not loop verification"
    );
    assert_eq!(harness.mock_state.take_reposition_calls(0), 0);

    // Escaping to a different coordinate gets a fresh bounded retry budget.
    harness.mock_state.os_move_window(0, Origin::new(200, 80));
    harness.advance(Duration::from_secs(1));
    assert_eq!(harness.mock_state.take_reposition_calls(0), 3);
    assert_eq!(
        harness.world().get::<ReparkSuppressed>(entity_0).copied(),
        Some(ReparkSuppressed(Origin::new(200, 80))),
    );
}

#[test]
fn test_parked_window_titlebar_clamp_echo_stays_quiet() {
    use crate::ecs::{Position, VerifyWindowPosition};

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;
    harness
        .mock_state
        .os_move_window(0, Origin::new(parked_origin.x, parked_origin.y - 42));
    harness.advance(Duration::from_millis(60));

    let entity_0 = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<VerifyWindowPosition>(entity_0)
            .is_none(),
        "normal macOS vertical titlebar clamping must not trigger re-parking"
    );
    assert_eq!(
        harness
            .world()
            .get::<Position>(entity_0)
            .expect("window position")
            .0,
        parked_origin,
        "clamped WindowMoved echo must not overwrite the parked ECS Position"
    );
}

#[test]
fn test_parked_window_that_escapes_to_the_same_spot_again_is_reparked_again() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;
    let escaped = Origin::new(100, 50);
    for round in 0..2 {
        harness.mock_state.os_move_window(0, escaped);
        harness.advance(Duration::from_secs(1));
        assert_eq!(
            harness.mock_state.create_window(0).frame().min,
            parked_origin,
            "escape {round} to the same spot must be undone"
        );
    }
}

#[test]
fn test_floating_window_follows_moves_despite_a_stranded_verification() {
    use crate::ecs::{Position, VerifyWindowPosition};

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    let entity = find_window_entity(1, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(VerifyWindowPosition::default());

    let moved_to = Origin::new(300, 200);
    harness.mock_state.os_move_window(1, moved_to);
    harness.advance(Duration::from_millis(100));

    assert_eq!(
        harness.world().get::<Position>(entity).expect("position").0,
        moved_to,
        "a floating window's position must follow the window"
    );
}

#[test]
fn test_verification_accepts_a_parked_window_clamped_by_its_title_bar() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;
    let clamped = Origin::new(parked_origin.x, parked_origin.y - 42);
    harness.mock_state.update_window(0, |window| {
        let size = window.frame.size();
        window.frame = IRect::from_corners(clamped, clamped + size);
        // The layout's own write is skipped as the cache still says "parked",
        // leaving verification the only thing that could write.
        window.cached_origin = Some(parked_origin);
    });
    harness.world().write_message(Event::ScreenUnlocked);
    // Long enough for the first reconcile and its verification, short of the
    // second reconcile, whose layout write would move the window regardless.
    harness.advance(Duration::from_millis(700));

    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        clamped,
        "a window clamped at the parked corner must not be written again"
    );
}

#[test]
fn test_reconcile_leaves_no_snap_guard_on_hidden_strips_when_animating() {
    use crate::config::{Config, MainOptions};
    use crate::ecs::workspace::SnapStripMarker;

    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    assert!(
        harness
            .world()
            .resource::<crate::config::Config>()
            .virtual_workspace_animations(),
        "test setup: animations are on"
    );

    harness.world().write_message(Event::ScreenUnlocked);
    harness.advance(Duration::from_millis(450));

    let guards = harness
        .world()
        .query::<&SnapStripMarker>()
        .iter(harness.world())
        .count();
    assert_eq!(
        guards, 0,
        "a guard would make a shown workspace jump, not slide"
    );
}

#[test]
fn test_floating_window_clears_in_flight_verification() {
    use crate::ecs::{ReparkSuppressed, Unmanaged, VerifyWindowPosition};

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(500));

    let entity_0 = find_window_entity(0, harness.world());
    harness.world().entity_mut(entity_0).insert((
        VerifyWindowPosition::after_slide(),
        ReparkSuppressed(Origin::new(100, 50)),
    ));
    harness
        .world()
        .entity_mut(entity_0)
        .insert(Unmanaged::Floating);
    harness.advance(Duration::from_millis(200));

    assert!(
        harness
            .world()
            .get::<VerifyWindowPosition>(entity_0)
            .is_none(),
        "floating a window must clear any in-flight VerifyWindowPosition"
    );
    assert!(
        harness.world().get::<ReparkSuppressed>(entity_0).is_none(),
        "floating a window must clear any ReparkSuppressed marker"
    );
}

#[test]
fn test_parked_window_rightward_and_downward_escapes_are_reparked() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let parked_origin = harness.mock_state.create_window(0).frame().min;

    // Escape right onto an adjacent display via WindowMoved.
    harness
        .mock_state
        .os_move_window(0, Origin::new(parked_origin.x + 200, parked_origin.y));
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        parked_origin,
        "parked window pushed right onto a neighboring display must be re-parked"
    );

    // Escape down onto a display below via WindowMoved.
    harness
        .mock_state
        .os_move_window(0, Origin::new(parked_origin.x, parked_origin.y + 200));
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        parked_origin,
        "parked window pushed down onto a lower display must be re-parked"
    );

    // Silent rightward escape while locked (stale cache) must also be caught
    // by post-unlock verification.
    let escaped_right = Origin::new(parked_origin.x + 200, parked_origin.y);
    harness.mock_state.update_window(0, |window| {
        window.cached_origin = Some(parked_origin);
        let size = window.frame.size();
        window.frame = IRect::from_corners(escaped_right, escaped_right + size);
    });
    harness.world().write_message(Event::ScreenUnlocked);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        parked_origin,
        "unlock verification must re-park a window pushed right onto an adjacent display"
    );
}

fn attach_left_dock_on_display_properties(harness: &mut TestHarness, display_id: u32, width: i32) {
    use crate::ecs::ReadDisplayProperties;

    harness.world().add_observer(
        move |trigger: On<ReadDisplayProperties>,
              displays: Query<&Display>,
              mut commands: Commands| {
            let entity = trigger.event().0;
            if displays.get(entity).is_ok_and(|d| d.id() == display_id) {
                commands.entity(entity).insert(DockPosition::Left(width));
            }
        },
    );
}

fn asymmetric_padded_config() -> Config {
    (
        MainOptions {
            padding_top: Some(6),
            padding_right: Some(8),
            padding_bottom: Some(10),
            padding_left: Some(14),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

/// Without session restore, startup must still place an unfocused display's
/// initial row inside its edge padding and left Dock once `ReadDisplayProperties`
/// has run.
#[test]
fn test_startup_without_restore_places_unfocused_display_inside_padded_viewport() {
    const LEFT_DOCK: i32 = 72;

    let mut harness = TestHarness::new()
        .with_config(asymmetric_padded_config())
        .with_windows(1)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    attach_left_dock_on_display_properties(&mut harness, EXT_DISPLAY_ID, LEFT_DOCK);

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness
        .on_iteration(0, |world, state| {
            let ext_bounds = world
                .query::<&Display>()
                .iter(world)
                .find(|display| display.id() == EXT_DISPLAY_ID)
                .expect("external display exists")
                .bounds();
            let frame = state.create_window(300).frame();
            assert_eq!(
                frame.min,
                ext_bounds.min + Origin::new(14 + LEFT_DOCK, 6),
                "unfocused startup window {frame:?} must start inside padding + left Dock"
            );
        })
        .run(vec![Event::MenuOpened { window_id: 0 }]);
}

/// Unplugging an external display migrates its windows into a parked virtual
/// row on the remaining display; switching to that row must place it inside
/// the remaining display's padding and left Dock.
#[test]
fn test_unplug_migrated_parked_row_lands_inside_padded_viewport() {
    const LEFT_DOCK: i32 = 64;

    let mut harness = TestHarness::new()
        .with_config(asymmetric_padded_config())
        .with_windows(1)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    attach_left_dock_on_display_properties(&mut harness, TEST_DISPLAY_ID, LEFT_DOCK);

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );

    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    // Unplug external display and move its window onto the primary display's space.
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .mock_state
        .update_window(100, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));

    // Switch South to the newly migrated parked virtual row.
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Virtual(Direction::South)),
    }]);

    let frame = harness.mock_state.create_window(100).frame();
    assert_eq!(
        frame.min,
        Origin::new(14 + LEFT_DOCK, TEST_MENUBAR_HEIGHT + 6),
        "migrated parked row {frame:?} must land inside padding + left Dock"
    );
}

/// When an external display is unplugged (orphaning its strip) and plugged
/// back in, rescuing the orphan must place the strip inside the reattached
/// display's padded, dock-inset viewport.
#[test]
fn test_rescued_orphan_strip_lands_inside_padded_viewport() {
    const LEFT_DOCK: i32 = 58;
    let ext_rect = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);

    let mut harness = TestHarness::new()
        .with_config(asymmetric_padded_config())
        .with_windows(1)
        .with_display(EXT_DISPLAY_ID, ext_rect, vec![EXT_WORKSPACE_ID]);
    attach_left_dock_on_display_properties(&mut harness, EXT_DISPLAY_ID, LEFT_DOCK);

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );

    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    // Unplug external display without moving its window off EXT_WORKSPACE_ID -> orphan strip.
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));

    // Reattach external display at a shifted origin; the observer re-attaches its left Dock.
    let shifted_rect = IRect::new(200, -EXT_DISPLAY_HEIGHT, 200 + EXT_DISPLAY_WIDTH, 0);
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, shifted_rect, vec![EXT_WORKSPACE_ID]);
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));

    let ext_bounds = harness
        .world()
        .query::<&Display>()
        .iter(harness.world())
        .find(|display| display.id() == EXT_DISPLAY_ID)
        .expect("reattached external display exists")
        .bounds();
    let frame = harness.mock_state.create_window(100).frame();
    assert_eq!(
        frame.min,
        ext_bounds.min + Origin::new(14 + LEFT_DOCK, 6),
        "rescued orphan window {frame:?} must land inside padding + left Dock of {ext_bounds:?}"
    );
}

/// If a display shifts position and receives migrated windows into an empty
/// unselected row 0 during the same reconciliation pass, `refresh_display_layout`
/// must not apply the display shift a second time.
#[test]
fn test_display_move_and_empty_row_migration_do_not_double_shift() {
    const LEFT_DOCK: i32 = 50;
    const SHIFT_X: i32 = 120;

    let mut harness = TestHarness::new()
        .with_config(asymmetric_padded_config())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    attach_left_dock_on_display_properties(&mut harness, TEST_DISPLAY_ID, LEFT_DOCK);

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(100);

    harness.run(vec![Event::MenuOpened { window_id: 100 }]);

    // Strip row 0 on TEST_DISPLAY_ID is empty; clear SelectedVirtualMarker so
    // `place_extracted_strip` hits the `!any_selected` reset branch.
    let empty_row_0 = harness
        .world()
        .query::<(Entity, &LayoutStrip)>()
        .iter(harness.world())
        .find_map(|(entity, strip)| (strip.id() == TEST_WORKSPACE_ID).then_some(entity))
        .expect("primary display empty row 0 exists");
    harness
        .world()
        .entity_mut(empty_row_0)
        .remove::<crate::ecs::SelectedVirtualMarker>();

    // Simultaneously unplug EXT_DISPLAY_ID (moving window 100 to TEST_WORKSPACE_ID)
    // and shift TEST_DISPLAY_ID's bounds horizontally.
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(
            SHIFT_X,
            0,
            SHIFT_X + TEST_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT,
        ),
        vec![TEST_WORKSPACE_ID],
    );
    harness
        .mock_state
        .update_window(100, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));

    let frame = harness.mock_state.create_window(100).frame();
    assert_eq!(
        frame.min,
        Origin::new(SHIFT_X + 14 + LEFT_DOCK, TEST_MENUBAR_HEIGHT + 6),
        "migrated empty row 0 {frame:?} must land at new viewport origin without double-shifting"
    );
}

/// Newly created virtual rows (`VirtualAdd`) and native spaces (`SpaceCreated`)
/// must spawn at the display's padded, dock-inset viewport origin.
#[test]
fn test_virtual_add_and_space_created_spawn_inside_padded_viewport() {
    const LEFT_DOCK: i32 = 48;
    const NEW_SPACE_ID: u64 = 999;

    let mut harness = TestHarness::new()
        .with_config(asymmetric_padded_config())
        .with_windows(1);
    attach_left_dock_on_display_properties(&mut harness, TEST_DISPLAY_ID, LEFT_DOCK);

    let expected = Origin::new(14 + LEFT_DOCK, TEST_MENUBAR_HEIGHT + 6);
    harness
        .on_iteration(2, move |world, _state| {
            let mut query = world.query::<(&LayoutStrip, &crate::ecs::Position)>();
            let virtual_row = query
                .iter(world)
                .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
                .expect("VirtualAdd created row 1");
            assert_eq!(
                virtual_row.1.0, expected,
                "VirtualAdd strip must start at padded, dock-inset viewport origin"
            );

            let new_space_row = query
                .iter(world)
                .find(|(strip, _)| strip.id() == NEW_SPACE_ID)
                .expect("SpaceCreated spawned strip");
            assert_eq!(
                new_space_row.1.0, expected,
                "SpaceCreated strip must start at padded, dock-inset viewport origin"
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::VirtualAdd),
            },
            Event::SpaceCreated {
                space_id: NEW_SPACE_ID,
            },
        ]);
}

type DynamicDisplayProps =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u32, (DockPosition, Option<i32>)>>>;

fn attach_dynamic_display_properties(
    harness: &mut TestHarness,
    initial: impl IntoIterator<Item = (u32, DockPosition)>,
) -> DynamicDisplayProps {
    use crate::ecs::ReadDisplayProperties;

    let props: DynamicDisplayProps = std::sync::Arc::new(std::sync::Mutex::new(
        initial
            .into_iter()
            .map(|(id, dock)| (id, (dock, None)))
            .collect(),
    ));
    let reader = props.clone();
    harness.world().add_observer(
        move |trigger: On<ReadDisplayProperties>,
              mut displays: Query<(&mut Display, Option<&DockPosition>)>,
              mut commands: Commands| {
            let entity = trigger.event().0;
            let Ok((mut display, current_dock)) = displays.get_mut(entity) else {
                return;
            };
            let Some(&(dock, menubar_height)) = reader.lock().unwrap().get(&display.id()) else {
                return;
            };
            if let Some(height) = menubar_height
                && display.raw_menubar_height() != height
            {
                display.set_menubar_height(height);
            }
            if current_dock != Some(&dock) {
                commands.entity(entity).insert(dock);
            }
        },
    );
    props
}

/// Turning Dock auto-hide on frees bottom space and must grow tiled windows
/// even when `com.apple.dock.prefchanged` arrives before `NSScreen.visibleFrame`
/// has updated; turning it back off via `DockDidRestart` shrinks them again.
#[test]
fn dock_autohide_grows_and_shrinks_tiled_windows() {
    use crate::ecs::display::PendingViewportRefresh;

    const DOCK_HEIGHT: i32 = 90;
    let docked_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT - DOCK_HEIGHT;
    let full_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let mut harness = TestHarness::new().with_windows(2);
    let props = attach_dynamic_display_properties(
        &mut harness,
        [(TEST_DISPLAY_ID, DockPosition::Bottom(DOCK_HEIGHT))],
    );

    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    assert_eq!(
        harness.mock_state.create_window(0).frame().height(),
        docked_height,
        "setup: windows start sized above the visible bottom Dock"
    );

    // 1. `DockDidChangePref` arrives while `NSScreen.visibleFrame` still shows
    // the Dock -> retry timer arms and height stays unchanged.
    harness.world().write_message(Event::DockDidChangePref {
        msg: "autohide enabled".into(),
    });
    harness.advance(Duration::from_millis(50));
    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_some(),
        "lagging DockDidChangePref must arm PendingViewportRefresh"
    );
    assert_eq!(
        harness.mock_state.create_window(0).frame().height(),
        docked_height
    );

    // 2. macOS finishes updating `visibleFrame`; once the 350ms settle timer
    // ticks, both tiled windows grow into the freed space and the retry clears.
    props
        .lock()
        .unwrap()
        .insert(TEST_DISPLAY_ID, (DockPosition::Hidden, None));
    harness.advance(Duration::from_millis(450));
    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_none(),
        "PendingViewportRefresh must clear once the viewport change lands"
    );
    for id in [0, 1] {
        assert_eq!(
            harness.mock_state.create_window(id).frame().height(),
            full_height,
            "window {id} must grow to fill space freed by hidden Dock"
        );
    }

    // 3. Dock comes back on `DockDidRestart` with `visibleFrame` already updated
    // -> windows shrink immediately without arming a retry.
    props
        .lock()
        .unwrap()
        .insert(TEST_DISPLAY_ID, (DockPosition::Bottom(DOCK_HEIGHT), None));
    harness.world().write_message(Event::DockDidRestart {
        msg: "dock restarted".into(),
    });
    harness.advance(Duration::from_millis(100));
    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_none()
    );
    for id in [0, 1] {
        assert_eq!(
            harness.mock_state.create_window(id).frame().height(),
            docked_height,
            "window {id} must shrink above the restored Dock"
        );
    }
}

/// On a multi-display setup, moving the persistent bottom Dock from one display
/// to another fires `ScreenParametersChanged`: the source display's windows must
/// grow while the target display's windows shrink, without arming a retry timer.
#[test]
fn screen_parameters_changed_handles_multidisplay_dock_hop() {
    use crate::ecs::display::PendingViewportRefresh;

    const DOCK_HEIGHT: i32 = 90;

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let props = attach_dynamic_display_properties(
        &mut harness,
        [
            (TEST_DISPLAY_ID, DockPosition::Bottom(DOCK_HEIGHT)),
            (EXT_DISPLAY_ID, DockPosition::Hidden),
        ],
    );

    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        200,
        IRect::new(
            0,
            -EXT_DISPLAY_HEIGHT,
            TEST_WINDOW_WIDTH,
            -EXT_DISPLAY_HEIGHT + 500,
        ),
    );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    let primary_full = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    let ext_full = EXT_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    assert_eq!(
        harness.mock_state.create_window(0).frame().height(),
        primary_full - DOCK_HEIGHT
    );
    assert_eq!(
        harness.mock_state.create_window(200).frame().height(),
        ext_full
    );

    // Dock hops from primary display to external display.
    {
        let mut map = props.lock().unwrap();
        map.insert(TEST_DISPLAY_ID, (DockPosition::Hidden, None));
        map.insert(EXT_DISPLAY_ID, (DockPosition::Bottom(DOCK_HEIGHT), None));
    }
    harness
        .world()
        .write_message(Event::ScreenParametersChanged);
    harness.advance(Duration::from_millis(100));

    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_none()
    );
    assert_eq!(
        harness.mock_state.create_window(0).frame().height(),
        primary_full,
        "primary window must expand when Dock moves away"
    );
    assert_eq!(
        harness.mock_state.create_window(200).frame().height(),
        ext_full - DOCK_HEIGHT,
        "external window must shrink when Dock arrives"
    );
}

/// Toggling a left Dock must shift the strip origin and keep `FullWidthMarker`
/// windows filling the updated usable viewport width.
#[test]
fn left_dock_toggle_shifts_strip_and_resizes_full_width_window() {
    const LEFT_DOCK: i32 = 80;

    let mut harness = TestHarness::new().with_windows(1);
    let props = attach_dynamic_display_properties(
        &mut harness,
        [(TEST_DISPLAY_ID, DockPosition::Left(LEFT_DOCK))],
    );

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::FullWidth),
        },
    ]);
    harness.advance(Duration::from_millis(500));

    let initial = harness.mock_state.create_window(0).frame();
    assert_eq!(initial.min.x, LEFT_DOCK);
    assert_eq!(initial.width(), TEST_DISPLAY_WIDTH - LEFT_DOCK);

    // Hide left Dock -> strip shifts to x = 0 and full-width window widens.
    props
        .lock()
        .unwrap()
        .insert(TEST_DISPLAY_ID, (DockPosition::Hidden, None));
    harness
        .world()
        .write_message(Event::ScreenParametersChanged);
    harness.advance(Duration::from_millis(200));

    let expanded = harness.mock_state.create_window(0).frame();
    assert_eq!(expanded.min.x, 0);
    assert_eq!(expanded.width(), TEST_DISPLAY_WIDTH);
    let entity = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::FullWidthMarker>(entity)
            .is_some(),
        "viewport resize must preserve FullWidthMarker"
    );

    // Restore left Dock -> window shrinks and shifts clear of the Dock.
    props
        .lock()
        .unwrap()
        .insert(TEST_DISPLAY_ID, (DockPosition::Left(LEFT_DOCK), None));
    harness
        .world()
        .write_message(Event::ScreenParametersChanged);
    harness.advance(Duration::from_millis(200));

    let restored = harness.mock_state.create_window(0).frame();
    assert_eq!(restored.min.x, LEFT_DOCK);
    assert_eq!(restored.width(), TEST_DISPLAY_WIDTH - LEFT_DOCK);
}

/// Toggling a left Dock keeps every tiled window's share of the viewport, not
/// only a full-width one's.
#[test]
fn left_dock_toggle_keeps_a_half_width_windows_share() {
    const LEFT_DOCK: i32 = 80;

    let mut harness = TestHarness::new().with_windows(2);
    let left = DockPosition::Left(LEFT_DOCK);
    let props = attach_dynamic_display_properties(&mut harness, [(TEST_DISPLAY_ID, left)]);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::SetWidth(0.5)),
        },
    ]);
    harness.advance(Duration::from_millis(500));

    for (dock, viewport) in [
        (DockPosition::Hidden, TEST_DISPLAY_WIDTH),
        (left, TEST_DISPLAY_WIDTH - LEFT_DOCK),
    ] {
        props.lock().unwrap().insert(TEST_DISPLAY_ID, (dock, None));
        harness
            .world()
            .write_message(Event::ScreenParametersChanged);
        harness.advance(Duration::from_millis(200));
        let width = harness.mock_state.create_window(0).frame().width();
        assert_eq!(width, viewport / 2, "half of a {viewport} px viewport");
    }
}

/// A Dock preference change that does not alter display bounds must expire its
/// `PendingViewportRefresh` retry budget, and a menu bar hiding change must
/// reflow windows into the freed top inset.
#[test]
fn noop_dock_pref_expires_bounded_retry_and_menubar_hidden_reflows() {
    use crate::ecs::display::PendingViewportRefresh;

    let mut harness = TestHarness::new().with_windows(1);
    let props =
        attach_dynamic_display_properties(&mut harness, [(TEST_DISPLAY_ID, DockPosition::Hidden)]);

    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(300));

    // Unrelated Dock pref change (e.g. magnification): retry budget must expire.
    harness.world().write_message(Event::DockDidChangePref {
        msg: "unrelated pref".into(),
    });
    harness.advance(Duration::from_millis(50));
    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_some()
    );
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .world()
            .get_resource::<PendingViewportRefresh>()
            .is_none(),
        "PendingViewportRefresh must expire after its bounded settle + verify budget"
    );

    // Menu bar auto-hide enabled: menubar height drops from TEST_MENUBAR_HEIGHT to 0.
    props
        .lock()
        .unwrap()
        .insert(TEST_DISPLAY_ID, (DockPosition::Hidden, Some(0)));
    harness.world().write_message(Event::MenuBarHiddenChanged {
        msg: "menubar hidden".into(),
    });
    harness.advance(Duration::from_millis(200));

    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(frame.min.y, 0);
    assert_eq!(frame.height(), TEST_DISPLAY_HEIGHT);
}

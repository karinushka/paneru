use std::time::Duration;

use bevy::ecs::query::Has;
use bevy::prelude::*;

use crate::commands::{Command, Direction, Operation};
use crate::config::{Config, MainOptions, WindowParams};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::state::{
    PaneruState, SavedColumn, SavedDisplay, SavedRect, SavedStackItem, SavedStrip, SavedWindow,
    SavedWorkspace,
};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{DockPosition, ReadDisplayProperties, SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::manager::{Display, Origin, Size};
use crate::platform::{ProcessSerialNumber, WorkspaceId};
use crate::tests::{
    EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, TEST_DISPLAY_HEIGHT,
    TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT, TEST_PROCESS_ID, TEST_WINDOW_HEIGHT,
    TEST_WINDOW_WIDTH, TEST_WORKSPACE_ID, TestHarness, find_window_entity,
};
use crate::types::windowset::LayoutOp;

#[test]
fn test_startup_restore_rebuilds_virtual_workspace_layout() {
    let state = PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    };

    let mut harness = TestHarness::new().with_windows(2).with_state(state);

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let active_strips = query
        .iter(world)
        .filter(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
        .map(|(strip, _)| strip)
        .collect::<Vec<_>>();

    assert_eq!(
        active_strips.len(),
        1,
        "exactly one virtual row should be active for the restored workspace"
    );

    let restored = active_strips[0];
    assert_eq!(restored.virtual_index, 1);

    let columns = restored.columns().collect::<Vec<_>>();
    assert_eq!(columns.len(), 2);
    assert!(matches!(columns[0], Column::Single(_)));
    assert!(matches!(columns[1], Column::Single(_)));
}

/// A tabbed-display stack restores as tabbed, with the same active tab.
#[test]
fn test_startup_restore_brings_back_tabbed_display_state() {
    let state = PaneruState {
        version: 3,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Stack(
                    vec![
                        SavedStackItem::Single(saved_window(0)),
                        SavedStackItem::Single(saved_window(1)),
                        SavedStackItem::Single(saved_window(2)),
                    ],
                    Some(saved_window(2)),
                )],
            }],
        }],
    };

    let mut harness = TestHarness::new().with_windows(3).with_state(state);

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let active_entity = find_window_entity(2, world);

    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let restored = query
        .iter(world)
        .find(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
        .map(|(strip, _)| strip)
        .expect("restored workspace should be active");

    assert!(
        restored.is_tabbed_display(active_entity),
        "the restored stack should still be in tabbed display"
    );
    assert_eq!(
        restored.active_tab(active_entity),
        Some(active_entity),
        "the previously-active window should still be the active tab"
    );
}

/// A tabbed stack on a parked row keeps its active tab when switched into,
/// rather than taking the row's first-window fallback focus.
#[test]
fn test_switching_into_a_restored_parked_tabbed_row_keeps_its_active_tab() {
    let state = PaneruState {
        version: 3,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            // Row 1 is active on restore; row 0 (the tabbed stack) stays parked.
            active_virtual_index: Some(1),
            strips: vec![
                SavedStrip {
                    virtual_index: 0,
                    columns: vec![SavedColumn::Stack(
                        vec![
                            SavedStackItem::Single(saved_window(0)),
                            SavedStackItem::Single(saved_window(1)),
                            SavedStackItem::Single(saved_window(2)),
                        ],
                        Some(saved_window(2)),
                    )],
                },
                SavedStrip {
                    virtual_index: 1,
                    columns: vec![SavedColumn::Single(saved_window(3))],
                },
            ],
        }],
    };

    let harness = TestHarness::new().with_windows(4).with_state(state);

    let commands = vec![
        // iteration 0: let startup restore settle.
        Event::MenuOpened { window_id: 100 },
        // iteration 1: switch into the parked tabbed row.
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::First)),
        },
    ];

    harness
        .on_iteration(0, |world, _state| {
            // OS focus starts on window 0, inside the parked row, which would
            // skip the fallback-focus path. Focus row 1's window instead.
            let window0 = crate::tests::harness::find_window_entity(0, world);
            let window3 = crate::tests::harness::find_window_entity(3, world);
            world
                .entity_mut(window0)
                .remove::<crate::ecs::FocusedMarker>();
            world.entity_mut(window3).insert(crate::ecs::FocusedMarker);
        })
        .on_iteration(1, |world, _state| {
            let active_entity = crate::tests::harness::find_window_entity(2, world);

            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let restored = query
                .iter(world)
                .find(|(strip, active)| {
                    strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0 && *active
                })
                .map(|(strip, _)| strip)
                .expect("row 0 should be active after switching into it");

            assert!(
                restored.is_tabbed_display(active_entity),
                "the row should still be in tabbed display after switching into it"
            );
            assert_eq!(
                restored.active_tab(active_entity),
                Some(active_entity),
                "switching into the row must not reset its active tab to the first item"
            );
        })
        .run(commands);
}

/// Round trip through `PaneruState::extract` into a fresh harness: a tabbed
/// stack survives a restart as one unit with the same active tab.
#[test]
fn test_full_extract_and_restore_round_trip_keeps_the_tabbed_group_and_active_tab() {
    use bevy::ecs::hierarchy::ChildOf;
    use bevy::ecs::query::Has;
    use bevy::ecs::system::SystemState;

    use crate::ecs::params::Windows;
    use crate::ecs::state::PaneruState;
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};
    use crate::manager::{Application, Display};

    type StateExtractionState<'w, 's> = SystemState<(
        Query<
            'w,
            's,
            (
                Option<&'static ChildOf>,
                &'static LayoutStrip,
                Has<ActiveWorkspaceMarker>,
            ),
        >,
        Query<'w, 's, (&'static Display, Entity, Has<ActiveDisplayMarker>)>,
        Windows<'w, 's>,
        Query<'w, 's, &'static Application>,
    )>;

    // First "daemon": build a 3-window tabbed stack, active on window 2.
    let mut first = vec![Event::MenuOpened { window_id: 0 }];
    first.extend([
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
    ]);
    let mut harness = TestHarness::new().with_windows(4);
    harness.run(first);

    let extracted = {
        let world = harness.world();
        let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
        let (workspaces, displays, windows, apps) =
            system_state.get(world).expect("failed to get world state");
        PaneruState::extract(&workspaces, &displays, &windows, &apps)
    };

    // Second "daemon", seeded only with the captured state.
    let mut restarted = TestHarness::new().with_windows(4).with_state(extracted);
    for _ in 0..5 {
        restarted.app.update();
    }

    let world = restarted.world();
    let entity0 = find_window_entity(0, world);
    let entity1 = find_window_entity(1, world);
    let entity2 = find_window_entity(2, world);

    let mut strips = world.query::<&LayoutStrip>();
    let strip = strips
        .iter(world)
        .find(|strip| strip.contains(entity2))
        .expect("the restored stack should exist");

    assert!(
        strip.contains(entity0) && strip.contains(entity1),
        "the whole group must survive the restart together, not split apart"
    );
    assert!(
        strip.is_tabbed_display(entity2),
        "the stack must come back in tabbed display, not a plain split view"
    );
    assert_eq!(
        strip.active_tab(entity2),
        Some(entity2),
        "the active tab must be the one it was before the restart, not the first item"
    );
}

#[test]
fn test_startup_restore_keeps_unmatched_windows_on_the_restored_row() {
    let mut harness = TestHarness::new().with_windows(2);

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(0))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<&LayoutStrip>();
    let matching = query
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();

    assert_eq!(
        matching.len(),
        1,
        "restore should keep unmatched windows on row 0 instead of creating VW2"
    );
    assert_eq!(matching[0].virtual_index, 0);

    let windows = matching[0].all_windows();
    assert_eq!(windows.len(), 2);
    assert!(
        windows.contains(&crate::tests::harness::find_window_entity(0, world)),
        "restored row should contain window 0"
    );
    assert!(
        windows.contains(&crate::tests::harness::find_window_entity(1, world)),
        "restored row should contain window 1"
    );
}

#[test]
fn test_startup_restore_keeps_fullscreen_separate_from_unmatched_windows() {
    let mut harness = TestHarness::new().with_windows(2);

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Fullscreen(saved_window(0))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let restored_window = find_window_entity(0, world);
    let unmatched_window = find_window_entity(1, world);
    let mut query = world.query::<&LayoutStrip>();
    let matching = query
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();

    assert_eq!(matching.len(), 2);
    let fullscreen = matching
        .iter()
        .find(|strip| strip.is_fullscreen())
        .expect("fullscreen restore should rebuild a fullscreen strip");
    assert_eq!(fullscreen.all_windows(), vec![restored_window]);
    assert!(
        matching
            .iter()
            .any(|strip| !strip.is_fullscreen() && strip.contains(unmatched_window))
    );
}

#[test]
fn test_startup_restore_prefers_existing_workspace_parent_before_saved_or_active_display() {
    let mut harness = TestHarness::new();

    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        200,
        IRect::from_corners(origin, origin + size),
    );
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(200))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let restored_window = crate::tests::harness::find_window_entity(200, world);
    let restored_entity = {
        let mut query = world.query::<(Entity, &LayoutStrip)>();
        query
            .iter(world)
            .find(|(_, strip)| {
                strip.id() == TEST_WORKSPACE_ID
                    && strip.virtual_index == 0
                    && strip.contains(restored_window)
            })
            .map(|(entity, _)| entity)
            .expect("restored strip should exist")
    };
    let parent = world
        .entity(restored_entity)
        .get::<ChildOf>()
        .expect("restored strip should have a display parent")
        .parent();
    let display = world
        .entity(parent)
        .get::<Display>()
        .expect("parent should be a display");

    assert_eq!(
        display.id(),
        TEST_DISPLAY_ID,
        "stale saved display id should fall back to the display that already owns the native workspace"
    );
}

#[test]
fn test_startup_restore_preserves_saved_display_when_present() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_WIDTH);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: EXT_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(300))],
            }],
        }],
    });

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            let restored_window = crate::tests::harness::find_window_entity(300, world);
            let parent = restored_strip_display_parent(world, EXT_WORKSPACE_ID, 0, restored_window);
            let display = world
                .entity(parent)
                .get::<Display>()
                .expect("parent should be a display");

            assert_eq!(
                display.id(),
                EXT_DISPLAY_ID,
                "restore should keep the exact saved display when it is present"
            );
        })
        .run(commands);
}

/// After a restart with focus on another display, the restored selected row on
/// the external display is shown inside the display's padding and left Dock,
/// where the layout puts every other row.
#[test]
fn test_startup_restore_shows_an_unfocused_display_row_inside_the_padding() {
    let mut harness = TestHarness::new().with_config(padded_config());
    attach_left_dock(&mut harness, EXT_DISPLAY_ID, LEFT_DOCK_WIDTH);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: EXT_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(300))],
            }],
        }],
    });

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
                ext_bounds.min + Origin::new(PAD_LEFT + LEFT_DOCK_WIDTH, PAD_TOP),
                "window frame {frame:?} must start at the padded, dock-inset origin of {ext_bounds:?}"
            );
        })
        .run(vec![Event::MenuOpened { window_id: 300 }]);
}

/// A restored row that starts out parked takes its place inside the display's
/// padding and left Dock when the user switches to it.
#[test]
fn test_startup_restore_shows_a_parked_row_inside_the_padding() {
    let row = |virtual_index, window_id| SavedStrip {
        virtual_index,
        columns: vec![SavedColumn::Single(saved_window(window_id))],
    };
    let mut harness = TestHarness::new()
        .with_config(padded_config())
        .with_windows(2)
        .with_state(PaneruState {
            version: 2,
            timestamp: 123_456_789,
            active_display_id: Some(TEST_DISPLAY_ID),
            displays: vec![saved_display(TEST_DISPLAY_ID, true)],
            workspaces: vec![SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![row(0, 0), row(1, 1)],
            }],
        });
    attach_left_dock(&mut harness, TEST_DISPLAY_ID, LEFT_DOCK_WIDTH);
    harness
        .on_iteration(1, |_world, state| {
            assert_eq!(
                state.create_window(1).frame().min,
                Origin::new(PAD_LEFT + LEFT_DOCK_WIDTH, TEST_MENUBAR_HEIGHT + PAD_TOP)
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Virtual(Direction::South)),
            },
        ]);
}

#[test]
fn test_startup_restore_keeps_current_native_workspace_active_across_multiple_workspaces() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(ext_origin, ext_origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![
            saved_display(TEST_DISPLAY_ID, true),
            saved_display(EXT_DISPLAY_ID, false),
        ],
        workspaces: vec![
            SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(100))],
                }],
            },
            SavedWorkspace {
                workspace_id: EXT_WORKSPACE_ID,
                display_id: Some(EXT_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(300))],
                }],
            },
        ],
    });

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            let mut query = world.query::<(
                &LayoutStrip,
                Has<crate::ecs::ActiveWorkspaceMarker>,
                Has<crate::ecs::SelectedVirtualMarker>,
            )>();
            let restored = query
                .iter(world)
                .filter(|(strip, _, _)| {
                    (strip.id() == TEST_WORKSPACE_ID || strip.id() == EXT_WORKSPACE_ID)
                        && strip.virtual_index == 0
                        && !strip.all_windows().is_empty()
                })
                .collect::<Vec<_>>();

            assert_eq!(
                restored.iter().filter(|(_, active, _)| *active).count(),
                1,
                "restore should keep one global active native workspace"
            );
            assert!(
                restored
                    .iter()
                    .any(|(strip, active, selected)| strip.id() == TEST_WORKSPACE_ID
                        && *active
                        && *selected)
            );
            assert!(
                restored
                    .iter()
                    .any(|(strip, active, selected)| strip.id() == EXT_WORKSPACE_ID
                        && !*active
                        && *selected)
            );
        })
        .run(commands);
}

#[test]
fn test_restore_resource_is_removed_after_grace_period() {
    let mut harness = TestHarness::new().with_windows(1);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(0))],
        }]));

    // Well inside the two-second default grace period.
    harness.advance(Duration::from_millis(500));

    assert!(
        harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );

    // And comfortably past the far end of it.
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
    assert!(!harness.app.world().contains_resource::<PaneruState>());
}

#[test]
fn test_startup_restore_disabled_by_config_keeps_normal_layout() {
    let config = Config::try_from(
        r"
[options]

[restore]
enabled = false

[bindings]
",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(0))],
        }]));

    for _ in 0..5 {
        harness.app.update();
    }

    assert!(
        !harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
    assert!(!harness.app.world().contains_resource::<PaneruState>());

    let world = harness.world();
    let mut query = world.query::<&LayoutStrip>();
    assert!(
        query
            .iter(world)
            .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0)
    );
    assert!(
        !query
            .iter(world)
            .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
    );
}

#[test]
fn test_startup_restore_uses_first_restored_row_when_active_metadata_is_missing() {
    let mut harness = TestHarness::new().with_windows(1);
    let mut state = state_with_strips(vec![SavedStrip {
        virtual_index: 2,
        columns: vec![SavedColumn::Single(saved_window(0))],
    }]);
    state.workspaces[0].active_virtual_index = None;
    harness.world().insert_resource(state);

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let active_strips = query
        .iter(world)
        .filter(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
        .map(|(strip, _)| strip)
        .collect::<Vec<_>>();

    assert_eq!(active_strips.len(), 1);
    assert_eq!(active_strips[0].virtual_index, 2);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "startup session restoration should not show a workspace switch popup"
    );
}

#[test]
fn test_startup_restore_overrides_floating_config_for_matched_window() {
    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(0))],
        }]));

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let restored_window = crate::tests::harness::find_window_entity(0, world);
    assert!(
        world.entity(restored_window).get::<Unmanaged>().is_none(),
        "matched restore windows should not inherit floating config"
    );
}

#[test]
fn test_late_startup_window_restores_during_grace_period() {
    let mut harness = TestHarness::new();
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(99))],
        }]));

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
    ];

    harness
        .on_iteration(1, move |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());

            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, |world, _state| {
            let restored_window = find_window_entity(99, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let restored = query
                .iter(world)
                .find(|(strip, active)| {
                    strip.id() == TEST_WORKSPACE_ID
                        && strip.virtual_index == 1
                        && *active
                        && strip.contains(restored_window)
                })
                .map(|(strip, _)| strip);

            assert!(
                restored.is_some(),
                "late startup window should restore into saved row"
            );
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "late startup restoration should not show a workspace switch popup"
            );
        })
        .on_iteration(3, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(messages.iter(world).any(|message| message.0 == "1"));
        })
        .on_iteration(4, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(messages.iter(world).any(|message| message.0 == "2"));
        })
        .run(commands);
}

#[test]
fn test_startup_restore_keeps_one_selected_row_and_hides_inactive_rows() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![
                SavedStrip {
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(0))],
                },
                SavedStrip {
                    virtual_index: 1,
                    columns: vec![SavedColumn::Single(saved_window(1))],
                },
            ],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(
        &LayoutStrip,
        Has<crate::ecs::ActiveWorkspaceMarker>,
        Has<crate::ecs::SelectedVirtualMarker>,
        Option<&PreviousStripPosition>,
    )>();
    let restored = query
        .iter(world)
        .filter(|(strip, _, _, _)| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();
    let active = restored
        .iter()
        .filter(|(strip, active, _, _)| *active && strip.virtual_index == 1)
        .count();
    let selected = restored
        .iter()
        .filter(|(_, _, selected, _)| *selected)
        .count();
    let inactive = restored.iter().find(|(strip, active, _, previous)| {
        strip.virtual_index == 0 && !*active && previous.is_some()
    });

    assert_eq!(active, 1);
    assert_eq!(selected, 1);
    assert!(
        inactive.is_some(),
        "inactive restored rows should be hidden with previous position"
    );
}

/// On a display that isn't the active one, the row its space showed is still
/// the one it shows, even when a parked row 0 is restored after the shown row.
#[test]
fn test_startup_restore_keeps_the_shown_row_of_another_display() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    for window in [300, 301] {
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            EXT_WORKSPACE_ID,
            window,
            IRect::from_corners(ext_origin, ext_origin + size),
        );
    }
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![
            saved_display(TEST_DISPLAY_ID, true),
            saved_display(EXT_DISPLAY_ID, false),
        ],
        workspaces: vec![
            SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(100))],
                }],
            },
            SavedWorkspace {
                workspace_id: EXT_WORKSPACE_ID,
                display_id: Some(EXT_DISPLAY_ID),
                active_virtual_index: Some(1),
                strips: vec![
                    SavedStrip {
                        virtual_index: 1,
                        columns: vec![SavedColumn::Single(saved_window(301))],
                    },
                    SavedStrip {
                        virtual_index: 0,
                        columns: vec![SavedColumn::Single(saved_window(300))],
                    },
                ],
            },
        ],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut rows = world
        .query::<(
            &LayoutStrip,
            Has<crate::ecs::SelectedVirtualMarker>,
            Option<&PreviousStripPosition>,
        )>()
        .iter(world)
        .filter(|(strip, _, _)| strip.id() == EXT_WORKSPACE_ID)
        .map(|(strip, selected, previous)| {
            (
                strip.virtual_index,
                selected,
                previous.is_some(),
                strip.all_windows(),
            )
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(index, _, _, _)| *index);
    let rows = rows
        .into_iter()
        .map(|(index, selected, parked, windows)| {
            let ids = windows
                .iter()
                .filter_map(|entity| world.get::<crate::manager::Window>(*entity))
                .map(|window| window.id())
                .collect::<Vec<_>>();
            (index, selected, parked, ids)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![(0, false, true, vec![300]), (1, true, false, vec![301])]
    );
}

/// Moving a window with `Stay` onto a missing row 0 while row 1 is active must
/// park row 0 without stealing `SelectedVirtualMarker` from row 1.
#[test]
fn test_virtual_move_stay_to_parked_row_zero_keeps_shown_row() {
    use crate::commands::MoveFocus;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    // Move both windows to row 1 (first Stay, then Follow), then remove empty
    // row 0 so moving one window back to 0 with Stay spawns a parked row 0.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    });
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(200));
    let empty_zero = {
        let world = harness.world();
        let mut q = world.query::<(Entity, &LayoutStrip)>();
        q.iter(world)
            .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0)
            .map(|(entity, strip)| {
                assert_eq!(strip.len(), 0, "row 0 should be empty");
                entity
            })
            .expect("empty row 0 exists")
    };
    harness.world().entity_mut(empty_zero).despawn();

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(0, MoveFocus::Stay)),
    });
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    let mut rows = world
        .query::<(
            &LayoutStrip,
            Has<crate::ecs::SelectedVirtualMarker>,
            Option<&PreviousStripPosition>,
        )>()
        .iter(world)
        .filter(|(strip, _, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, selected, previous)| {
            (
                strip.virtual_index,
                selected,
                previous.is_some(),
                strip.len(),
            )
        })
        .collect::<Vec<_>>();
    rows.sort_unstable_by_key(|(index, _, _, _)| *index);
    assert_eq!(rows, vec![(0, false, true, 1), (1, true, false, 1)]);
}

/// Restore consumes row 0's windows onto the saved rows, which empties row 0.
/// Despawning it there left the restored space numbered from "2", so the
/// emptied baseline row is kept.
#[test]
fn test_startup_restore_keeps_emptied_baseline_row() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let mut rows = query
        .iter(world)
        .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, active)| (strip.virtual_index, strip.all_windows().len(), active))
        .collect::<Vec<_>>();
    rows.sort_unstable();

    assert_eq!(
        rows,
        vec![(0, 0, false), (1, 2, true)],
        "restore should keep the emptied row 0 alongside the restored row 1"
    );
}

/// With `reap_empty_workspaces` enabled, `reap_empty_virtual_workspaces` must
/// not despawn baseline row 0 while `SessionRestore` is still active.
#[test]
fn test_startup_restore_keeps_emptied_baseline_row_with_reaping_enabled() {
    let config: Config = (
        MainOptions {
            reap_empty_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let mut rows = query
        .iter(world)
        .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, active)| (strip.virtual_index, strip.all_windows().len(), active))
        .collect::<Vec<_>>();
    rows.sort_unstable();

    assert_eq!(
        rows,
        vec![(0, 0, false), (1, 2, true)],
        "reaping must stay suppressed while SessionRestore is active"
    );
}

/// When session restore keeps an emptied baseline row 0 on a workspace whose
/// active virtual row is > 0, row 0 must be parked off-screen with a
/// `PreviousStripPosition` (and without `SelectedVirtualMarker`), so that
/// moving windows to row 0 positions them properly on or off screen.
#[test]
fn test_emptied_baseline_row_is_parked_and_repositions_moved_windows() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            auto_center: Some(false),
            continuous_swipe: Some(true),
            virtual_workspace_animations: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMove(
                crate::commands::Direction::South,
                crate::commands::MoveFocus::Follow,
            )),
        },
    ];

    let mut display = saved_display(TEST_DISPLAY_ID, true);
    display.workspace_ids = vec![TEST_WORKSPACE_ID, 200];

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            bevy::math::IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, 200],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(1, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(2, 200, |_| {});
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![display],
        workspaces: vec![
            SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    virtual_index: 0,
                    columns: vec![
                        SavedColumn::Single(saved_window(0)),
                        SavedColumn::Single(saved_window(1)),
                    ],
                }],
            },
            SavedWorkspace {
                workspace_id: 200,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(1),
                strips: vec![SavedStrip {
                    virtual_index: 1,
                    columns: vec![SavedColumn::Single(saved_window(2))],
                }],
            },
        ],
    });

    let parked_origin = bevy::math::IVec2::new(
        TEST_DISPLAY_WIDTH - crate::ecs::layout::PARKED_STRIP_SLIVER,
        TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
    );
    let visible_origin = bevy::math::IVec2::new(0, TEST_MENUBAR_HEIGHT);

    harness
        .on_iteration(0, move |world, _state| {
            assert_eq!(
                workspace_rows_state(world, 200),
                vec![
                    (0, parked_origin, false, false, Some(visible_origin)),
                    (1, parked_origin, false, true, Some(visible_origin)),
                ],
                "emptied baseline row 0 must be parked with PreviousStripPosition and not selected"
            );
        })
        .on_iteration(1, |world, _state| {
            let win0 = find_window_entity(0, world);
            assert!(world.get::<crate::ecs::Position>(win0).unwrap().0.x > 0);
        })
        .on_iteration(2, move |world, _state| {
            let win0 = find_window_entity(0, world);
            assert_eq!(
                world.get::<crate::ecs::Position>(win0).unwrap().0,
                visible_origin,
                "moving window 0 to a new virtual row must reposition it even when relative LayoutPosition stays (0, 0)"
            );
        })
        .run(commands);
}

/// A saved window that currently lives on another Space must stay there:
/// restore must not pull it into the strip of the Space it was saved under.
#[test]
fn test_startup_restore_keeps_window_on_its_current_space() {
    let mut display = saved_display(TEST_DISPLAY_ID, true);
    display.workspace_ids = vec![TEST_WORKSPACE_ID, 200];

    let mut harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            bevy::math::IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, 200],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(1, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(2, 200, |_| {});
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![display],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(2)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let win0 = find_window_entity(0, world);
    let win1 = find_window_entity(1, world);
    let win2 = find_window_entity(2, world);
    let mut query = world.query::<&LayoutStrip>();
    let strips = query.iter(world).collect::<Vec<_>>();

    let strip_of_win2 = strips
        .iter()
        .find(|strip| strip.contains(win2))
        .expect("window 2 must still be in a strip");
    assert_eq!(strip_of_win2.id(), 200, "window 2 must stay on its Space");

    let row0 = strips
        .iter()
        .find(|strip| strip.id() == 200 && strip.virtual_index == 0)
        .expect("row 0 of the window's Space must still exist");
    assert!(row0.contains(win2));

    let restored = strips
        .iter()
        .find(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
        .expect("saved row 1 must be restored");
    assert_eq!(restored.all_windows(), vec![win0, win1]);
}

fn workspace_rows_state(
    world: &mut World,
    workspace_id: WorkspaceId,
) -> Vec<(
    u32,
    bevy::math::IVec2,
    bool,
    bool,
    Option<bevy::math::IVec2>,
)> {
    let mut query = world.query::<(
        &LayoutStrip,
        &crate::ecs::Position,
        Has<crate::ecs::ActiveWorkspaceMarker>,
        Has<crate::ecs::SelectedVirtualMarker>,
        Option<&PreviousStripPosition>,
    )>();
    let mut rows = query
        .iter(world)
        .filter(|(strip, _, _, _, _)| strip.id() == workspace_id)
        .map(|(strip, pos, active, selected, prev)| {
            (
                strip.virtual_index,
                pos.0,
                active,
                selected,
                prev.map(|p| p.origin),
            )
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(idx, ..)| *idx);
    rows
}

const PAD_TOP_U16: u16 = 6;
const PAD_RIGHT_U16: u16 = 8;
const PAD_BOTTOM_U16: u16 = 10;
const PAD_LEFT_U16: u16 = 14;
const PAD_TOP: i32 = PAD_TOP_U16 as i32;
const PAD_LEFT: i32 = PAD_LEFT_U16 as i32;
const LEFT_DOCK_WIDTH: i32 = 72;

fn padded_config() -> Config {
    let options = MainOptions {
        padding_top: Some(PAD_TOP_U16),
        padding_right: Some(PAD_RIGHT_U16),
        padding_bottom: Some(PAD_BOTTOM_U16),
        padding_left: Some(PAD_LEFT_U16),
        ..MainOptions::default()
    };
    (options, vec![]).into()
}

fn attach_left_dock(harness: &mut TestHarness, display_id: u32, width: i32) {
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

fn saved_display(display_id: u32, active: bool) -> SavedDisplay {
    SavedDisplay {
        uuid: None,
        display_id,
        bounds: SavedRect {
            min_x: 0,
            min_y: TEST_MENUBAR_HEIGHT,
            max_x: TEST_DISPLAY_WIDTH,
            max_y: TEST_DISPLAY_HEIGHT,
        },
        active,
        workspace_ids: vec![TEST_WORKSPACE_ID],
    }
}

fn state_with_strips(strips: Vec<SavedStrip>) -> PaneruState {
    PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips,
        }],
    }
}

fn restored_strip_display_parent(
    world: &mut World,
    workspace_id: WorkspaceId,
    virtual_index: u32,
    window: Entity,
) -> Entity {
    let mut query = world.query::<(Entity, &LayoutStrip)>();
    let restored_entity = query
        .iter(world)
        .find(|(_, strip)| {
            strip.id() == workspace_id
                && strip.virtual_index == virtual_index
                && strip.contains(window)
        })
        .map(|(entity, _)| entity)
        .expect("restored strip should exist");
    world
        .entity(restored_entity)
        .get::<ChildOf>()
        .expect("restored strip should have a display parent")
        .parent()
}

fn saved_window(window_id: i32) -> SavedWindow {
    SavedWindow {
        width_ratio: None,
        window_id,
        pid: TEST_PROCESS_ID,
        psn: ProcessSerialNumber { high: 1, low: 2 },
        bundle_id: "test".to_string(),
        title: String::new(),
        identifier: String::new(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
    }
}

#[test]
fn test_new_window_during_grace_does_not_clobber_user_workspace_switch() {
    let mut state = state_with_strips(vec![
        SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(0))],
        },
        SavedStrip {
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(1))],
        },
    ]);
    state.workspaces[0].active_virtual_index = Some(1);

    let commands = vec![
        Event::MenuOpened { window_id: 1 },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut harness = TestHarness::new().with_windows(2);
    harness.world().insert_resource(state);

    harness
        .on_iteration(1, |world, _state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let active_idx = query
                .iter(world)
                .find_map(|(strip, active)| {
                    (strip.id() == TEST_WORKSPACE_ID && active).then_some(strip.virtual_index)
                })
                .expect("active strip should exist");
            assert_eq!(active_idx, 0, "user switched to row 0 during grace");
        })
        .on_iteration(2, |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                2,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let strips = query
                .iter(world)
                .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
                .collect::<Vec<_>>();

            let active = strips
                .iter()
                .filter(|(_, active)| *active)
                .collect::<Vec<_>>();
            assert_eq!(active.len(), 1);
            assert_eq!(
                active[0].0.virtual_index, 0,
                "spawning a new window during grace must not yank focus back to saved row 1"
            );
            assert!(
                active[0].0.contains(win0) && active[0].0.contains(win2),
                "new window should land on the user's active row 0 alongside window 0"
            );
            assert!(
                strips.iter().any(|(strip, active)| strip.virtual_index == 1
                    && !*active
                    && strip.contains(win1)),
                "window 1 should remain on parked row 1"
            );
        })
        .run(commands);
}

fn assert_active_and_selected_row(
    world: &mut World,
    expected_index: u32,
    parked: &[(Entity, u32)],
) {
    let mut query = world.query::<(
        &LayoutStrip,
        Has<crate::ecs::ActiveWorkspaceMarker>,
        Has<crate::ecs::SelectedVirtualMarker>,
        Option<&PreviousStripPosition>,
    )>();
    let rows = query
        .iter(world)
        .filter(|(strip, _, _, _)| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();
    assert_eq!(
        rows.iter()
            .filter(|(_, active, _, _)| *active)
            .map(|(strip, _, _, _)| strip.virtual_index)
            .collect::<Vec<_>>(),
        vec![expected_index]
    );
    assert_eq!(
        rows.iter()
            .filter(|(_, _, selected, _)| *selected)
            .map(|(strip, _, _, _)| strip.virtual_index)
            .collect::<Vec<_>>(),
        vec![expected_index]
    );
    for &(window, index) in parked {
        assert_eq!(
            rows.iter()
                .flat_map(|(strip, _, _, _)| strip.all_windows())
                .filter(|entity| *entity == window)
                .count(),
            1
        );
        assert!(rows.iter().any(|(strip, active, selected, previous)| {
            strip.virtual_index == index
                && !*active
                && !*selected
                && previous.is_some()
                && strip.contains(window)
        }));
    }
}

#[test]
fn test_late_window_during_grace_keeps_client_view_and_restored_windows() {
    for has_restored_window in [false, true] {
        let mut strips = vec![SavedStrip {
            virtual_index: 2,
            columns: vec![SavedColumn::Single(saved_window(99))],
        }];
        if has_restored_window {
            strips.push(SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(0))],
            });
        }
        let mut state = state_with_strips(strips);
        if !has_restored_window {
            state.workspaces[0].active_virtual_index = Some(2);
        }
        let mut harness = if has_restored_window {
            TestHarness::new().with_windows(1)
        } else {
            TestHarness::new()
        };
        harness.world().insert_resource(state);
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Layout(vec![LayoutOp::View {
                    workspace: 2,
                    snap: true,
                    space: None,
                }]),
            },
            Event::Command {
                command: Command::PrintState,
            },
        ];

        harness
            .on_iteration(0, move |world, _state| {
                assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
                if has_restored_window {
                    let win0 = find_window_entity(0, world);
                    let mut query = world.query::<&LayoutStrip>();
                    assert!(query.iter(world).any(|strip| {
                        strip.id() == TEST_WORKSPACE_ID
                            && strip.virtual_index == 0
                            && strip.contains(win0)
                    }));
                }
            })
            .on_iteration(1, |world, state| {
                assert_active_and_selected_row(world, 1, &[]);
                let origin = Origin::new(0, 0);
                let window = state.spawn_window(
                    TEST_PROCESS_ID,
                    TEST_WORKSPACE_ID,
                    99,
                    IRect::from_corners(
                        origin,
                        origin + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
                    ),
                );
                world.trigger(SpawnWindowTrigger(vec![window]));
            })
            .on_iteration(2, move |world, _state| {
                assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
                let mut parked = vec![(find_window_entity(99, world), 2)];
                if has_restored_window {
                    parked.push((find_window_entity(0, world), 0));
                }
                assert_active_and_selected_row(world, 1, &parked);
            })
            .run(commands);
    }
}

#[test]
fn test_late_window_during_grace_keeps_user_moves_and_active_row() {
    let mut state = state_with_strips(vec![
        SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(0))],
        },
        SavedStrip {
            virtual_index: 2,
            columns: vec![SavedColumn::Single(saved_window(99))],
        },
    ]);
    state.workspaces[0].active_virtual_index = Some(2);

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(
                1,
                crate::commands::MoveFocus::Follow,
            )),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut harness = TestHarness::new().with_windows(1);
    harness.world().insert_resource(state);

    harness
        .on_iteration(1, |world, _state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let win0 = find_window_entity(0, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
                .expect("active strip should exist");
            assert_eq!(active.0.virtual_index, 1);
            assert!(active.0.contains(win0));
        })
        .on_iteration(2, |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win99 = find_window_entity(99, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let strips = query
                .iter(world)
                .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
                .collect::<Vec<_>>();

            let active = strips
                .iter()
                .filter(|(_, active)| *active)
                .collect::<Vec<_>>();
            assert_eq!(active.len(), 1);
            assert_eq!(
                active[0].0.virtual_index, 1,
                "late restored window must not steal focus from the user's active row"
            );
            assert!(
                active[0].0.contains(win0),
                "already-restored window 0 must stay on row 1 where the user moved it"
            );
            assert!(
                strips.iter().any(|(strip, active)| strip.virtual_index == 2
                    && !*active
                    && strip.contains(win99)),
                "late window 99 should restore onto parked saved row 2"
            );
        })
        .run(commands);
}

#[test]
fn test_late_window_respects_user_switch_after_empty_initial_restore() {
    let mut state = state_with_strips(vec![SavedStrip {
        virtual_index: 2,
        columns: vec![SavedColumn::Single(saved_window(99))],
    }]);
    state.workspaces[0].active_virtual_index = Some(2);

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::VirtualAdd),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut harness = TestHarness::new();
    harness.world().insert_resource(state);

    harness
        .on_iteration(1, |world, _state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let active_idx = query
                .iter(world)
                .find_map(|(strip, active)| {
                    (strip.id() == TEST_WORKSPACE_ID && active).then_some(strip.virtual_index)
                })
                .expect("active strip should exist");
            assert_eq!(active_idx, 1, "user switched to newly created row 1");
        })
        .on_iteration(2, |world, state| {
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            let win99 = find_window_entity(99, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let strips = query
                .iter(world)
                .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
                .collect::<Vec<_>>();

            let active = strips
                .iter()
                .filter(|(_, active)| *active)
                .collect::<Vec<_>>();
            assert_eq!(active.len(), 1);
            assert_eq!(
                active[0].0.virtual_index, 1,
                "late restored window must not steal focus after user navigated during grace"
            );
            assert!(
                strips.iter().any(|(strip, active)| strip.virtual_index == 2
                    && !*active
                    && strip.contains(win99)),
                "late window 99 should land on parked saved row 2"
            );
        })
        .run(commands);
}

#[test]
fn test_late_window_merges_into_existing_row_without_inheriting_floating_rule() {
    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let state = state_with_strips(vec![SavedStrip {
        virtual_index: 0,
        columns: vec![
            SavedColumn::Single(saved_window(0)),
            SavedColumn::Single(saved_window(99)),
        ],
    }]);

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness.world().insert_resource(state);

    harness
        .on_iteration(1, |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win99 = find_window_entity(99, world);
            assert!(
                world.entity(win99).get::<Unmanaged>().is_none(),
                "late restored window must not inherit floating config after pruning its key"
            );
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
                .expect("active strip should exist");
            assert_eq!(active.0.virtual_index, 0);
            assert!(active.0.contains(win0) && active.0.contains(win99));
        })
        .run(commands);
}

#[test]
fn test_startup_waits_for_the_screen_to_be_unlocked() {
    let (_sender, receiver) = crate::events::EventSender::new();
    let polls = std::cell::Cell::new(0);
    let locked = || {
        polls.set(polls.get() + 1);
        polls.get() <= 3
    };
    assert!(crate::wait_for_unlock(
        &receiver,
        locked,
        Duration::from_millis(1)
    ));
    assert_eq!(polls.get(), 4, "it looks again until the lock is gone");
}

#[test]
fn test_startup_goes_on_at_once_when_the_screen_is_unlocked() {
    let (_sender, receiver) = crate::events::EventSender::new();
    assert!(crate::wait_for_unlock(
        &receiver,
        || false,
        Duration::from_secs(60)
    ));
}

#[test]
fn test_startup_waiting_for_the_unlock_quits_when_asked() {
    let (sender, receiver) = crate::events::EventSender::new();
    sender.send(crate::events::Event::Exit).unwrap();
    assert!(!crate::wait_for_unlock(
        &receiver,
        || true,
        Duration::from_millis(1)
    ));
}

/// A layout saved on workspace 7 of one display and 2 of another comes back
/// as 1 on each: the rows the windows were taken from go once the restore is
/// over, the other display's too, and the numbers close up, so keys don't
/// step into an empty first row nothing shows.
#[test]
fn test_a_restore_onto_high_numbers_closes_up_to_one_on_each_display() {
    let config = Config::try_from(
        r"
[options]
reap_empty_workspaces = true
renumber_workspaces = true

[bindings]
",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(ext_origin, ext_origin + size),
    );
    let saved = |workspace_id, display_id, index, window| SavedWorkspace {
        workspace_id,
        display_id: Some(display_id),
        active_virtual_index: Some(index),
        strips: vec![SavedStrip {
            virtual_index: index,
            columns: vec![SavedColumn::Single(saved_window(window))],
        }],
    };
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![
            saved_display(TEST_DISPLAY_ID, true),
            saved_display(EXT_DISPLAY_ID, false),
        ],
        workspaces: vec![
            saved(TEST_WORKSPACE_ID, TEST_DISPLAY_ID, 6, 100),
            saved(EXT_WORKSPACE_ID, EXT_DISPLAY_ID, 1, 300),
        ],
    });

    harness.advance(Duration::from_secs(3));
    assert!(
        !harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>(),
        "the grace period is over"
    );
    harness.advance(Duration::from_millis(100));

    let world = harness.world();
    let mut query = world.query::<(
        &LayoutStrip,
        Has<crate::ecs::ActiveWorkspaceMarker>,
        Has<crate::ecs::SelectedVirtualMarker>,
    )>();
    let mut rows = query
        .iter(world)
        .map(|(strip, active, selected)| {
            let ids = strip
                .all_windows()
                .iter()
                .filter_map(|entity| world.get::<crate::manager::Window>(*entity))
                .map(|window| window.id())
                .collect::<Vec<_>>();
            (strip.id(), strip.virtual_index, active || selected, ids)
        })
        .collect::<Vec<_>>();
    rows.sort();
    let mut expected = vec![
        (TEST_WORKSPACE_ID, 0, true, vec![100]),
        (EXT_WORKSPACE_ID, 0, true, vec![300]),
    ];
    expected.sort();
    assert_eq!(rows, expected);
}

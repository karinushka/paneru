use std::sync::Arc;
use std::time::Duration;

use bevy::prelude::*;
use objc2_core_foundation::CGPoint;

use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::{Config, MainOptions, WindowParams, parse_command};
use crate::ecs::focus::FocusHistory;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, FocusedMarker, ManualStripOffset,
    NativeFullscreenMarker, Position, Unmanaged, layout::LayoutStrip,
};
use crate::ecs::{RepositionMarker, SpawnWindowTrigger};
use crate::events::Event;
use crate::manager::{Origin, Size, Window};
use crate::platform::{Modifiers, Pid, WinID};
use crate::{assert_focused, assert_window_at, assert_window_size};

use super::*;

// Exercise late AX readiness through the production lifecycle.
#[test]
fn delayed_application_keeps_observer_and_discovers_late_window() {
    use crate::ecs::{BProcess, FreshMarker, Timeout};
    use crate::manager::Application;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 42;
    harness.mock_state.spawn_app(pid, "org.gnu.Emacs", "Emacs");
    let mut wm = harness.mock_state.create_window_manager();
    let state = harness.mock_state.clone();
    wm.expect_new_application()
        .returning(move |process| Ok(state.create_application(process.pid())));
    harness
        .world()
        .insert_resource(crate::manager::WindowManager(Box::new(wm)));
    let process = harness.mock_state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));
    harness.advance(Duration::from_secs(12));
    let world = harness.world();
    let app_entity = world
        .query::<(Entity, &Application)>()
        .iter(world)
        .find(|(_, app)| app.pid() == pid)
        .map(|(entity, _)| entity)
        .expect("timeout must retain application and AX observer");
    assert!(world.get::<FreshMarker>(app_entity).is_none());
    assert!(world.get::<Timeout>(app_entity).is_none());
    assert!(
        world
            .get::<crate::ecs::systems::PendingWindowRecovery>(app_entity)
            .is_some()
    );

    // No second creation/focus event: AX becomes usable after polling expires.
    harness.mock_state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        42,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness.advance(Duration::from_secs(2));
    find_window_entity(42, harness.world());
    harness.advance(Duration::from_secs(2));
    let world = harness.world();
    assert!(
        world
            .get::<crate::ecs::systems::PendingWindowRecovery>(app_entity)
            .is_none(),
        "window discovery must clear post-launch recovery polling"
    );
    assert_eq!(
        world
            .query::<&Window>()
            .iter(world)
            .filter(|w| w.id() == 42)
            .count(),
        1
    );
}

#[derive(Resource, Default)]
struct PagingHapticCount(usize);

fn count_paging_haptics(
    mut requests: MessageReader<crate::ecs::focus::PageHapticRequest>,
    mut count: ResMut<PagingHapticCount>,
) {
    count.0 += requests.read().count();
}

fn with_paging_haptic_counter(mut harness: TestHarness) -> TestHarness {
    harness.app.init_resource::<PagingHapticCount>();
    harness.app.add_systems(PostUpdate, count_paging_haptics);
    harness
}

#[test]
fn native_fullscreen_transition_removes_window_from_original_strip_without_focus_marker() {
    const FULLSCREEN_WORKSPACE_ID: WorkspaceId = TEST_WORKSPACE_ID + 100;

    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |world, state| {
            let focused = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .collect::<Vec<_>>();
            for entity in focused {
                world.entity_mut(entity).remove::<FocusedMarker>();
            }

            state.update_window(0, |window| {
                window.workspace_id = FULLSCREEN_WORKSPACE_ID;
                window.is_full_screen = true;
            });
            state.activate_workspace(TEST_DISPLAY_ID, FULLSCREEN_WORKSPACE_ID, true);
        })
        .on_iteration(1, |world, _state| {
            let fullscreen_window = find_window_entity(0, world);
            let sibling_window = find_window_entity(1, world);
            let mut strips = world.query::<(&LayoutStrip, Option<&NativeFullscreenMarker>)>();

            let original_strip = strips
                .iter(world)
                .find_map(|(strip, marker)| {
                    (strip.id() == TEST_WORKSPACE_ID && marker.is_none()).then_some(strip)
                })
                .expect("original strip");
            assert!(
                !original_strip.contains(fullscreen_window),
                "fullscreen window must not leave a reserved column in the original strip"
            );
            assert!(original_strip.contains(sibling_window));

            let (fullscreen_strip, fullscreen_marker) = strips
                .iter(world)
                .find(|(strip, _)| strip.id() == FULLSCREEN_WORKSPACE_ID)
                .expect("fullscreen strip");
            assert!(fullscreen_strip.contains(fullscreen_window));
            assert!(fullscreen_marker.is_some());
        })
        .on_iteration(2, |world, _state| {
            let fullscreen_window = find_window_entity(0, world);
            let sibling_window = find_window_entity(1, world);
            let mut strips = world.query::<&LayoutStrip>();

            let original_strip = strips
                .iter(world)
                .find(|strip| strip.id() == TEST_WORKSPACE_ID)
                .expect("original strip");
            assert!(original_strip.contains(fullscreen_window));
            assert!(original_strip.contains(sibling_window));
            assert_eq!(
                original_strip
                    .index_of(fullscreen_window)
                    .expect("restored fullscreen window index"),
                0
            );
            assert!(
                strips
                    .iter(world)
                    .all(|strip| strip.id() != FULLSCREEN_WORKSPACE_ID)
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
            Event::SpaceDestroyed {
                space_id: FULLSCREEN_WORKSPACE_ID,
            },
        ]);
}

#[test]
fn frontmost_floating_window_is_focused_after_setup() {
    let mut params = WindowParams::new(".*", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, |world, _state| {
            assert_focused!(world, 0);
            let entity = find_window_entity(0, world);
            assert!(world.entity(entity).contains::<Unmanaged>());
        })
        .run(vec![Event::MenuOpened { window_id: 0 }]);
}

/// Regression: a floating window placed by a grid rule must land at the active
/// display's usable origin (menubar + padding offset), not at (0, 0). Dropping
/// the display bounds origin previously sent grid windows to the primary
/// display's top-left corner (and onto the wrong display in multi-display
/// setups).
#[test]
fn floating_grid_window_uses_active_display_usable_origin() {
    let options = MainOptions {
        padding_left: Some(40),
        padding_top: Some(15),
        ..MainOptions::default()
    };

    let mut params = WindowParams::new(".*", None);
    params.floating = Some(true);
    // Cell (0,0) spanning the full 1x1 grid: origin should equal the usable
    // top-left, independent of the display size.
    params.grid = Some("1:1:0:0:1:1".to_string());
    let config: Config = (options, vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .on_iteration(1, |world, state| {
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let frame = IRect::from_corners(origin, origin + size);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 0, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            // usable origin = (pad_left, menubar + pad_top) = (40, 20 + 15).
            assert_window_at!(world, 0, 40, TEST_MENUBAR_HEIGHT + 15);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn test_dont_focus() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 2
        Event::Command {
            command: Command::PrintState,
        }, // 3
    ];

    let offscreen_right = TEST_DISPLAY_WIDTH - 5;

    let mut params = WindowParams::new(".*", None);
    params.dont_focus = Some(true);
    params.index = Some(100);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let harness = TestHarness::new().with_config(config).with_windows(3);

    harness
        .on_iteration(1, move |world, state| {
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let frame = IRect::from_corners(origin, origin + size);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 3, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, move |world, _| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 3, offscreen_right, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_focus_window_by_number() {
    assert!(parse_command(&["window", "focus", "0"]).is_err());
    let command = parse_command(&["window", "focus", "2"]).unwrap();

    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, _state| assert_focused!(world, 1))
        .on_iteration(2, |world, _state| assert_focused!(world, 1))
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: command.clone(),
            },
            Event::Command {
                command: Command::Window(Operation::Manage),
            },
            Event::Command { command },
        ]);
}

#[test]
fn test_offscreen_windows_preserve_height() {
    let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, move |world, _state| {
            assert_window_size!(world, 4, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 3, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 2, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, expected_height);
        })
        .run(commands);
}

#[test]
fn test_sliver_smaller_than_edge_padding() {
    const PADDING: u16 = 8;
    const SLIVER: u16 = 1;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ];

    let top_edge = TEST_MENUBAR_HEIGHT + i32::from(PADDING);
    let right_edge = TEST_DISPLAY_WIDTH - i32::from(PADDING);
    let offscreen_right = TEST_DISPLAY_WIDTH - i32::from(SLIVER);
    let offscreen_left = i32::from(SLIVER) - TEST_WINDOW_WIDTH;
    let left_edge = i32::from(PADDING);

    let config: Config = (
        MainOptions {
            sliver_width: Some(SLIVER),
            padding_top: Some(PADDING),
            padding_bottom: Some(PADDING),
            padding_left: Some(PADDING),
            padding_right: Some(PADDING),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, left_edge, top_edge);
            assert_window_at!(world, 1, left_edge + TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 2, left_edge + 2 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(3, move |world, _state| {
            assert_window_at!(world, 0, offscreen_left, top_edge);
            assert_window_at!(world, 1, offscreen_left, top_edge);
            assert_window_at!(world, 2, right_edge - 3 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 3, right_edge - 2 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 4, right_edge - TEST_WINDOW_WIDTH, top_edge);
        })
        .run(commands);
}

#[test]
fn test_scrolling() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(commands);
    let world = harness.world();
    assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);

    // Send lift with the swipe; `run` gives each listed event a 500ms window.
    world.write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(80));

    let world = harness.world();
    let first_x = world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == 0)
        .expect("first window")
        .frame()
        .min
        .x;
    assert!((-300..-50).contains(&first_x));
    assert_window_at!(world, 1, first_x + 400, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 2, first_x + 800, TEST_MENUBAR_HEIGHT);
}

#[test]
fn swipe_frame_moves_only_by_finger_displacement() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let initial_x = {
        let world = harness.world();
        world
            .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active workspace")
            .0
            .x
    };
    let world = harness.world();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip is scrolling");
    assert!(scroll.is_user_swiping);
    // The raw touchpad calibration makes 0.04 of a 1024px viewport at the
    // default 0.35 sensitivity 71.68px of direct finger movement.
    assert!(
        (scroll.position - f64::from(initial_x) + 71.68).abs() < 0.01,
        "expected about -72px from the finger, got {}px",
        scroll.position - f64::from(initial_x)
    );
}

#[test]
fn maximum_swipe_deceleration_halves_velocity_in_40ms() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            swipe_deceleration: Some(10.0),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));
    let before = {
        let world = harness.world();
        world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active swipe")
            .velocity
    };
    harness.world().write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(40));
    let world = harness.world();
    let after = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("coast still active")
        .velocity;
    assert!(
        after / before < 0.5,
        "velocity retained {}%",
        after / before * 100.0
    );
}

#[test]
fn swipe_release_velocity_uses_touch_sample_time() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.012,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.008),
    });
    // A busy frame can process an 8ms touch sample in 1ms. The coast must
    // preserve the finger's measured speed, not multiply it by eight.
    harness.advance(Duration::from_millis(1));

    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip is scrolling");
    assert!(
        (scroll.velocity - 2.625).abs() < 0.0001,
        "{}",
        scroll.velocity
    );
}

#[test]
fn near_simultaneous_touch_phase_does_not_create_coast_spike() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.012,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.008),
    });
    harness.advance(Duration::from_millis(20));
    let velocity_before = {
        let world = harness.world();
        world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active swipe")
            .velocity
    };

    // A phase boundary can report a new finger position only 30µs
    // after its anchor. That displacement still moves the strip by hand,
    // but it cannot represent a sustained release speed.
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.009,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.00003),
    });
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let velocity_after = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active swipe")
        .velocity;
    assert!((velocity_after - velocity_before).abs() < 0.0001);
}

#[test]
fn batched_touch_phase_does_not_inflate_coast_speed() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    for (delta, elapsed_secs) in [(0.012, 0.008), (0.009, 0.00003)] {
        harness.world().write_message::<Event>(Event::Swipe {
            delta,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(elapsed_secs),
        });
    }
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active swipe");
    assert!(
        (scroll.velocity - 2.625).abs() < 0.0001,
        "{}",
        scroll.velocity
    );
}

#[test]
fn finger_lift_starts_coasting_on_the_next_frame() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            swipe_deceleration: Some(1.0),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));
    let finger_position = {
        let world = harness.world();
        world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active swipe")
            .position
    };

    harness.world().write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("coast still active");
    assert!(!scroll.is_user_swiping);
    assert!(
        scroll.position < finger_position,
        "coast should move immediately"
    );
}

#[test]
fn resting_fingers_do_not_start_inertia() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));
    let finger_position = {
        let world = harness.world();
        world
            .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active strip")
            .0
            .x
    };

    // The touch is still down; no Up event has arrived even after the old
    // 50ms fallback. Paneru may discard the stale velocity, but cannot coast.
    harness.advance(Duration::from_millis(120));
    let world = harness.world();
    let position = world
        .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip")
        .0
        .x;
    assert_eq!(position, finger_position);
    assert!(
        world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .iter(world)
            .next()
            .is_none(),
        "stale touch state should be discarded"
    );
}

#[test]
fn short_frame_does_not_stop_a_visible_coast() {
    use bevy::time::TimeUpdateStrategy;

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            swipe_deceleration: Some(1.0),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));

    harness
        .world()
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(1)));
    // 60 one-millisecond frames pass the old 50ms timeout. Each frame moves
    // under 5px, though the remaining coast is hundreds of pixels.
    harness.advance(Duration::from_millis(1200));
    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("visible coast must survive short frames");
    assert!(!scroll.is_user_swiping);
    assert!(scroll.velocity > 0.1);
}

#[test]
fn another_finger_landing_during_swipe_preserves_coast_velocity() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.advance(Duration::from_millis(20));
    let velocity_before = {
        let world = harness.world();
        world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("swipe velocity")
            .velocity
    };
    assert!(velocity_before > 0.0);

    harness.world().write_message::<Event>(Event::TouchpadDown);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let scroll = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active swipe");
    assert!(scroll.is_user_swiping);
    assert_eq!(scroll.velocity, velocity_before);
}

#[test]
fn paging_waits_for_distance_then_focuses_without_free_scrolling() {
    let config = Config::try_from(
        "[swipe.gesture]\nfingers_count = 3\npaging = true\npage_distance_cm = 2.0\n",
    )
    .unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(40));
    let world = h.world();
    assert_focused!(world, 0);
    assert_eq!(
        world.query::<&crate::ecs::Scrolling>().iter(world).count(),
        0
    );

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.5,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    let world = h.world();
    assert_focused!(world, 1);
    assert_eq!(
        world.query::<&crate::ecs::Scrolling>().iter(world).count(),
        0
    );
}

#[test]
fn paging_first_reveals_a_mouse_focused_window_clipped_on_the_swipe_side() {
    let config = Config::try_from(
        "[options]\nanimation_speed = 10000.0\n[swipe.gesture]\nfingers_count = 3\npaging = true\n",
    )
    .unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(3));
    h.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
    ]);
    assert!(window_x(h.world(), 0) < 0);

    // Centering window 1 leaves window 0 partly visible on the left. Mouse
    // focus changes to window 0 without moving the strip.
    h.world().write_message::<Event>(Event::MouseMoved {
        point: CGPoint { x: 25.0, y: 400.0 },
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert!(window_x(h.world(), 0) < 0);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert_eq!(window_x(h.world(), 0), 0);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    // A further westward page at the strip edge cannot change anything.
    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);
}

#[test]
fn paging_fast_swipe_keeps_each_step_and_signed_remainder() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 4.5,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.1,
        fingers: 3,
        distance_cm: -0.6,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(40));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -1.9,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
}

#[test]
fn paging_lift_discards_only_fractional_travel() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(40));
    h.world().write_message::<Event>(Event::TouchpadUp);
    h.advance(Duration::from_millis(20));
    h.world().write_message::<Event>(Event::TouchpadDown);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.6,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_ignores_a_stale_focus_request_after_gesture_reset() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world()
        .write_message(crate::ecs::scroll::PageFocusRequest {
            direction: crate::commands::Direction::East,
            generation: 0,
        });
    h.advance(Duration::from_millis(20));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_respects_reversed_direction_and_strip_edges() {
    let config = Config::try_from(
        "[swipe.gesture]\nfingers_count = 3\npaging = true\ndirection = 'Reversed'\n",
    )
    .unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(60));
    assert_focused!(h.world(), 0);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
}

#[test]
fn paging_inactivity_resets_partial_distance() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(200));
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.6,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_haptics_default_on_and_off_setting_only_changes_pulses() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(4));
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    let disabled =
        Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\nhaptics = false\n")
            .unwrap();
    h.world().insert_resource(disabled);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    let enabled =
        Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\nhaptics = true\n")
            .unwrap();
    h.world().insert_resource(enabled);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 2);
}

#[test]
fn keyboard_focus_never_requests_paging_haptics() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(3));
    h.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    assert_focused!(h.world(), 1);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 0);
}

#[test]
fn keyboard_focus_in_same_frame_does_not_stall_later_pages() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(16));
    assert_focused!(h.world(), 1);

    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
        elapsed_secs: None,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
}

/// A swipe leaves the strip coasting; a finger on the touchpad stops it dead.
#[test]
fn test_scrolling_stop() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            // Slow enough to still be coasting a whole command later.
            swipe_deceleration: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.025,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let scroll = world
        .query::<&crate::ecs::Scrolling>()
        .single(world)
        .expect("the strip coasts after a swipe");
    assert!(scroll.velocity > 0.0);
    assert!(!scroll.is_user_swiping);

    world.write_message::<Event>(Event::TouchpadDown);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let scroll = world
        .query::<&crate::ecs::Scrolling>()
        .single(world)
        .expect("new touch is active");
    assert_eq!(scroll.velocity, 0.0);
    assert!(scroll.is_user_swiping);

    harness.advance(Duration::from_millis(120));
    let world = harness.world();
    assert!(
        world
            .query::<&crate::ecs::Scrolling>()
            .iter(world)
            .next()
            .is_none(),
        "idle touch state is discarded without coasting"
    );
}

#[test]
fn test_window_hidden_ratio() {
    let config: Config = (
        MainOptions {
            window_hidden_ratio: Some(0.5),
            animation_speed: Some(10000.0),
            swipe_gesture_fingers: Some(3),
            swipe_sensitivity: Some(0.112),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Focus(Direction::First)),
    });
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let entity = find_window_entity(0, world);
    let window = world.get::<Window>(entity).expect("finding window");
    assert!(window.frame().min.x < 0);
}

/// At `window_hidden_ratio = 1.0` focus moves the strip only for a window that
/// is fully hidden. Center leaves the window next to the centered one just
/// past the viewport edge: fully hidden, so focusing it must bring it into
/// view. The focus arrives the way macOS reports a switch between two windows
/// of the frontmost app: a focus notification with no app switch.
#[test]
fn test_hidden_ratio_one_reveals_a_window_just_past_the_edge() {
    // (window to center, window to focus, focused window's x once in view)
    for (centered, focused, revealed_x) in [(0, 2, TEST_DISPLAY_WIDTH - 512), (2, 0, 0)] {
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Focus(if centered == 0 {
                    Direction::First
                } else {
                    Direction::Last
                })),
            },
            Event::Command {
                command: Command::Window(Operation::Center),
            },
            Event::WindowFocused { window_id: focused },
        ];

        let config: Config = (
            MainOptions {
                window_hidden_ratio: Some(1.0),
                animation_speed: Some(10000.0),
                ..Default::default()
            },
            vec![],
        )
            .into();

        TestHarness::new()
            .with_config(config)
            .with_window(0, |window| window.frame.max.x = 512)
            .with_window(1, |window| window.frame.max.x = 256)
            .with_window(2, |window| window.frame.max.x = 512)
            .on_iteration(2, move |world, state| {
                // The centered window spans 256..768, so the 256 px middle
                // window fills the rest of its side and the outer window
                // starts or ends exactly at the viewport edge.
                assert_window_at!(world, centered, 256, TEST_MENUBAR_HEIGHT);
                let middle = window_x(world, 1);
                assert!(middle == 0 || middle == 768, "middle window at {middle}");
                state.set_focused_window(focused);
            })
            .on_iteration(3, move |world, _state| {
                assert_focused!(world, focused);
                assert_window_at!(world, focused, revealed_x, TEST_MENUBAR_HEIGHT);
            })
            .run(commands);
    }
}

/// A window the running Center animation is about to hide must come into view
/// on focus, the same as when focus arrives after the animation settles.
#[test]
fn test_hidden_ratio_one_reveals_focus_during_center_animation() {
    for center_duration in [Duration::from_secs(3), Duration::from_millis(60)] {
        let config: Config = (
            MainOptions {
                window_hidden_ratio: Some(1.0),
                animation_speed: Some(8.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::First)),
            },
        ]);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(center_duration);
        harness.mock_state.set_focused_window(2);
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 2 });
        harness.advance(Duration::from_secs(3));

        assert_focused!(harness.world(), 2);
        assert_eq!(
            window_x(harness.world(), 2),
            TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH,
            "focus {center_duration:?} into the Center animation"
        );
    }
}

#[test]
fn test_window_swap_brings_focused_into_view() {
    // After Center, id=4 is at the centered position. Swap(Last) bubbles
    // id=4 to column 4 (layout x=1600); with the strip at +312 that would
    // put id=4 off-screen to the right (1912). ensure_visible_in_strip
    // scrolls the strip by exactly the shortfall so id=4 sits at the right
    // edge of the viewport (max.x - width = 624). The strip does NOT
    // re-anchor id=4 to its old centered position — there was room to the
    // right, so it slides there. id=0 takes the slot immediately to the
    // left.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::Last)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let centered = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;
    let right_edge = TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH;

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, centered, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(4, move |world, _state| {
            assert_window_at!(world, 0, right_edge, TEST_MENUBAR_HEIGHT);
            assert_window_at!(
                world,
                4,
                right_edge - TEST_WINDOW_WIDTH,
                TEST_MENUBAR_HEIGHT
            );
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_window_swap_keeps_strip_when_in_view() {
    // Two windows fit the viewport. Swap(West) on the focused (right)
    // window swaps the columns: both new layout slots are still inside the
    // viewport with the strip where it is, so ensure_visible_in_strip does
    // nothing. The per-window animation slides each window into the other's
    // old position.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::West)),
        },
    ];

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_window_at!(world, 1, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 0, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 1);
        })
        .run(commands);
}

#[test]
fn test_rapid_focus_not_swallowed() {
    let mut harness = TestHarness::new().with_windows(5);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ]);

    assert_focused!(harness.world(), 4);

    let focus_west = Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    };
    for _ in 0..3 {
        harness
            .app
            .world_mut()
            .write_message::<Event>(focus_west.clone());
        harness.app.update();
    }

    assert_focused!(harness.world(), 1);
}

#[test]
fn test_stale_focus_event_ignored() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::WindowFocused { window_id: 4 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 1);
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 1);
        })
        .run(commands);
}

#[test]
fn test_repeated_external_focus_reshuffles_already_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 0);

            let mut query = world.query::<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let (entity, _, _) = query
                .iter(world)
                .find(|(_, _, active)| *active)
                .expect("active strip");
            world.commands().entity(entity).insert((
                Position(Origin::new(0, 0)),
                RepositionMarker(Origin::new(-TEST_DISPLAY_WIDTH, 0)),
            ));
        })
        .on_iteration(2, |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_external_focus_reactivates_hidden_virtual_strip_when_marker_is_stale() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 1);
            assert_focused!(world, 0);
        })
        .on_iteration(3, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_external_focus_switch_flashes_workspace_number() {
    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).any(|message| message.0 == "2"),
                "a Paneru workspace command should still flash the destination number"
            );
        })
        .on_iteration(2, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).any(|message| message.0 == "1"),
                "returning to workspace 1 through external focus should flash its number"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
            Event::WindowFocused { window_id: 0 },
        ]);
}

#[test]
fn test_native_space_switch_flashes_workspace_number() {
    let other_space = TEST_WORKSPACE_ID + 1;
    TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, other_space],
        )
        .on_iteration(0, move |_world, state| {
            state.activate_workspace(TEST_DISPLAY_ID, other_space, false);
        })
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).any(|message| message.0 == "Desktop 2"),
                "switching macOS Spaces when multiple Desktops exist should flash the destination Desktop"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
        ]);
}

#[test]
fn test_workspace_popup_uses_final_index_after_activation() {
    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, |world, _state| {
            let display = world
                .query_filtered::<Entity, With<ActiveDisplayMarker>>()
                .single(world)
                .expect("active display");
            let strip = world
                .spawn((
                    LayoutStrip::new(TEST_WORKSPACE_ID, 0),
                    Position(Origin::new(0, 0)),
                    ChildOf(display),
                    ActiveWorkspaceMarker,
                ))
                .id();
            world
                .entity_mut(strip)
                .get_mut::<LayoutStrip>()
                .expect("new strip")
                .virtual_index = 1;
        })
        .on_iteration(1, |world, _state| {
            let active_index = world
                .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
                .single(world)
                .expect("active strip")
                .virtual_index;
            assert_eq!(active_index, 1);
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).any(|message| message.0 == "2"),
                "popup should use the settled index, not the value at marker insertion"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn test_initial_workspace_does_not_flash() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(messages.iter(world).next().is_none());
}

#[test]
fn test_workspace_popup_setting_disables_command_and_external_switch_flashes() {
    let config = Config::try_from("[decorations]\nworkspace_popup_status = false\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "the workspace command should not flash while popups are disabled"
            );
        })
        .on_iteration(2, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "external focus should not flash while popups are disabled"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
            Event::WindowFocused { window_id: 0 },
        ]);
}

#[test]
fn test_workspace_popup_setting_disables_native_space_switch_flash() {
    let config = Config::try_from("[decorations]\nworkspace_popup_status = false\n[bindings]\n")
        .expect("config should parse");
    let other_space = TEST_WORKSPACE_ID + 1;

    TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, other_space],
        )
        .on_iteration(0, move |_world, state| {
            state.activate_workspace(TEST_DISPLAY_ID, other_space, false);
        })
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "macOS Space switches should not flash while popups are disabled"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
        ]);
}

// When the focused window leaves the active strip (e.g. it just became
// floating, or the OS handed focus to an off-strip window), window_focus
// east/west must enter the strip from the appropriate side rather than
// silently doing nothing.
fn focused_window_id(world: &mut World) -> i32 {
    let mut q = world.query::<(&Window, Has<crate::ecs::FocusedMarker>)>();
    q.iter(world)
        .find_map(|(w, f)| f.then_some(w.id()))
        .expect("a focused window")
}

fn entity_to_window_id(world: &mut World, entity: Entity) -> i32 {
    let mut q = world.query::<(&Window, Entity)>();
    q.iter(world)
        .find_map(|(w, e)| (e == entity).then_some(w.id()))
        .expect("entity must be a Window")
}

fn active_strip_first_id(world: &mut World) -> i32 {
    let entity = {
        let mut q = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = q.single(world).expect("a single active strip");
        strip.first().expect("strip should have a column")
    };
    entity_to_window_id(world, entity)
}

fn active_strip_last_id(world: &mut World) -> i32 {
    let entity = {
        let mut q = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = q.single(world).expect("a single active strip");
        strip.last().expect("strip should have a column")
    };
    entity_to_window_id(world, entity)
}

// Strip the currently focused entity out of every LayoutStrip so the
// "focused window not in active strip" condition is reproduced regardless
// of how the harness happened to populate the strip. Without this, the
// init-time duplicate-insertion in the test scheduler keeps the entity in
// the strip and the bug is masked.
fn remove_focused_from_all_strips(world: &mut World) {
    let entity = {
        let mut q = world.query_filtered::<Entity, With<crate::ecs::FocusedMarker>>();
        q.single(world).expect("a single focused entity")
    };
    let mut q = world.query::<&mut LayoutStrip>();
    for mut strip in q.iter_mut(world) {
        while strip.contains(entity) {
            strip.remove(entity);
        }
    }
}

#[test]
fn test_focus_recovers_when_focused_window_is_outside_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            // Make the focused entity genuinely live outside any strip,
            // mirroring the state the user reported: the OS handed focus
            // to a window Paneru doesn't track on its active strip.
            remove_focused_from_all_strips(world);
        })
        .on_iteration(1, |world, _state| {
            // Before the fix: get_window_in_direction returns None because
            // active_strip.index_of(focused) fails for a window that's not
            // in the strip, so East is a silent no-op and focus stays on 0.
            let focused = focused_window_id(world);
            assert_ne!(
                focused, 0,
                "focus must leave the off-strip window 0 when pressing East",
            );
            let expected = active_strip_first_id(world);
            assert_eq!(
                focused, expected,
                "East from outside the strip enters at the first (leftmost) column",
            );
        })
        .run(commands);
}

/// A background native tab that ended up with a column of its own is folded
/// back into the column of the tab that is showing, so the strip stops holding
/// a slot nothing can ever appear in.
#[test]
fn test_stray_background_tab_is_folded_into_the_visible_tab() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    // Window 1 is a background tab of window 0: same app, same frame, and the
    // window server does not report it on screen.
    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(background).insert((position, bounds));

    {
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(strip.len(), 2, "the tabs start out in columns of their own");
    }

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 1, "the stray column is gone");
    assert!(strip.tabbed(background), "the background tab is a tab now");
    assert!(strip.tabbed(leader));
}

/// Ghostty keeps every background tab in the window server's on-screen list,
/// so "not on screen" never becomes true and the fold above cannot fire. What
/// it does do is drop the background tab from its accessibility window list,
/// which is the signal this leans on instead.
#[test]
fn test_on_screen_background_tab_is_folded_into_the_visible_tab() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    // Both windows stay on screen, exactly as the window server reports a
    // Ghostty tab group. Only the app's accessibility list tells them apart.
    harness.mock_state.set_background_tab(1, true);

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(background).insert((position, bounds));

    {
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(strip.len(), 2, "the tabs start out in columns of their own");
    }

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 1, "the stray column is gone");
    assert!(strip.tabbed(background), "the background tab is a tab now");
    assert!(strip.tabbed(leader));
}

/// An app that does not answer an accessibility window list query must not be
/// read as showing nothing: every window of that app would fold into one
/// column.
#[test]
fn test_silent_accessibility_list_does_not_fold_visible_windows() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    harness.mock_state.set_background_tab(0, true);
    harness.mock_state.set_background_tab(1, true);

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let other = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(other).insert((position, bounds));

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 2, "both windows keep their own column");
}

/// Without an overlapping column-top pair on the active strip,
/// `regroup_stray_native_tabs` must not touch `windows_on_screen` or
/// `ax_window_ids` on its periodic timer.
#[test]
fn test_regroup_stray_native_tabs_skips_os_queries_without_overlapping_columns() {
    use crate::manager::{MockWindowManagerApi, WindowManager};
    use std::time::Duration;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    // Replace WindowManager with a strict mock that panics if
    // `windows_on_screen` is called when no columns share a frame.
    let mut wm = MockWindowManagerApi::new();
    wm.expect_windows_on_screen().never();
    wm.expect_screen_locked().returning(|| false);
    wm.expect_window_is_unordered().returning(|_| false);
    wm.expect_present_displays().returning(Vec::new);
    harness
        .app
        .world_mut()
        .insert_resource(WindowManager(Box::new(wm)));

    // Advance past the 1-second CLOSED_WINDOW_CHECK_FREQ timer.
    harness.advance(Duration::from_millis(1100));
}

/// Separate off-screen columns of the same app and width are clamped onto the
/// same edge sliver; if one is absent from `windows_on_screen` (for example on
/// another macOS Space after a cross-space setup restore), `regroup_stray_native_tabs`
/// must not fold them into a fake native tab group.
#[test]
fn test_regroup_stray_native_tabs_ignores_offscreen_sliver_overlap() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};
    use crate::manager::{Origin, Size};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let sliver = harness.app.world().resource::<Config>().sliver_width();
    let right_sliver = Origin::new(TEST_DISPLAY_WIDTH - sliver, TEST_MENUBAR_HEIGHT);
    let left_sliver = Origin::new(-TEST_WINDOW_WIDTH + sliver, TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);

    for edge in [right_sliver, left_sliver] {
        let world = harness.app.world_mut();
        let w0 = find_window_entity(0, world);
        let w1 = find_window_entity(1, world);
        world.entity_mut(w0).insert((Position(edge), Bounds(size)));
        world.entity_mut(w1).insert((Position(edge), Bounds(size)));

        world
            .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
            .expect("the regrouping system runs");

        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(
            strip.len(),
            2,
            "off-screen sliver overlap at {edge:?} must not merge unrelated windows"
        );
        assert!(!strip.tabbed(w0));
        assert!(!strip.tabbed(w1));
    }
}

/// While a `SessionRestore` grace period is active, scheduled
/// `regroup_stray_native_tabs` must wait before folding overlapping windows.
#[test]
fn test_regroup_stray_native_tabs_skips_during_session_restore() {
    use std::time::Duration;

    use crate::ecs::restore::SessionRestore;
    use crate::ecs::state::PaneruState;
    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    assert_eq!(
        world.get::<Bounds>(leader).map(|b| b.0),
        world.get::<Bounds>(background).map(|b| b.0),
        "test windows share bounds before overlapping"
    );
    // Avoid touching `Bounds`, which would trigger `position_layout_windows` to
    // re-place column 1 next to column 0 before the periodic timer fires.
    world.entity_mut(background).insert(position.clone());
    world.insert_resource(SessionRestore::for_setup(
        PaneruState {
            version: 3,
            timestamp: 0,
            active_display_id: None,
            displays: Vec::new(),
            workspaces: Vec::new(),
        },
        Duration::from_secs(3),
    ));

    // Advance past the 1-second CLOSED_WINDOW_CHECK_FREQ timer while SessionRestore is active.
    harness.advance(Duration::from_millis(1200));
    {
        let world = harness.app.world_mut();
        assert_eq!(
            world.get::<Position>(background).map(|p| p.0),
            Some(position.0),
            "windows must still overlap so suppression is actually exercised"
        );
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(
            strip.len(),
            2,
            "regroup_stray_native_tabs must stay suppressed during SessionRestore"
        );
    }

    // Once SessionRestore finishes, the next periodic check folds the genuine on-screen stray tab.
    harness.advance(Duration::from_secs(3));
    let world = harness.app.world_mut();
    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(
        strip.len(),
        1,
        "after SessionRestore ends, on-screen stray tab should be folded"
    );
    assert!(strip.tabbed(leader));
    assert!(strip.tabbed(background));
}

/// An app with native tabs answers "which window is focused?" with whichever
/// member of the tab group it decided to show, so the id on a focus event can
/// already be out of date. Paneru has to follow the app to that window; drop
/// the event and the strip stays parked where it was, which is what makes
/// Cmd-Tab into a tabbed terminal look like nothing happened.
#[test]
fn test_focus_event_follows_the_window_the_app_says_is_focused() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, state| {
            assert_eq!(focused_window_id(world), 0);
            // The app has moved on to its other window without telling us.
            state.set_focused_window(1);
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(
                focused_window_id(world),
                1,
                "the focus event must follow the app to the window it actually focused",
            );
        })
        .run(commands);
}

#[test]
fn test_focus_west_from_outside_strip_enters_at_last_column() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            remove_focused_from_all_strips(world);
        })
        .on_iteration(1, |world, _state| {
            let focused = focused_window_id(world);
            let expected = active_strip_last_id(world);
            assert_ne!(focused, 0);
            assert_eq!(
                focused, expected,
                "West from outside the strip enters at the last (rightmost) column",
            );
        })
        .run(commands);
}

#[test]
fn test_external_focus_restores_app_hidden_window_to_original_virtual_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::ApplicationVisible {
            pid: TEST_PROCESS_ID,
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 1);
        })
        .on_iteration(5, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_external_focus_restores_hidden_window_without_visible_event() {
    let ignored_repositions = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, move |world, _state| {
            let mut query = world.query::<&mut Window>();
            let mut window = query
                .iter_mut(world)
                .find(|window| window.id() == 0)
                .expect("window 0");
            window.reposition(Origin::new(0, TEST_DISPLAY_HEIGHT));
            ignored_repositions.store(1, std::sync::atomic::Ordering::SeqCst);
        })
        .on_iteration(4, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn mouse_in_bottom_right_corner_does_not_change_focus() {
    // Focus window 2 explicitly, then move cursor into the bottom-right 30x30
    // dead zone. The corner gate should suppress the focus-follow-mouse event,
    // so focus stays on window 2.
    //
    // Test display is 1024x768 with no Dock, so the dead zone is
    // x >= 994, y >= 738. Cursor at (1010, 750) is inside it. The mock's
    // find_window_at_point always returns window 0, so without the gate the
    // FFM event would shift focus to window 0; with the gate it should not.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint {
                x: 1010.0,
                y: 750.0,
            },
            modifiers: Modifiers::empty(),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            // After MouseMoved into corner dead zone: focus should remain on window 2
            // because the corner gate suppressed the focus-follow-mouse event.
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn mouse_outside_corner_still_changes_focus() {
    use crate::events::Event;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    // Cursor at (500, 400), middle of the display, outside the dead zone.
    // FFM should fire normally and switch focus.
    //
    // Focus window 2 first, then move cursor away from the corner. The mock's
    // find_window_at_point always returns window 0, so FFM lands focus on
    // window 0.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            modifiers: Modifiers::empty(),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            // After MouseMoved outside corner: FFM should have fired and changed focus.
            assert_focused!(world, 1);
        })
        .run(commands);
}

#[test]
fn focus_without_raise_receives_previously_focused_window() {
    use crate::events::Event;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            modifiers: Modifiers::empty(),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 0);
            let _ = state.take_focus_ops();
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 1);
            assert_eq!(
                state.take_focus_ops(),
                vec![
                    MockFocusOp::Deactivate(0),
                    MockFocusOp::FocusWithoutRaise {
                        id: 1,
                        activate: true,
                    },
                ],
                "same-app focus_without_raise must deactivate previously focused window 0 before activating window 1"
            );
        })
        .run(commands);
}

#[test]
fn same_app_focus_without_raise_delays_activation_and_clamps_pump_timeout() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::ecs::params::FrameActivity;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();

    // Use a 10 ms frame step so we can observe the mid-delay state (< 20 ms)
    // and completion (>= 20 ms) without real wall-clock sleeps.
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // FFM hover onto window 1 (same app): deactivate happens immediately,
    // activation is deferred in ECS state.
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        modifiers: Modifiers::empty(),
    });
    harness.app.update();

    assert_focused!(harness.world(), 1);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::Deactivate(0)],
        "only Deactivate(0) should be sent on the initial frame"
    );
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, Some(20));

    // After 10 ms (< 20 ms): still waiting, remaining clamp is 10 ms.
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, Some(10));

    // After 20 ms: activation fires and PendingSameAppFocus is cleared.
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 1,
            activate: true,
        }]
    );
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, None);
}

#[test]
fn rapid_same_app_focus_replaces_pending_without_duplicate_deactivate() {
    use crate::ecs::SpawnCommandsExt;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let entity_2 = harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == 2).then_some(entity))
        .expect("window 2 exists");
    let _ = harness.mock_state.take_focus_ops();

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // Non-raising focus onto window 1 at t = 0 -> sends Deactivate(0).
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        modifiers: Modifiers::empty(),
    });
    harness.app.update();
    assert_focused!(harness.world(), 1);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::Deactivate(0)]
    );

    // 10 ms later (before window 1 activated), another non-raising focus
    // targets window 2 of the same app (e.g. workspace switch or layer toggle)
    // -> must redirect the pending activation without posting Deactivate(1).
    harness.world().commands().focus_entity(entity_2, false);
    harness.app.update();
    assert_focused!(harness.world(), 2);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![],
        "switching again within the delay must not post a deactivate for the unactivated window"
    );

    // At t = 20 ms: only window 2 is activated.
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 2,
            activate: true,
        }]
    );
}

#[test]
fn external_and_newer_events_cancel_pending_same_app_focus() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::{DestroySource, Event, MouseButton};
    use crate::platform::{Modifiers, ProcessSerialNumber};
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let setup_pending = || {
        let mut harness = TestHarness::new().with_windows(3);
        harness.advance(Duration::from_millis(200));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        });
        harness.advance(Duration::from_millis(200));
        assert_focused!(harness.world(), 0);
        let _ = harness.mock_state.take_focus_ops();
        harness
            .app
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
                10,
            )));
        harness.world().write_message(Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            modifiers: Modifiers::empty(),
        });
        harness.app.update();
        assert_eq!(
            harness.mock_state.take_focus_ops(),
            vec![MockFocusOp::Deactivate(0)]
        );
        assert!(harness.world().contains_resource::<PendingSameAppFocus>());
        harness
    };

    // 1. User click cancels pending activation.
    let mut harness = setup_pending();
    harness.world().write_message(Event::MouseDown {
        point: CGPoint { x: 100.0, y: 400.0 },
        button: MouseButton::Left,
        modifiers: Modifiers::empty(),
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 2. Cmd-Tab to another app cancels pending activation.
    let mut harness = setup_pending();
    harness
        .world()
        .write_message(Event::ApplicationFrontSwitched {
            psn: ProcessSerialNumber { high: 0, low: 99 },
        });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 3. Newer Paneru focus_with_raise cancels pending activation.
    let mut harness = setup_pending();
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithRaise(2)]
    );
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 4. Destroying the pending target cancels pending activation.
    let mut harness = setup_pending();
    harness.world().write_message(Event::WindowDestroyed {
        window_id: 1,
        source: DestroySource::Accessibility,
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert!(
        !harness
            .mock_state
            .take_focus_ops()
            .contains(&MockFocusOp::FocusWithoutRaise {
                id: 1,
                activate: true,
            })
    );
}

#[test]
fn window_focused_for_pending_target_preserves_activation_while_other_window_cancels() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let setup_pending = || {
        let mut harness = TestHarness::new().with_windows(3);
        harness.advance(Duration::from_millis(200));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        });
        harness.advance(Duration::from_millis(200));
        assert_focused!(harness.world(), 0);
        let _ = harness.mock_state.take_focus_ops();
        harness
            .app
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
                10,
            )));
        harness.world().write_message(Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            modifiers: Modifiers::empty(),
        });
        harness.app.update();
        assert_eq!(
            harness.mock_state.take_focus_ops(),
            vec![MockFocusOp::Deactivate(0)]
        );
        assert!(harness.world().contains_resource::<PendingSameAppFocus>());
        harness
    };

    // WindowFocused for the pending target itself must NOT cancel the matching
    // activate (otherwise Deactivate(0) is left unpaired).
    let mut harness = setup_pending();
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 1 });
    harness.app.update();
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 1,
            activate: true,
        }]
    );

    // WindowFocused for a third window of the same app (e.g. Cmd-`) DOES
    // cancel the pending activation for window 1.
    let mut harness = setup_pending();
    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);
}

#[test]
fn cross_app_focus_without_raise_activates_immediately() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_app(2, "com.test.other", "Other", |_| {})
        .with_window(10, |w| {
            w.pid = 2;
        });
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // FFM hover onto window 10 (different app): activates synchronously with no delay.
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        modifiers: Modifiers::empty(),
    });
    harness.app.update();

    assert_focused!(harness.world(), 10);
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 10,
            activate: false,
        }]
    );
}

#[test]
fn toggle_floating_layer_flips_state() {
    fn layer_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
    ];

    TestHarness::new()
        .with_config(Config::default())
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            assert!(layer_front(world), "floats start in front");
        })
        .on_iteration(1, |world, _state| {
            assert!(!layer_front(world));
        })
        .on_iteration(2, |world, _state| {
            assert!(layer_front(world));
        })
        .run(commands);
}

#[test]
fn toggle_floating_layer_focuses_and_raises_target_tier() {
    fn layer_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // Focus float 10 so FocusHistory remembers it as last_floating.
        Event::WindowFocused { window_id: 10 },
        // Move focus back to managed window 0 before toggling.
        Event::Command {
            command: Command::Window(Operation::FocusManaged),
        },
        // First toggle from tile 0 switches straight to the floating tier in one press.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Second toggle from float 10 buries floats and returns to tile 0 in one press.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Manual OS focus (e.g. Cmd-Tab / click) onto float 9 while layer is behind
        // promotes FloatingLayer.front back to true.
        Event::WindowFocused { window_id: 9 },
        // One press of togglefloatlayer from the manually focused float returns to tiles.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .with_window(9, |window| window.subrole = "AXDialog".to_string())
        .with_window(10, |window| window.subrole = "AXDialog".to_string())
        .on_iteration(0, |_world, state| {
            // Prepare OS focus state for the manual WindowFocused(10) on step 1.
            state.set_focused_window(10);
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 0);
            let _ = state.take_raised();
        })
        .on_iteration(3, |world, state| {
            assert_focused!(world, 10);
            assert!(layer_front(world));
            let raised = state.take_raised();
            assert_eq!(
                raised,
                vec![9, 10],
                "sibling float raised before target float, target raised last: {raised:?}"
            );
        })
        .on_iteration(4, |world, state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
            let raised = state.take_raised();
            assert_eq!(raised.last(), Some(&0), "focused managed tile raised last");
            assert!(
                raised.iter().any(|&id| id != 0 && id != 9 && id != 10),
                "visible sibling managed tile must be raised: {raised:?}"
            );
            assert!(
                !raised.contains(&9) && !raised.contains(&10),
                "floats must stay behind when toggling back to tiled tier: {raised:?}"
            );
            // Prepare OS focus state for the manual WindowFocused(9) on step 5.
            state.set_focused_window(9);
        })
        .on_iteration(5, |world, state| {
            assert_focused!(world, 9);
            assert!(
                layer_front(world),
                "manual OS focus onto a float must promote FloatingLayer.front"
            );
            let _ = state.take_raised();
        })
        .on_iteration(6, |world, state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
            let raised = state.take_raised();
            assert_eq!(raised.last(), Some(&0), "focused managed tile raised last");
            assert!(
                !raised.contains(&9) && !raised.contains(&10),
                "single toggle after manual float focus must bury floats: {raised:?}"
            );
        })
        .run(commands);
}

#[test]
fn ffm_hover_vs_click_on_buried_float_layer_state() {
    use crate::events::MouseButton;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    fn layer_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let config = Config::try_from(
        r#"
[options]
focus_follows_mouse = true

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let float_frame = IRect::from_corners(
        IVec2::new(TEST_WINDOW_WIDTH + 100, 100),
        IVec2::new(TEST_DISPLAY_WIDTH - 50, 500),
    );
    let float_center = float_frame.center();
    let float_point = CGPoint {
        x: f64::from(float_center.x),
        y: f64::from(float_center.y),
    };
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // Put the floating layer behind: tile 0 -> float 9 -> tile 0 (front = false).
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Non-raising FFM hover onto float 9 focuses it without promoting FloatingLayer.
        Event::MouseMoved {
            point: float_point,
            modifiers: Modifiers::empty(),
        },
        // One press of togglefloatlayer from the FFM-focused float still returns to tile 0.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Hover again (front stays false), then click float 9 -> promotes FloatingLayer.
        Event::MouseMoved {
            point: float_point,
            modifiers: Modifiers::empty(),
        },
        Event::MouseDown {
            point: float_point,
            button: MouseButton::Left,
            modifiers: Modifiers::empty(),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(9, move |window| {
            window.subrole = "AXDialog".to_string();
            window.frame = float_frame;
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 9);
            assert!(
                !layer_front(world),
                "non-raising FFM hover must not promote FloatingLayer.front"
            );
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
        })
        .on_iteration(5, |world, _state| {
            assert_focused!(world, 9);
            assert!(!layer_front(world));
        })
        .on_iteration(6, |world, _state| {
            assert!(
                layer_front(world),
                "clicking a floating window must promote FloatingLayer.front"
            );
        })
        .run(commands);
}

#[test]
fn raise_floating_and_focus_unmanaged_promote_buried_floating_layer() {
    fn layer_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::RaiseFloating),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_window(9, |window| window.subrole = "AXDialog".to_string())
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 9);
            assert!(
                layer_front(world),
                "raise floating must promote FloatingLayer.front"
            );
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
        })
        .on_iteration(5, |world, _state| {
            assert_focused!(world, 9);
            assert!(
                layer_front(world),
                "focus unmanaged must promote FloatingLayer.front"
            );
        })
        .run(commands);
}

#[test]
fn raise_floating_focuses_target_and_raises_it_last() {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: 10 },
        Event::Command {
            command: Command::Window(Operation::FocusManaged),
        },
        Event::Command {
            command: Command::Window(Operation::RaiseFloating),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .with_window(9, |window| window.subrole = "AXDialog".to_string())
        .with_window(10, |window| window.subrole = "AXDialog".to_string())
        .on_iteration(0, |_world, state| {
            state.set_focused_window(10);
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 0);
            let _ = state.take_raised();
        })
        .on_iteration(3, |world, state| {
            assert_focused!(world, 10);
            let raised = state.take_raised();
            assert_eq!(
                raised,
                vec![9, 10],
                "raise floating must raise sibling floats first and target last: {raised:?}"
            );
        })
        .run(commands);
}

/// Raising the strip on coming back to a virtual workspace buries every float
/// behind the tiles: it raises each visible tile, so a float that sat over
/// them ends up under all of them. Floats go back over the other tiles
/// afterwards, still under the focused window, unless the layer was sent
/// behind on purpose.
fn raises_after_switching_back(layer_behind: bool) -> (Vec<WinID>, WinID) {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    // Window 0 goes to workspace 1, which leaves it holding the focus when
    // workspace 0 is shown again.
    let mut commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
    ];
    if layer_behind {
        // From a tiled window, the first toggle switches to the floating tier
        // and the second sends floats behind and returns to the tiled tier.
        commands.push(Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        });
        commands.push(Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        });
    }
    commands.extend([
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
    ]);
    let (away, back) = (commands.len() - 2, commands.len() - 1);

    let seen = std::rc::Rc::new(std::cell::RefCell::new((Vec::new(), 0)));
    let read = seen.clone();
    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .with_window(9, |window| window.subrole = "AXDialog".to_string())
        .on_iteration(away, |_world, state| {
            // Whatever the way there raised doesn't count.
            let _ = state.take_raised();
        })
        .on_iteration(back, move |world, state| {
            let mut query = world.query::<(&Window, Has<crate::ecs::FocusedMarker>)>();
            let focused = query
                .iter(world)
                .find_map(|(window, focused)| focused.then_some(window.id()))
                .expect("a window is focused");
            *read.borrow_mut() = (state.take_raised(), focused);
        })
        .run(commands);
    let seen = seen.borrow();
    (seen.0.clone(), seen.1)
}

#[test]
fn switching_back_raises_floats_over_the_tiles_and_under_the_focused_one() {
    let (raised, focused) = raises_after_switching_back(false);
    let sibling_tiles: Vec<WinID> = raised
        .iter()
        .copied()
        .filter(|&id| id != 9 && id != focused)
        .collect();
    assert!(
        !sibling_tiles.is_empty(),
        "visible non-focused sibling tiles must be raised too: {raised:?}"
    );
    assert!(raised.contains(&9), "the float is raised again: {raised:?}");
    assert_eq!(raised.last(), Some(&focused), "focused is raised last");
    // Every visible tile other than the focused one comes before the float.
    assert_eq!(
        raised.iter().rev().nth(1),
        Some(&9),
        "the float is raised just before the focused: {raised:?}"
    );
}

#[test]
fn switching_back_leaves_floats_behind_when_the_layer_is() {
    let (raised, focused) = raises_after_switching_back(true);
    let sibling_tiles: Vec<WinID> = raised.iter().copied().filter(|&id| id != focused).collect();
    assert!(
        !sibling_tiles.is_empty(),
        "visible non-focused sibling tiles must be raised: {raised:?}"
    );
    assert_eq!(raised.last(), Some(&focused), "focused is raised last");
    assert!(!raised.contains(&9), "the float stays behind: {raised:?}");
}

#[test]
fn switching_back_with_virtual_workspace_animations_raises_visible_tiles() {
    let config = Config::try_from(
        r"
[options]
virtual_workspace_animations = true

[bindings]
",
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, |_world, state| {
            let _ = state.take_raised();
        })
        .on_iteration(3, |world, state| {
            let raised = state.take_raised();
            let mut query = world.query::<(&Window, Has<crate::ecs::FocusedMarker>)>();
            let focused = query
                .iter(world)
                .find_map(|(window, focused)| focused.then_some(window.id()))
                .expect("a window is focused");
            assert_eq!(raised.last(), Some(&focused), "focused is raised last");
            assert!(
                raised.iter().any(|&id| id != focused),
                "visible sibling tiles must be raised even when strip unparks via RepositionMarker: {raised:?}"
            );
        })
        .run(commands);
}

#[test]
fn switching_back_from_empty_workspace_raises_visible_tiles() {
    // Switching to an empty virtual workspace keeps focus on workspace 0, so
    // returning takes the `keeps_focus` branch in `show_active_workspace`.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::VirtualAdd),
        },
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::First)),
        },
    ];

    TestHarness::new()
        .with_windows(4)
        .on_iteration(1, |_world, state| {
            let _ = state.take_raised();
        })
        .on_iteration(2, |world, state| {
            let raised = state.take_raised();
            let mut query = world.query::<(&Window, Has<crate::ecs::FocusedMarker>)>();
            let focused = query
                .iter(world)
                .find_map(|(window, focused)| focused.then_some(window.id()))
                .expect("a window is focused");
            assert_eq!(raised.last(), Some(&focused), "focused is raised last");
            assert!(
                raised.iter().any(|&id| id != focused),
                "visible sibling tiles must be raised when returning from an empty workspace: {raised:?}"
            );
        })
        .run(commands);
}

#[test]
fn switching_back_skips_parked_tabs_when_raising_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualAdd),
        },
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::First)),
        },
    ];

    TestHarness::new()
        .with_windows(4)
        .on_iteration(4, |_world, state| {
            let _ = state.take_raised();
        })
        .on_iteration(5, |world, state| {
            let raised = state.take_raised();
            let mut strip_q = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            let parked_entities: Vec<Entity> = {
                let strip = strip_q.single(world).expect("active strip");
                strip
                    .window_iter()
                    .filter(|&entity| strip.is_parked_tab(entity))
                    .collect()
            };
            let parked: Vec<WinID> = parked_entities
                .into_iter()
                .map(|entity| world.get::<Window>(entity).expect("window entity").id())
                .collect();
            assert!(
                !parked.is_empty(),
                "test setup: stack must have parked tabs"
            );
            for id in parked {
                assert!(
                    !raised.contains(&id),
                    "parked tab {id} must not be raised on workspace switch: {raised:?}"
                );
            }
            assert!(
                raised.len() >= 2,
                "active tab and visible sibling tile must still be raised: {raised:?}"
            );
        })
        .run(commands);
}

#[test]
fn test_unfloat_after_virtual_switch_uses_active_workspace() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            let entity = find_window_entity(0, world);
            let mut query = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            let strip = query.single(world).expect("an active virtual workspace");

            assert_eq!(strip.virtual_index, 1);
            assert!(strip.contains(entity));
        })
        .run(commands);
}

#[test]
fn focus_unmanaged_ignores_floats_from_other_workspaces() {
    let workspaces = vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1];
    let harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            workspaces,
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(99, TEST_WORKSPACE_ID + 1, |w| {
            w.frame = IRect::new(600, 0, 600 + TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        });

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
    ];

    harness
        .on_iteration(2, |world, _state| {
            let off_workspace_float = find_window_entity(99, world);
            world
                .entity_mut(off_workspace_float)
                .insert(Unmanaged::Floating);
            assert_focused!(world, 0);
        })
        .on_iteration(3, |world, _state| {
            let active_float = find_window_entity(0, world);
            world.entity_mut(active_float).insert(Unmanaged::Floating);
            assert_focused!(world, 0);
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
        })
        .run(commands);
}

/// With `insert_windows_mid_strip` enabled, following a window into another
/// virtual workspace keeps it at its exact on-screen x — even when the
/// destination strip is scrolled and not grid-aligned. The rest of the strip
/// shifts to make room.
#[test]
fn test_mid_strip_insertion_preserves_window_x() {
    let config: Config = (
        MainOptions {
            insert_windows_mid_strip: Some(true),
            swipe_gesture_fingers: Some(3),
            swipe_sensitivity: Some(0.112),
            swipe_deceleration: Some(2.0),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(8);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        // Build VW1 with four windows (scrollable), leaving four on VW0.
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
    ]);

    // Scroll VW0 slightly, then lift in the same frame. The destination
    // offset must be non-grid-aligned for this insertion regression.
    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.0375,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(1500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::VirtualNumber(1)),
    }]);

    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.025,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(1500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::VirtualNumber(0)),
    }]);

    let previous_offset = {
        let world = harness.world();
        let mut q = world.query_filtered::<(&Window, &Position), With<crate::ecs::FocusedMarker>>();
        let (_, position) = q.single(world).expect("a focused window");
        assert_ne!(position.x, 0);
        position.x
    };
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    }]);
    let world = harness.world();
    let mut q = world.query_filtered::<(&Window, &Position), With<crate::ecs::FocusedMarker>>();
    let (_, position) = q.single(world).expect("a focused window");
    assert_eq!(position.x, previous_offset);
}

/// A background window rule (`dont_focus = true`, `index = 0`) that inserts to
/// the left of the focused window must keep the focused window at its exact
/// screen x — both on an unscrolled strip and on a scrolled strip — by shifting
/// the strip origin by the inserted column's width.
#[test]
fn test_left_edge_insertion_keeps_focused_window_x_unscrolled_and_scrolled() {
    for (auto_center, focused_id, expect_scrolled) in [(true, 1, false), (false, 2, true)] {
        let config = Config::try_from(
            format!(
                r#"
[options]
auto_center = {auto_center}

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true
"#
            )
            .as_str(),
        )
        .expect("config should parse");

        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            Event::WindowFocused {
                window_id: focused_id,
            },
        ];

        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness = harness
            .on_iteration(0, move |_world, state| {
                state.set_focused_window(focused_id);
            })
            .on_iteration(1, move |world, _state| {
                assert_focused!(world, focused_id);
            });
        harness.run(commands);
        harness.advance(Duration::from_millis(500));

        let (focused_x, initial_strip_origin) = {
            let world = harness.world();
            let entity = find_window_entity(focused_id, world);
            let focused_x = world.get::<Position>(entity).expect("a position").x;
            let strip_entity = active_strip_entity(world);
            let strip_origin = world
                .get::<Position>(strip_entity)
                .expect("strip position")
                .x;
            (focused_x, strip_origin)
        };
        if expect_scrolled {
            assert_ne!(
                initial_strip_origin, 0,
                "scrolled case needs a non-zero initial strip origin"
            );
        }

        harness = harness.with_window(9, |window| {
            window.subrole = "AXLeftEdge".to_string();
        });
        harness.advance(Duration::from_millis(500));

        let world = harness.world();
        assert_focused!(world, focused_id);
        let focused = find_window_entity(focused_id, world);
        assert_eq!(
            world.get::<Position>(focused).map(|position| position.x),
            Some(focused_x),
            "left-edge insertion must not move the focused window (scrolled={expect_scrolled})"
        );
        let new_entity = find_window_entity(9, world);
        let strip_entity = active_strip_entity(world);
        let strip = world
            .get::<LayoutStrip>(strip_entity)
            .expect("the active strip");
        assert_eq!(strip.len(), 4);
        assert_eq!(strip.index_of(new_entity).ok(), Some(0));
        assert_eq!(
            world
                .get::<Position>(strip_entity)
                .expect("strip position")
                .x,
            initial_strip_origin - TEST_WINDOW_WIDTH,
            "strip origin must shift left by the inserted column width"
        );
    }
}

/// Spawning both a left-of-focus background window and a right-of-focus
/// background window in the same tick must still keep the focused window's
/// screen x intact.
#[test]
fn test_same_tick_left_and_right_insertions_keep_focused_window_x() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true

[windows.rightside]
title = ".*"
subrole = "AXRightSide"
dont_focus = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: 1 },
    ];

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness = harness
        .on_iteration(0, |_world, state| state.set_focused_window(1))
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 1);
        });
    harness.run(commands);
    harness.advance(Duration::from_millis(500));

    let focused_x = {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        world.get::<Position>(entity).expect("a position").x
    };

    // Spawn left-edge and right-of-focus windows before advancing a single tick.
    harness = harness
        .with_window(9, |window| {
            window.subrole = "AXLeftEdge".to_string();
        })
        .with_window(10, |window| {
            window.subrole = "AXRightSide".to_string();
        });
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    assert_focused!(world, 1);
    let focused = find_window_entity(1, world);
    assert_eq!(
        world.get::<Position>(focused).map(|position| position.x),
        Some(focused_x),
        "a right-of-focus insertion in the same tick must not cancel the left-edge shift"
    );
}

/// A left-edge background insertion arriving while the strip is mid-animation
/// must shift the strip's in-flight `RepositionMarker` target too, so the
/// focused window still lands at its intended screen x once the slide finishes.
#[test]
fn test_left_edge_insertion_during_strip_animation_preserves_target_x() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false
animation_speed = 8.0

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: 3 },
    ];

    let mut harness = TestHarness::new().with_config(config).with_windows(4);
    harness = harness
        .on_iteration(0, |_world, state| state.set_focused_window(3))
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 3);
        });
    harness.run(commands);

    // Strip should still be animating toward window 3.
    let expected_focused_x = {
        let world = harness.world();
        let strip_entity = active_strip_entity(world);
        let target_x = world
            .get::<crate::ecs::RepositionMarker>(strip_entity)
            .expect("strip must be mid-animation")
            .0
            .x;
        let focused = find_window_entity(3, world);
        let layout_x = world
            .get::<crate::ecs::LayoutPosition>(focused)
            .expect("layout position")
            .0
            .x;
        layout_x + target_x
    };

    harness = harness.with_window(9, |window| {
        window.subrole = "AXLeftEdge".to_string();
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_focused!(world, 3);
    let focused = find_window_entity(3, world);
    assert_eq!(
        world.get::<Position>(focused).map(|position| position.x),
        Some(expected_focused_x),
        "mid-animation left-edge insertion must preserve the focused window's landing x"
    );
}

/// Without the flag (the default), a moved window is appended to the end of the
/// destination strip, preserving arrival order.
#[test]
fn test_move_appends_to_end_by_default() {
    let mut h = TestHarness::new().with_windows(3);

    let pump = |h: &mut TestHarness, cmd: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: cmd });
        for _ in 0..6 {
            h.app.update();
            for event in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(event);
            }
        }
    };

    // Seed VW1 with one window, keeping us on VW0.
    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    );

    // Whatever window is focused now is the one the follow-move will carry.
    let mover = focused_window_id(h.app.world_mut());

    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    );

    // Default behaviour: the moved window is appended, i.e. it is the last
    // column of the (now active) destination strip.
    let last = {
        let world = h.app.world_mut();
        let mut q = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
        let entity = q
            .iter(world)
            .find_map(|(s, a)| a.then(|| s.all_windows()))
            .and_then(|windows| windows.last().copied())
            .expect("active strip with windows");
        let mut wq = world.query::<(Entity, &Window)>();
        wq.iter(world)
            .find_map(|(ent, w)| (ent == entity).then_some(w.id()))
            .expect("window id")
    };
    assert_eq!(
        last, mover,
        "default move should append to the end of the strip"
    );
}

/// A follow-move that appends the window to an already-populated destination
/// strip must bring it fully on-screen. Regression test: the moved window
/// keeps focus, so no `Added<FocusedMarker>` fires to trigger the reshuffle,
/// and it used to land off the right edge until manually centered.
#[test]
fn test_follow_move_brings_appended_window_on_screen() {
    // Enough windows that the destination strip overflows the display width
    // (each window is 400px wide, display is 1024px), so an appended window
    // lands off the right edge unless the strip scrolls to expose it.
    let mut h = TestHarness::new().with_windows(5);

    let pump = |h: &mut TestHarness, cmd: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: cmd });
        for _ in 0..8 {
            h.app.update();
            for event in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(event);
            }
        }
    };

    // Seed VW1 with three windows (Stay keeps us on VW0), making the
    // destination strip wider than the display before the follow-move appends
    // to it.
    for _ in 0..3 {
        pump(
            &mut h,
            Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        );
    }

    let mover = focused_window_id(h.app.world_mut());

    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    );

    assert_focused!(h.app.world_mut(), mover);
    let frame = {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        q.iter(world)
            .find(|w| w.id() == mover)
            .expect("moved window")
            .frame()
    };
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "moved window must be fully on-screen, got frame x {}..{} (display width {})",
        frame.min.x,
        frame.max.x,
        TEST_DISPLAY_WIDTH,
    );
}

/// With `insert_windows_mid_strip` enabled and a smooth `animation_speed`, moving
/// a window to another virtual workspace must not animate: every window snaps to
/// its final spot. Checked per-update, since markers created and consumed
/// mid-move would be invisible to a settle-then-check.
#[test]
fn test_mid_strip_move_does_not_animate() {
    let config: Config = (
        MainOptions {
            insert_windows_mid_strip: Some(true),
            animation_speed: Some(12.0),
            virtual_workspace_animations: Some(false),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(8);
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    // Build a scrolled VW1 and scroll VW0 too, so the move is off the grid.
    for _ in 0..4 {
        pump(
            &mut h,
            Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        );
    }
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));
    h.app.world_mut().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    for _ in 0..6 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }
    pump(&mut h, Command::Window(Operation::VirtualNumber(0)));
    h.app.world_mut().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    for _ in 0..6 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    // Follow-move into the existing VW1, checking every update for animation.
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    for step in 0..10 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Window, With<RepositionMarker>>();
        let animating: Vec<i32> = q.iter(world).map(|w| w.id()).collect();
        assert!(
            animating.is_empty(),
            "step {step}: no window should animate during a mid-strip move, got {animating:?}",
        );
    }
}

/// Switching virtual workspaces with `virtual_workspace_animations = false` must
/// never cause the active strip to slide left or right. The strip position must
/// snap directly to its saved scroll position without any `RepositionMarker`
/// animating it further. Regression test: after VW2 → VW1, a stale
/// `reshuffle_layout_strip` was computing an incorrect strip target from
/// un-updated window positions, inserting a `RepositionMarker` that animated
/// the strip sideways.
///
/// Setup: VW0 has 5 windows (scrollable), scrolled so the focused window sits
/// at a non-zero strip offset. We then switch to VW1 and back to VW0, and
/// verify that no `RepositionMarker` is ever placed on the strip (which would
/// cause horizontal sliding).
#[test]
fn test_virtual_workspace_switch_no_horizontal_slide_no_animations() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows: strip width = 5 * 400 = 2000, display = 1024 → scrollable.
    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump_event = |h: &mut TestHarness, ev: Event| {
        h.app.world_mut().write_message::<Event>(ev);
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let pump = |h: &mut TestHarness, c: Command| pump_event(h, Event::Command { command: c });

    // Boot the strip and focus window 0.
    pump(&mut h, Command::PrintState);

    // Scroll the strip so it sits at a non-zero x offset.
    pump_event(
        &mut h,
        Event::Swipe {
            delta: 0.3,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: None,
        },
    );

    // Remember the settled strip x after scrolling.
    let strip_x_after_scroll = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world)
            .expect("exactly one active strip after scroll")
            .0
            .x
    };
    assert_ne!(
        strip_x_after_scroll, 0,
        "test setup: strip should be scrolled to a non-zero position, got 0"
    );

    // Switch to VW1 (spawned on the fly, empty).
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));

    // Switch back to VW0. This is where the bug triggers: the strip should
    // snap to `strip_x_after_scroll` with no RepositionMarker causing further
    // horizontal motion.
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::VirtualNumber(0)),
    });

    // After the VW switch back to VW0, pump frames and assert the active strip's
    // x position settles exactly at the pre-switch scroll value. Any deviation
    // means a stale reshuffle slid the strip sideways.
    for _ in 0..10 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let strip_x_final = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world)
            .expect("exactly one active strip after switch-back")
            .0
            .x
    };

    assert_eq!(
        strip_x_final, strip_x_after_scroll,
        "strip x must equal the pre-switch scroll position after VW switch-back (no sideways slide). \
         Expected {strip_x_after_scroll}, got {strip_x_final}"
    );
}

/// Regression: `show_active_workspace` defers the "expose the arriving
/// focus window" correction to `ensure_visible_in_strip` because that
/// system's own `is_added(ActiveWorkspaceMarker)` guard would otherwise skip
/// it on the very tick it's needed. By the time it actually runs (one tick
/// later), `is_added` is no longer true, so without the `snap` flag it fell
/// back to always animating — sliding the whole strip (everything in it,
/// stacked or not) into place even with `virtual_workspace_animations =
/// false`. This exercises `ensure_visible_in_strip` directly (via the same
/// `EnsureVisibleMarker { snap }` `show_active_workspace` inserts) rather
/// than reproducing the full VW-restore choreography, since only that one
/// system's snap-vs-animate decision is under test here.
#[test]
fn test_ensure_visible_snap_does_not_animate_with_animations_off() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable, so
    // window 4 sits off the right edge at scroll position 0.
    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::PrintState,
    });
    for _ in 0..8 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let off_screen_window = find_window_entity(4, h.app.world_mut());
    h.app
        .world_mut()
        .entity_mut(off_screen_window)
        .insert(crate::ecs::EnsureVisibleMarker { snap: true });

    for step in 0..10 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, (With<LayoutStrip>, With<RepositionMarker>)>();
        assert!(
            q.iter(world).next().is_none(),
            "step {step}: strip must never animate when EnsureVisibleMarker::snap is true \
             and virtual_workspace_animations is false"
        );
    }

    let world = h.app.world_mut();
    let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
    let strip_x = q.single(world).expect("exactly one active strip").0.x;
    assert_ne!(
        strip_x, 0,
        "test setup: the strip must actually have scrolled to expose window 4"
    );
}

/// Companion regression: the *ordinary* (non-restore) `ensure_visible` path
/// — the one every other caller uses — must keep animating exactly as
/// before. This is the guard against a fix for the case above accidentally
/// making every scroll-to-reveal instant.
#[test]
fn test_ensure_visible_without_snap_still_animates() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(0.5),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::PrintState,
    });
    for _ in 0..8 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let off_screen_window = find_window_entity(4, h.app.world_mut());
    h.app
        .world_mut()
        .entity_mut(off_screen_window)
        .insert(crate::ecs::EnsureVisibleMarker { snap: false });

    h.app.update();
    for e in h.mock_state.drain_events() {
        h.app.world_mut().write_message::<Event>(e);
    }

    let world = h.app.world_mut();
    let mut q = world.query_filtered::<Entity, (With<LayoutStrip>, With<RepositionMarker>)>();
    assert!(
        q.iter(world).next().is_some(),
        "an ordinary (non-restore) ensure_visible correction must still animate, \
         regardless of virtual_workspace_animations"
    );
}

/// Regression: `position_layout_windows`'s offscreen/parking magnitude
/// heuristic has no way to know a virtual-workspace restore is in progress.
/// A member window whose last position differs from its recomputed target
/// by less than the "offscreen" distance (and isn't at the parked corner
/// either) gets animated by the ordinary layout-change path even with
/// `virtual_workspace_animations = false`, because nothing about the move
/// looks large enough to be restore-driven. This happens for real: a lower
/// stack member parked while its strip was hidden can land at a Y just
/// under both thresholds. `SnapStripMarker` closes the gap by naming the
/// strip explicitly, rather than inferring "was this restore-driven?" from
/// move magnitude. Reproduces the mechanism directly (perturb + retrigger),
/// since replicating the exact real-world "parked just under threshold"
/// numbers through natural VW-switch parking isn't reliable in the mock
/// harness.
#[test]
fn test_snap_strip_marker_forces_snap_for_under_threshold_move() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    pump(&mut h, Command::PrintState);
    pump(&mut h, Command::Window(Operation::Focus(Direction::East)));
    pump(&mut h, Command::Window(Operation::Stack(true)));
    // Let the stack's own build-out animation fully settle before
    // perturbing anything, so the "before" position is a true resting
    // state, not a value still mid-transit.
    for _ in 0..20 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let stack_member = find_window_entity(1, h.app.world_mut());
    let strip_entity = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("exactly one active strip")
    };
    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "test setup: the stack must have fully settled before perturbing it"
    );

    // Perturb the stack member well under both the parking threshold and
    // the 80%-of-viewport "offscreen" distance (748 * 0.8 ~= 598 in this
    // harness), spawn the guard, then re-touch the strip's own Position -
    // the same trigger `show_active_workspace` uses on a restore.
    h.app
        .world_mut()
        .get_mut::<Position>(stack_member)
        .expect("stack member has a Position")
        .0
        .y -= 300;
    h.app
        .world_mut()
        .spawn(crate::ecs::workspace::SnapStripMarker {
            strip: strip_entity,
        });
    h.app
        .world_mut()
        .get_mut::<Position>(strip_entity)
        .expect("strip has a Position")
        .set_changed();

    for _ in 0..5 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "a strip named by a live SnapStripMarker must snap its members directly, not animate"
    );
}

/// Companion regression: the same under-threshold perturbation, without a
/// `SnapStripMarker`, must still animate exactly as before — the guard from
/// the test above is name-scoped to the strip, not a blanket behavior
/// change to `position_layout_windows`.
#[test]
fn test_under_threshold_move_animates_without_snap_strip_marker() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    pump(&mut h, Command::PrintState);
    pump(&mut h, Command::Window(Operation::Focus(Direction::East)));
    pump(&mut h, Command::Window(Operation::Stack(true)));
    // Let the stack's own build-out animation fully settle before
    // perturbing anything, so the "before" position is a true resting
    // state, not a value still mid-transit.
    for _ in 0..20 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let stack_member = find_window_entity(1, h.app.world_mut());
    let strip_entity = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("exactly one active strip")
    };
    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "test setup: the stack must have fully settled before perturbing it"
    );

    h.app
        .world_mut()
        .get_mut::<Position>(stack_member)
        .expect("stack member has a Position")
        .0
        .y -= 300;
    h.app
        .world_mut()
        .get_mut::<Position>(strip_entity)
        .expect("strip has a Position")
        .set_changed();

    let mut saw_reposition_marker = false;
    for _ in 0..5 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
        if h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_some()
        {
            saw_reposition_marker = true;
            break;
        }
    }

    assert!(
        saw_reposition_marker,
        "without a SnapStripMarker, the under-threshold move must still animate"
    );
}

/// Switching virtual workspaces with `virtual_workspace_animations = false`
/// must switch focus to the focused window of the destination workspace.
#[test]
fn test_virtual_workspace_switch_restores_focus_without_animations() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);

    let pump_event = |h: &mut TestHarness, ev: Event| {
        h.app.world_mut().write_message::<Event>(ev);
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let pump = |h: &mut TestHarness, c: Command| pump_event(h, Event::Command { command: c });

    // Boot: Window 0 is focused on VW0 (workspace_virtual_num = 0).
    pump(&mut h, Command::PrintState);

    // Move focused window (Window 0) to VW1 with MoveFocus::Stay.
    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    );

    // Focus on VW0 should have shifted to Window 1.
    let focused_on_vw0 = {
        let world = h.app.world_mut();
        let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
        query.iter(world).next().map(|w| w.id())
    };
    assert_eq!(
        focused_on_vw0,
        Some(1),
        "focus should remain on VW0 (shifting to Window 1) after MoveFocus::Stay"
    );

    // Switch to VW1: Window 0 (the window on VW1) should now be focused.
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));

    let focused_on_vw1 = {
        let world = h.app.world_mut();
        let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
        query.iter(world).next().map(|w| w.id())
    };
    assert_eq!(
        focused_on_vw1,
        Some(0),
        "focus should switch to Window 0 when activating VW1 with animations disabled"
    );

    // Switch back to VW0: Window 1 (the window on VW0) should be focused again.
    pump(&mut h, Command::Window(Operation::VirtualNumber(0)));

    let focused_back_on_vw0 = {
        let world = h.app.world_mut();
        let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
        query.iter(world).next().map(|w| w.id())
    };
    assert_eq!(
        focused_back_on_vw0,
        Some(1),
        "focus should switch back to Window 1 when activating VW0 with animations disabled"
    );
}

/// Switching virtual workspaces with `virtual_workspace_animations = true`
/// must switch focus to the remembered window of the destination workspace
/// and spawn exactly one focus guard.
#[test]
fn test_virtual_workspace_switch_restores_focus_with_animations() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(true),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);

    let pump_event = |h: &mut TestHarness, ev: Event| {
        h.app.world_mut().write_message::<Event>(ev);
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let pump = |h: &mut TestHarness, c: Command| pump_event(h, Event::Command { command: c });

    // Boot: Window 0 is focused on VW0.
    pump(&mut h, Command::PrintState);

    // Move Window 0 to VW1 with MoveFocus::Stay.
    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    );

    // Focus on VW0 shifted to Window 1.
    let focused_on_vw0 = {
        let world = h.app.world_mut();
        let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
        query.iter(world).next().map(|w| w.id())
    };
    assert_eq!(focused_on_vw0, Some(1));

    // Switch to VW1: Window 0 should be focused and exactly one guard spawned.
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));

    let (focused_on_vw1, guard_count) = {
        let world = h.app.world_mut();
        let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
        let focused = query.iter(world).next().map(|w| w.id());
        let mut guards = world.query::<&crate::ecs::workspace::RestoreFocusMarker>();
        let count = guards.iter(world).count();
        (focused, count)
    };
    assert_eq!(
        focused_on_vw1,
        Some(0),
        "focus should switch to Window 0 when activating VW1 with animations enabled"
    );
    assert_eq!(
        guard_count, 1,
        "exactly one restore focus guard should be spawned during workspace switch"
    );
}

/// When a strip is mid-animation (has a `RepositionMarker`) at the moment the
/// user switches to another virtual workspace, the animation must stop
/// immediately. Previously the `RepositionMarker` was left on the hidden strip
/// so `animate_entities` kept updating its position while it was off-screen,
/// making the two strips briefly visible at the same time (the hidden one still
/// sliding) and corrupting the saved restore position.
#[test]
fn test_virtual_workspace_switch_stops_in_flight_strip_animation() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump_n = |h: &mut TestHarness, n: usize, ev: Event| {
        h.app.world_mut().write_message::<Event>(ev);
        for _ in 0..n {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let pump = |h: &mut TestHarness, c: Command| {
        pump_n(h, 8, Event::Command { command: c });
    };

    pump(&mut h, Command::PrintState);

    // Scroll and then switch to VW1 mid-animation (only 1 frame so animation
    // is still in progress when the switch fires).
    h.app.world_mut().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    // One frame to start the animation.
    h.app.update();
    for e in h.mock_state.drain_events() {
        h.app.world_mut().write_message::<Event>(e);
    }

    // Switch to VW1 while the strip may still have a RepositionMarker.
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));

    // VW0's strip must have no RepositionMarker (animation stopped on hide).
    {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, (
            With<crate::ecs::layout::LayoutStrip>,
            Without<ActiveWorkspaceMarker>,
        )>();
        for entity in q.iter(world) {
            assert!(
                world.get::<RepositionMarker>(entity).is_none(),
                "hidden strip {entity:?} must not have RepositionMarker after VW switch"
            );
        }
    }

    // Switch back to VW0. The strip should restore to the saved position,
    // not to wherever the mid-flight animation would have taken it.
    let saved_x = {
        // The saved position is snapped to what it was at switch time; just
        // record where VW0's strip ends up after restoring.
        h.app.world_mut().write_message::<Event>(Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        });
        for _ in 0..10 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world)
            .expect("exactly one active strip after restore")
            .0
            .x
    };

    // After restoring the strip must also have no RepositionMarker — it
    // should have snapped directly, not started a new animation.
    {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, (
            With<crate::ecs::layout::LayoutStrip>,
            With<ActiveWorkspaceMarker>,
        )>();
        for entity in q.iter(world) {
            assert!(
                world.get::<RepositionMarker>(entity).is_none(),
                "restored strip {entity:?} must not have RepositionMarker (no animation after no-anim VW switch)"
            );
        }
    }

    // The final position must be stable (no further drift).
    for _ in 0..5 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }
    let world = h.app.world_mut();
    let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
    let final_x = q.single(world).expect("exactly one active strip").0.x;
    assert_eq!(
        final_x, saved_x,
        "strip x drifted after restore: was {saved_x}, now {final_x}"
    );
}

/// A virtual-workspace switch restores the strip's saved scroll position and
/// refocuses the remembered window. macOS acknowledges that focus several
/// ticks later, after `reshuffle_layout_strip`'s guards have expired; with
/// `auto_center` on, that late acknowledgment used to re-center the strip and
/// undo the restore — a "wiggle" on every switch.
#[test]
fn test_virtual_workspace_switch_focus_echo_does_not_recenter_strip() {
    let config: Config = (
        MainOptions {
            auto_center: Some(true),
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(6);

    // A second of simulated time, which is what the auto-centre animation
    // needs to reach its target. Expressed as a duration rather than a frame
    // count so it stays a second whatever the harness tick is: a settle that
    // stops short leaves an animation still in flight, and the displacement
    // below then gets overwritten by the tail of it.
    let settle = |h: &mut TestHarness| h.advance(Duration::from_secs(1));
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        settle(h);
    };
    let strip_x = |h: &mut TestHarness| -> i32 {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("exactly one active strip").0.x
    };

    pump(&mut h, Command::PrintState);

    // Seed VW1 with one window so focus genuinely moves across the switch.
    h.mock_state.focus_window(5);
    settle(&mut h);
    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    );

    // Focus window 0 and let auto-center settle the strip on it.
    h.mock_state.focus_window(0);
    settle(&mut h);
    let centered_x = strip_x(&mut h);

    // Displace the strip directly instead of swiping: the swipe pipeline's
    // finger-lift threshold is wall-clock based, which makes event order
    // load-dependent and the test flaky.
    let saved_x = centered_x - 250;
    {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&mut Position, With<ActiveWorkspaceMarker>>();
        q.single_mut(world).expect("exactly one active strip").0.x = saved_x;
    }
    settle(&mut h);
    assert_eq!(
        strip_x(&mut h),
        saved_x,
        "test setup: the displaced strip position must stick"
    );

    // Switch to VW1; deliver the OS focus acknowledgment for its window.
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));
    h.mock_state.focus_window(5);
    settle(&mut h);

    // Switch back to VW0.
    pump(&mut h, Command::Window(Operation::VirtualNumber(0)));
    assert_eq!(
        strip_x(&mut h),
        saved_x,
        "strip must restore to its saved position on switch-back"
    );

    // Delayed focus acknowledgment for the remembered window.
    h.mock_state.focus_window(0);
    settle(&mut h);
    let final_x = strip_x(&mut h);
    assert_eq!(
        final_x, saved_x,
        "late focus acknowledgment re-centered the strip (wiggle): \
         restored to {saved_x}, ended at {final_x} (centered would be {centered_x})"
    );
}

/// With `auto_center` off, a reshuffle around the leftmost window of a
/// scrollable strip must pin the strip to the left edge — the leftmost
/// window's left edge must touch the display's left edge, never leaving empty
/// space to its left.
///
/// Regression: after a virtual-workspace switch parks the inactive strip at
/// `bounds.max - 10`, every window's on-screen frame is momentarily stale at
/// the right-edge sliver. A focus-driven `reshuffle_layout_strip` that read
/// that stale frame computed a large positive strip offset and pushed column 0
/// away from the left edge (leftmost window ended up right-aligned). This test
/// injects the stale right-edge frame directly (the real trigger is a delayed
/// duplicate OS focus event that the mock platform doesn't emit) and asserts
/// the reshuffle clamps the strip back to the left edge.
#[test]
fn test_reshuffle_leftmost_pins_strip_to_left_edge_with_stale_frame() {
    use crate::ecs::{Position, ReshuffleAroundMarker};

    let config: Config = (
        MainOptions {
            auto_center: Some(false),
            animation_speed: Some(30.0),
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable.
    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..10 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    // Boot the strip; column 0 (window id 0) sits at layout x 0.
    pump(&mut h, Command::PrintState);

    let leftmost = find_window_entity(0, h.app.world_mut());

    // Simulate the stale post-VW-switch state: the leftmost window's on-screen
    // frame is parked at the right-edge sliver while its layout position is
    // still 0. Clear any in-flight animation so moving_frame reads the origin.
    {
        let world = h.app.world_mut();
        if let Ok(mut e) = world.get_entity_mut(leftmost) {
            e.insert(Position(Origin::new(
                TEST_DISPLAY_WIDTH - 5,
                TEST_MENUBAR_HEIGHT,
            )));
            e.remove::<RepositionMarker>();
            // Trigger a reshuffle around the leftmost window, as focus would.
            e.insert(ReshuffleAroundMarker);
        }
    }

    for _ in 0..15 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    // The strip must be pinned to the left edge (offset 0): column 0 has
    // layout x 0, so its on-screen left edge lands at the display's left edge.
    let world = h.app.world_mut();
    let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
    let strip_x = q.single(world).expect("exactly one active strip").0.x;
    assert_eq!(
        strip_x, 0,
        "reshuffle around leftmost window must pin strip to left edge (offset 0), got {strip_x}"
    );
}

/// With `virtual_workspace_animations = true`, switching away from a scrolled
/// strip and back must restore its saved scroll position, not reset it.
///
/// Regression: the animated restore branch of `show_active_workspace` called
/// `reshuffle_around(focus)` in addition to animating the strip to its saved
/// origin. That reshuffle read stale mid-animation window frames a frame later
/// and overwrote the restore target with a different offset, discarding the
/// saved scroll (the strip jumped back to 0). The animated branch now restores
/// the origin without reshuffling, mirroring the non-animated branch.
#[test]
fn test_virtual_workspace_switch_preserves_scroll_with_animations() {
    use Position;

    let config: Config = (
        MainOptions {
            auto_center: Some(false),
            animation_speed: Some(30.0),
            swipe_gesture_fingers: Some(3),
            virtual_workspace_animations: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable.
    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump_event = |h: &mut TestHarness, ev: Event| {
        h.app.world_mut().write_message::<Event>(ev);
        for _ in 0..14 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let pump = |h: &mut TestHarness, c: Command| pump_event(h, Event::Command { command: c });

    // Boot and scroll the strip off the left edge to a non-zero offset.
    pump(&mut h, Command::PrintState);
    pump_event(
        &mut h,
        Event::Swipe {
            delta: 0.4,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: None,
        },
    );

    let strip_x_after_scroll = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("active strip after scroll").0.x
    };
    assert_ne!(
        strip_x_after_scroll, 0,
        "test setup: strip should be scrolled off the left edge, got 0"
    );

    // Switch to an empty VW and back.
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));
    pump(&mut h, Command::Window(Operation::VirtualNumber(0)));

    let strip_x_restored = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("active strip after restore").0.x
    };
    assert_eq!(
        strip_x_restored, strip_x_after_scroll,
        "animated VW restore must preserve the saved scroll position. \
         Expected {strip_x_after_scroll}, got {strip_x_restored}"
    );
}

/// With `virtual_workspace_animations = true`, switching to another virtual
/// workspace must move the previously-active strip (and therefore its windows)
/// off-screen. Regression: `show_active_workspace` queued a `RepositionMarker`
/// to animate the old strip to `bounds.max - 10`, but a cleanup block right
/// after removed the very same marker in the same command flush — so the strip
/// never moved and all of the old workspace's windows stayed visible on top of
/// the workspace we switched to. The cleanup now runs before the hide
/// reposition is queued.
#[test]
fn test_virtual_workspace_switch_hides_old_strip_with_animations() {
    use crate::ecs::{Position, layout::LayoutStrip};

    let config: Config = (
        MainOptions {
            auto_center: Some(false),
            animation_speed: Some(30.0),
            swipe_gesture_fingers: Some(3),
            virtual_workspace_animations: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..14 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    pump(&mut h, Command::PrintState);
    // Leave a window on VW0 (Stay) and spawn VW1 with one window, then switch.
    pump(
        &mut h,
        Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
    );
    pump(&mut h, Command::Window(Operation::VirtualNumber(1)));

    // The inactive VW0 strip must have moved off-screen (its origin parked at
    // bounds.max - 10 = 1014), taking its windows with it.
    let world = h.app.world_mut();
    let mut q = world.query::<(&LayoutStrip, &Position, Has<ActiveWorkspaceMarker>)>();
    let inactive_x = q
        .iter(world)
        .find_map(|(_, pos, active)| (!active).then_some(pos.0.x))
        .expect("an inactive strip exists after switching workspaces");
    assert!(
        inactive_x >= TEST_DISPLAY_WIDTH - 10,
        "inactive strip must be parked off-screen (>= {}), got {inactive_x}",
        TEST_DISPLAY_WIDTH - 10
    );
}

/// Stacking or unstacking the focused window must bring it fully back into
/// view. Regression: `stack_windows_handler` mutated the strip but never
/// reshuffled, so when the strip was scrolled such that the focused window's
/// new column slot fell off-screen, the window stayed partially or fully
/// invisible even though it kept focus. It now reshuffles around the focused
/// window; the edge-clamp in `reshuffle_layout_strip` keeps the strip pinned to
/// the edges.
#[test]
fn test_stack_unstack_brings_focused_window_into_view() {
    fn check_if_offscreen(world: &mut World) {
        let mut q = world.query_filtered::<(&Window, &Position), With<crate::ecs::FocusedMarker>>();
        let (_, position) = q.single(world).expect("a focused window");

        assert!(
            position.x < -(TEST_WINDOW_WIDTH / 4),
            "focused window should be somewhat offscreen after the scroll, got x={}",
            position.x
        );
    }

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(false),
            auto_center: Some(false),
            animation_speed: Some(10000.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable.
    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);

    // Swipe and lift in the same frame so the coast begins before the harness's
    // 500ms command window can discard an idle touch.
    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(120));
    check_if_offscreen(harness.world());

    harness.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Stack(true)),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    assert_window_at!(world, 0, 0, 20);
    assert_window_at!(world, 1, 0, 394);

    let world = harness.world();
    world.write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    world.write_message::<Event>(Event::TouchpadUp);
    harness.advance(Duration::from_millis(80));
    check_if_offscreen(harness.world());

    harness.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Stack(false)),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let entity = find_window_entity(1, world);
    let frame = world
        .get::<Window>(entity)
        .expect("unstacked window")
        .frame();
    assert!(frame.min.x >= 0);
    assert!(frame.max.x <= TEST_DISPLAY_WIDTH);
    assert_eq!(frame.min.y, 20);
}

/// A window parked on a hidden virtual row must stay parked when its app
/// hides and re-shows itself (e.g. 1Password self-activating periodically),
/// which runs the whole unmanage/remanage cycle unprompted. Regression: the
/// remanage path used to reshuffle around the window's popped frame, dragging
/// the hidden strip back on screen and making the window unreachable to
/// commands that only act on the active strip.
#[test]
fn test_app_self_activation_keeps_window_parked_on_hidden_virtual_row() {
    /// Position of the parked window and of the hidden strip holding it.
    fn parked_state(world: &mut World) -> (Origin, Origin) {
        let entity = find_window_entity(0, world);
        let mut strips = world.query::<(&LayoutStrip, &Position, Has<ActiveWorkspaceMarker>)>();
        let (strip_position, active) = strips
            .iter(world)
            .find_map(|(strip, position, active)| {
                (strip.virtual_index == 1 && strip.contains(entity)).then_some((position.0, active))
            })
            .expect("window 0 parked on the hidden virtual row");
        assert!(!active, "virtual row 1 must not be the active one");

        let mut windows = world.query_filtered::<&Position, With<Window>>();
        let window_position = windows.get(world, entity).expect("window 0 position").0;
        (window_position, strip_position)
    }

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // Park the focused window on VW1 while VW0 stays on screen.
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        // The app hides and re-shows itself, unmanaging and remanaging the
        // parked window.
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
        Event::ApplicationVisible {
            pid: TEST_PROCESS_ID,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let parked = std::rc::Rc::new(std::cell::RefCell::new(None));
    let parked_after = parked.clone();

    TestHarness::new()
        .with_windows(2)
        .on_iteration(2, move |world, _state| {
            parked.replace(Some(parked_state(world)));
        })
        .on_iteration(5, move |world, _state| {
            let (window_before, strip_before) =
                parked_after.borrow().expect("parked state was captured");
            let (window_after, strip_after) = parked_state(world);

            assert_eq!(
                window_after, window_before,
                "parked window must keep its off-screen frame across the hide/show cycle"
            );
            assert_eq!(
                strip_after, strip_before,
                "hidden virtual row must not be dragged back on screen"
            );
        })
        .run(commands);
}

/// A `WindowMoved` notification for a window paneru is not currently moving is
/// the app (or the user) moving it, and the layout must take that new origin on
/// board.
#[test]
fn test_foreign_window_move_is_adopted() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            // Snappy, so no `RepositionMarker` is still in flight when the
            // notification below arrives.
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, |_world, state| {
            state.os_move_window(0, Origin::new(77, 88));
        })
        .on_iteration(2, |world, _state| {
            let entity = find_window_entity(0, world);
            let position = world.get::<Position>(entity).expect("window position");
            assert_eq!(
                position.0,
                Origin::new(77, 88),
                "a move paneru did not make must be read back into the layout"
            );
        })
        .run(commands);
}

/// A `WindowMoved` echo of a move paneru itself just made must not perturb the
/// in-flight animation — reading it back naively made the animation and the
/// echo chase each other, causing jitter on every reflow.
///
/// Driven directly at the system instead of through the harness loop: the mock
/// applies its reposition synchronously, so a normal frame would resolve the
/// move before the notification could ever be read back.
#[test]
fn test_own_window_move_echo_is_ignored() {
    use bevy::ecs::system::RunSystemOnce as _;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let state = harness.mock_state.clone();
    let world = harness.world();
    let entity = find_window_entity(0, world);
    let before = world.get::<Position>(entity).expect("window position").0;

    // A move of ours is in flight, and the app reports a frame we didn't ask
    // for. Displaced on the axis the animation leaves alone, so the assertion
    // can't be confused by how far the lerp has run.
    world
        .entity_mut(entity)
        .insert(RepositionMarker(Origin::new(5000, before.y)));
    state.os_move_window(0, Origin::new(before.x, before.y + 888));
    world.write_message(Event::WindowMoved { window_id: 0 });

    world
        .run_system_once(crate::ecs::systems::window_moved_update_frame)
        .expect("running window_moved_update_frame");

    assert_eq!(
        world.get::<Position>(entity).expect("window position").0,
        before,
        "the echo of our own move must not be read back over the animation"
    );
}

/// Duplicate `WindowMoved` and `WindowResized` events for the same window in
/// one tick must deduplicate so `update_frame()` runs at most once per window
/// per frame and top-edge stacked resize adjustments are not applied twice.
#[test]
fn test_window_moved_and_resized_dedup_per_frame() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::Bounds;
    use crate::manager::{MockWindowApi, Window};

    // Case 1: burst of `WindowMoved` events for window 0 calls `update_frame()` once.
    {
        let mut harness = TestHarness::new().with_windows(1);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(200));

        let world = harness.world();
        let entity = find_window_entity(0, world);
        assert!(
            world.get::<RepositionMarker>(entity).is_none(),
            "test setup: window 0 must have finished initial positioning"
        );
        let moved_frame = IRect::new(123, 456, 123 + TEST_WINDOW_WIDTH, 456 + TEST_WINDOW_HEIGHT);

        let mut mock_win = MockWindowApi::new();
        mock_win.expect_id().return_const(0);
        mock_win
            .expect_update_frame()
            .times(1)
            .returning(move || Ok(moved_frame));
        world
            .entity_mut(entity)
            .insert(Window::new(Box::new(mock_win)));

        for _ in 0..4 {
            world.write_message(Event::WindowMoved { window_id: 0 });
        }
        world
            .run_system_once(crate::ecs::systems::window_moved_update_frame)
            .expect("running window_moved_update_frame");

        assert_eq!(
            world.get::<Position>(entity).expect("window position").0,
            moved_frame.min
        );
    }

    // Case 2: burst of `WindowResized` events on the bottom window of a stack
    // calls `update_frame()` once and shrinks the window above by `diff` once.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::East)),
            },
            Event::Command {
                command: Command::Window(Operation::Stack(true)),
            },
        ]);
        harness.advance(Duration::from_millis(500));

        let world = harness.world();
        let top_entity = find_window_entity(0, world);
        let bottom_entity = find_window_entity(1, world);
        assert!(
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.above(bottom_entity) == Some(top_entity)),
            "test setup: window 1 must be stacked below window 0"
        );
        let top_height_before = world.get::<Bounds>(top_entity).expect("top bounds").0.y;
        let bottom_pos = world.get::<Position>(bottom_entity).expect("bottom pos").0;
        let bottom_bounds = world.get::<Bounds>(bottom_entity).expect("bottom bounds").0;

        // Simulate dragging the bottom window's top edge up by 20 px.
        let diff = 20;
        let resized_frame = IRect::from_corners(
            Origin::new(bottom_pos.x, bottom_pos.y - diff),
            Origin::new(
                bottom_pos.x + bottom_bounds.x,
                bottom_pos.y + bottom_bounds.y,
            ),
        );

        let mut mock_win = MockWindowApi::new();
        mock_win.expect_id().return_const(1);
        mock_win
            .expect_update_frame()
            .times(1)
            .returning(move || Ok(resized_frame));
        world
            .entity_mut(bottom_entity)
            .insert(Window::new(Box::new(mock_win)));

        for _ in 0..4 {
            world.write_message(Event::WindowResized { window_id: 1 });
        }
        world
            .run_system_once(crate::ecs::systems::window_resized_update_frame)
            .expect("running window_resized_update_frame");

        assert_eq!(
            world.get::<Bounds>(bottom_entity).expect("bottom bounds").0,
            resized_frame.size()
        );
        assert_eq!(
            world.get::<Bounds>(top_entity).expect("top bounds").0.y,
            top_height_before - diff,
            "duplicate WindowResized events in one tick must adjust the above window only once"
        );
    }
}

/// `front_switched_trigger` and `window_focused_trigger` must share a single
/// `app.focused_window_id()` AX read within the same frame, and an echo of our
/// own `focus_entity` while `VerifyFocus` is active on a non-tabbed window must
/// skip re-querying `app.focused_window_id()`.
#[test]
fn test_window_focused_eliminates_duplicate_focused_window_id_reads() {
    use crate::ecs::VerifyFocus;
    use crate::manager::Application;
    use crate::manager::app::MockApplicationApi;
    use crate::platform::ProcessSerialNumber;

    // Case 1: `ApplicationFrontSwitched` + same-frame `WindowFocused` calls
    // `focused_window_id()` exactly once across both systems.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(200));

        let psn = ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        };
        let world = harness.world();
        let app_entity = world
            .query_filtered::<Entity, With<Application>>()
            .single(world)
            .expect("single test app");

        let mut mock_app = MockApplicationApi::new();
        mock_app.expect_pid().return_const(TEST_PROCESS_ID);
        mock_app.expect_psn().return_const(psn);
        mock_app.expect_name().return_const("TestApp".to_string());
        mock_app
            .expect_bundle_id()
            .return_const(Some("com.test.app".to_string()));
        mock_app.expect_is_frontmost().returning(|| true);
        mock_app
            .expect_focused_window_id()
            .times(1)
            .returning(|| Ok(1));
        world
            .entity_mut(app_entity)
            .insert(Application::new(Box::new(mock_app)));

        world.write_message(Event::ApplicationFrontSwitched { psn });
        world.write_message(Event::WindowFocused { window_id: 1 });
        harness.app.update();

        assert_focused!(harness.world(), 1);
    }

    // Case 2: Echo `Event::WindowFocused` for our own `focus_entity` while
    // `VerifyFocus` is active on a non-tabbed window makes zero AX reads.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(200));

        // Drive one frame so `VerifyFocus` (300ms timeout) is still live when
        // the OS focus echo arrives on the next tick.
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        });
        harness.app.update();

        let world = harness.world();
        let focused_entity = find_window_entity(1, world);
        assert!(
            world.get::<VerifyFocus>(focused_entity).is_some(),
            "test setup: window 1 must carry VerifyFocus right after Focus(East)"
        );

        let psn = ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        };
        let app_entity = world
            .query_filtered::<Entity, With<Application>>()
            .single(world)
            .expect("single test app");

        let mut mock_app = MockApplicationApi::new();
        mock_app.expect_pid().return_const(TEST_PROCESS_ID);
        mock_app.expect_psn().return_const(psn);
        mock_app.expect_name().return_const("TestApp".to_string());
        mock_app
            .expect_bundle_id()
            .return_const(Some("com.test.app".to_string()));
        mock_app.expect_is_frontmost().returning(|| true);
        mock_app.expect_focused_window_id().never();
        world
            .entity_mut(app_entity)
            .insert(Application::new(Box::new(mock_app)));

        world.write_message(Event::WindowFocused { window_id: 1 });
        harness.app.update();

        assert_focused!(harness.world(), 1);
    }
}

#[test]
fn test_virtual_directions_first_last_east_west() {
    use crate::config::{Config, MainOptions};

    let config: Config = (
        MainOptions {
            reap_empty_workspaces: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let commands = vec![
        // iteration 0: Create VW1
        Event::Command {
            command: Command::Window(Operation::VirtualAdd),
        },
        // iteration 1: Create VW2
        Event::Command {
            command: Command::Window(Operation::VirtualAdd),
        },
        // iteration 2: Switch First -> VW0
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::First)),
        },
        // iteration 3: Switch East (alias for South/next) -> VW1
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::East)),
        },
        // iteration 4: Switch Last -> VW2
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::Last)),
        },
        // iteration 5: Switch West (alias for North/prev) -> VW1
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::West)),
        },
        // iteration 6: Switch First -> VW0
        Event::Command {
            command: Command::Window(Operation::Virtual(Direction::First)),
        },
        // iteration 7: Move focused window to Last with Follow -> moves to VW2 & follows to VW2
        Event::Command {
            command: Command::Window(Operation::VirtualMove(Direction::Last, MoveFocus::Follow)),
        },
        // iteration 8: Move focused window to First with Follow -> moves to VW0 & follows to VW0
        Event::Command {
            command: Command::Window(Operation::VirtualMove(Direction::First, MoveFocus::Follow)),
        },
    ];

    let assert_active_vw = |expected: u32| {
        move |world: &mut World, _state: MockState| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, expected);
        }
    };

    TestHarness::new()
        .with_config(config)
        .with_windows(6)
        .on_iteration(2, assert_active_vw(0))
        .on_iteration(3, assert_active_vw(1))
        .on_iteration(4, assert_active_vw(2))
        .on_iteration(5, assert_active_vw(1))
        .on_iteration(6, assert_active_vw(0))
        .on_iteration(7, assert_active_vw(2))
        .on_iteration(8, assert_active_vw(0))
        .run(commands);
}

/// Focusing an unknown window (e.g. clicking an unmanaged tab or window)
/// must trigger auto-discovery and manage it on the fly into ECS.
#[test]
fn test_auto_discover_unmanaged_focused_window() {
    let events = vec![
        // Iteration 0: Boot with 1 managed window (window 0).
        Event::Command {
            command: Command::PrintState,
        },
        // Iteration 1: Send focus event for unmanaged window 1.
        Event::WindowFocused { window_id: 1 },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, |world, state| {
            // Verify window 1 is not in ECS yet.
            let mut query = world.query::<&crate::manager::Window>();
            let is_managed = query.iter(world).any(|w| w.id() == 1);
            assert!(!is_managed, "Window 1 should not be managed yet");

            // Spawn window 1 in mock state without sending AX notification to Paneru (unmanaged tab).
            state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                1,
                bevy::math::IRect::from_corners(
                    bevy::math::IVec2::new(0, 0),
                    bevy::math::IVec2::new(400, 400),
                ),
            );
            state.focus_window(1);
        })
        .on_iteration(1, |world, _state| {
            // Verify window 1 is now auto-discovered and managed in ECS.
            let mut query = world.query::<&crate::manager::Window>();
            let is_managed = query.iter(world).any(|w| w.id() == 1);
            assert!(
                is_managed,
                "Window 1 should be auto-discovered and managed in ECS after receiving focus"
            );
        })
        .run(events);
}

/// Discovery asks only the app that owns the focused window, as the window
/// server has it: asking the others in turn held every keystroke behind the
/// input tap for as long as the unresponsive ones took to time out.
#[test]
fn test_auto_discover_asks_only_the_owner() {
    const OWNER: Pid = TEST_PROCESS_ID + 1;
    let events = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::WindowFocused { window_id: 1 },
    ];

    TestHarness::new()
        .with_windows(1)
        .with_app(OWNER, "owner", "Owner", |app| app.is_frontmost = false)
        .on_iteration(0, |_world, state| {
            state.spawn_window(
                OWNER,
                TEST_WORKSPACE_ID,
                1,
                bevy::math::IRect::from_corners(
                    bevy::math::IVec2::new(0, 0),
                    bevy::math::IVec2::new(400, 400),
                ),
            );
            state.update_app(OWNER, |app| app.focused_window_id = Some(1));
            state.take_app_reads(TEST_PROCESS_ID);
        })
        .on_iteration(1, |world, state| {
            let mut query = world.query::<&crate::manager::Window>();
            assert!(
                query.iter(world).any(|w| w.id() == 1),
                "Window 1 should be discovered in the app that owns it"
            );
            assert_eq!(
                state.take_app_reads(TEST_PROCESS_ID),
                0,
                "The frontmost app doesn't own window 1 and shouldn't be asked"
            );
        })
        .run(events);
}

/// The centering config the manual-offset tests share: `auto_center` off and
/// `continuous_swipe` off is the combination that arms the edge invariant in
/// `reshuffle_layout_strip`, which is what used to snap a centered strip back
/// to the display's left edge.
fn manual_offset_config() -> Config {
    (
        MainOptions {
            auto_center: Some(false),
            continuous_swipe: Some(false),
            animation_speed: Some(10000.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Where window 0 sits once `Operation::Center` has placed it.
const CENTERED_X: i32 = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;

fn active_strip_entity(world: &mut World) -> Entity {
    let mut query =
        world.query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>();
    query.single(world).expect("exactly one active strip")
}

fn has_manual_offset(world: &mut World) -> bool {
    let entity = active_strip_entity(world);
    world.get::<ManualStripOffset>(entity).is_some()
}

fn window_x(world: &mut World, id: WinID) -> i32 {
    let mut query = world.query::<&Window>();
    query
        .iter(world)
        .find(|window| window.id() == id)
        .expect("window not found")
        .frame()
        .min
        .x
}

/// A repeated OS focus event for the window that already holds focus — what a
/// browser emits when a new tab opens — is not new layout information. It used
/// to run a full reshuffle, which re-derived the strip offset and threw away a
/// manual centering.
#[test]
fn test_center_survives_repeated_focus_event() {
    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: center it.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the repeated focus event queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");
            // The app re-announces the window that already holds focus.
            state.focus_window(0);
        })
        .on_iteration(2, |world, _state| {
            assert_eq!(
                window_x(world, 0),
                CENTERED_X,
                "a repeated focus event must not undo the centering"
            );
            assert!(
                has_manual_offset(world),
                "the manual offset must survive a repeated focus event"
            );
        })
        .run(commands);
}

/// The offset is only a claim about the layout it was taken on. Adding a window
/// changes that layout, so the next reshuffle derives a fresh offset and the
/// strip goes back to the edge invariant.
#[test]
fn test_center_dropped_when_window_added() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the sixth window spawned below joins the strip.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: a focus change asks for a reshuffle on the new layout.
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");

            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                5,
                IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(
                window_x(world, 0),
                0,
                "a reshuffle on a changed layout must re-derive the offset"
            );
            assert!(
                !has_manual_offset(world),
                "adding a window must invalidate the manual offset"
            );
        })
        .run(commands);
}

/// Skipping the reshuffle must not strand a window off-screen: if the strip has
/// scrolled the focused window past an edge, a focus event still has to bring
/// it back — and the manual placement it contradicts is dropped with it.
#[test]
fn test_partly_hidden_window_still_scrolled_into_view_after_center() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the strip is dragged left below, hiding half of window 0.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: the focus event queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");

            // Push the strip a full window width further left than the
            // centering did, which drags window 0 off the left edge.
            let strip_entity = active_strip_entity(world);
            let displaced = {
                let position = world.get::<Position>(strip_entity).expect("strip position");
                Origin::new(position.0.x - TEST_WINDOW_WIDTH, position.0.y)
            };
            world.entity_mut(strip_entity).insert(Position(displaced));
        })
        .on_iteration(2, |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(3, |world, _state| {
            assert!(
                window_x(world, 0) >= 0,
                "a window scrolled off the left edge must be brought back into view, got {}",
                window_x(world, 0)
            );
            assert!(
                !has_manual_offset(world),
                "a manual offset that hides its own window is stale"
            );
        })
        .run(commands);
}

/// Switching virtual workspaces re-places the strip from its saved origin, so
/// the manual claim on the old offset goes away with the switch.
#[test]
fn test_center_dropped_on_virtual_workspace_switch() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: move a window to VW1 and follow it there.
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        // 3: back to VW0.
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert!(has_manual_offset(world), "center must mark the strip");
        })
        .on_iteration(3, |world, _state| {
            assert!(
                !has_manual_offset(world),
                "a workspace switch must invalidate the manual offset"
            );
        })
        .run(commands);
}

/// Once the user drives the strip by hand, the earlier placement no longer
/// describes where they want it.
#[test]
fn test_center_dropped_on_user_swipe() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the user swipes the strip.
        Event::Swipe {
            delta: -0.2,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: None,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert!(has_manual_offset(world), "center must mark the strip");
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !has_manual_offset(world),
                "a user swipe must invalidate the manual offset"
            );
        })
        .run(commands);
}

/// Cmd-Tab into an app parked on another virtual workspace must land focus on
/// that app's window. Regression: with `virtual_workspace_animations = true`,
/// the animated branch of `show_active_workspace` restored the strip's
/// remembered focus unconditionally, so activating the strip through a focus
/// event immediately yanked focus onto whatever was focused there last.
#[test]
fn test_focus_into_hidden_virtual_workspace_keeps_target_window() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(30.0),
            virtual_workspace_animations: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let commands = vec![
        // 0: boot.
        Event::MenuOpened { window_id: 0 },
        // 1: window 2 takes focus.
        Event::Command {
            command: Command::PrintState,
        },
        // 2: park it on VW1.
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        // 3: window 3 takes focus.
        Event::Command {
            command: Command::PrintState,
        },
        // 4: park it on VW1 too, leaving VW1 = [2, 3].
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        // 5: visit VW1.
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        // 6: focus window 3 there, so that is what VW1 remembers.
        Event::Command {
            command: Command::PrintState,
        },
        // 7: back to VW0, parking VW1.
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        // 8: the Cmd-Tab into window 2 queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .on_iteration(0, |_world, state| {
            state.focus_window(2);
        })
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 2);
        })
        .on_iteration(2, |_world, state| {
            state.focus_window(3);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 3);
        })
        .on_iteration(5, |_world, state| {
            state.focus_window(3);
        })
        .on_iteration(6, |world, _state| {
            assert_focused!(world, 3);
        })
        .on_iteration(7, |_world, state| {
            // Cmd-Tab straight into window 2, the other window on VW1.
            state.focus_window(2);
        })
        .on_iteration(8, |world, _state| {
            assert_focused!(world, 2);
        })
        .run(commands);
}

/// Cmd-Tab into a window left hanging off the edge of a hidden virtual
/// workspace must scroll that workspace's strip far enough to show all of it.
/// Regression: `show_active_workspace` restored the strip to the offset it had
/// when it was parked, which says nothing about the window that just took
/// focus, and `window_hidden_ratio` lets the reshuffle leave a window that far
/// over an edge alone - so nothing brought it back.
#[test]
fn test_focus_into_hidden_virtual_workspace_exposes_target_window() {
    /// How far window 2 hangs off the left edge while VW1 is parked: a
    /// quarter of it, which `window_hidden_ratio` below tolerates.
    const OVERHANG: i32 = TEST_WINDOW_WIDTH / 4;

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            virtual_workspace_animations: Some(true),
            auto_center: Some(false),
            // A reshuffle may leave a window up to half hidden where it is,
            // so exposing this one is down to the workspace restore itself.
            window_hidden_ratio: Some(0.5),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // Park windows 2 to 5 on VW1: four 400px columns on a 1024px display, so
    // the strip is wider than the screen and has somewhere to scroll to.
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    for _ in 0..4 {
        commands.push(Event::Command {
            command: Command::PrintState,
        });
        commands.push(Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        });
    }
    commands.extend([
        // 9: visit VW1.
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        // 10: the strip is dragged left below, leaving window 2 hanging off.
        Event::Command {
            command: Command::PrintState,
        },
        // 11: park VW1 at that offset.
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        // 12: the Cmd-Tab into window 2 queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ]);

    let focus_next = |id: WinID| move |_world: &mut World, state: MockState| state.focus_window(id);
    TestHarness::new()
        .with_config(config)
        .with_windows(6)
        .on_iteration(0, focus_next(2))
        .on_iteration(2, focus_next(3))
        .on_iteration(4, focus_next(4))
        .on_iteration(6, focus_next(5))
        .on_iteration(8, focus_next(5))
        .on_iteration(9, move |world, _state| {
            // Slide VW1 so window 2 hangs off the left edge by a quarter.
            let strip_entity = active_strip_entity(world);
            world
                .entity_mut(strip_entity)
                .insert(Position(Origin::new(-OVERHANG, TEST_MENUBAR_HEIGHT)));
        })
        .on_iteration(10, move |world, _state| {
            assert_eq!(
                window_x(world, 2),
                -OVERHANG,
                "test setup: window 2 must hang off the left edge before parking"
            );
        })
        // Cmd-Tab straight into window 2, now that VW1 is parked.
        .on_iteration(11, focus_next(2))
        .on_iteration(12, |world, _state| {
            assert_focused!(world, 2);
            assert_eq!(
                window_x(world, 2),
                0,
                "the workspace restore must show all of the window it was activated for"
            );
        })
        .run(commands);
}

/// Invoking `Operation::CopyRule` copies a valid window rule snippet
/// for the focused window to the clipboard.
#[test]
fn test_copy_window_rule_command() {
    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: copy window rule for the focused window.
        Event::Command {
            command: Command::Window(Operation::CopyRule),
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |_world, _state| {
            let copied = crate::pasteboard::get_test_clipboard()
                .expect("clipboard should have been populated");
            assert!(
                copied.contains("[windows.testapp]") || copied.contains("windows = {"),
                "copied snippet should contain window rule, got: {copied}"
            );
            assert!(
                copied.contains("bundle_id = \"test\""),
                "copied snippet should contain bundle id, got: {copied}"
            );
            assert!(
                copied.contains("title = \"^Window 0$\""),
                "copied snippet should contain exact anchored window title, got: {copied}"
            );
        })
        .run(commands);
}

/// `virtualnum` on a missing row spawns it — row 0 included. Row 0 used to be
/// the one index that bailed out instead, so a space that had lost its row 0
/// could never switch back to workspace "1".
#[test]
fn test_virtual_number_recreates_missing_baseline_row() {
    let commands = vec![
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
    ];

    // Move both windows onto row 1 and switch there, then drop row 0 the way a
    // display change does, leaving the space numbered from "2".
    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let row_zero = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.virtual_index == 0)
                .map(|(entity, _)| entity)
                .expect("row 0 should still exist before it is dropped");
            world.entity_mut(row_zero).despawn();

            let indexes = world
                .query::<&LayoutStrip>()
                .iter(world)
                .map(|strip| strip.virtual_index)
                .collect::<Vec<_>>();
            assert_eq!(indexes, vec![1], "only row 1 should be left");
        })
        .on_iteration(2, |world, _state| {
            let recreated = world
                .query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>()
                .iter(world)
                .filter(|(strip, _)| strip.virtual_index == 0)
                .map(|(_, active)| active)
                .collect::<Vec<_>>();
            assert_eq!(
                recreated,
                vec![true],
                "virtualnum 0 should recreate row 0 and make it active"
            );
        })
        .run(commands);
}

/// Moving a window to a missing row spawns it — row 0 included. Row 0 used to
/// be refused here too, so a space that had lost its row 0 could not even send
/// a window back to workspace "1".
#[test]
fn test_virtual_move_number_recreates_missing_baseline_row() {
    let commands = vec![
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(0, MoveFocus::Follow)),
        },
    ];

    // Park both windows on row 1 and drop the emptied row 0 the way a display
    // change does, leaving the space numbered from "2".
    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let row_zero = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.virtual_index == 0)
                .map(|(entity, _)| entity)
                .expect("row 0 should still exist before it is dropped");
            world.entity_mut(row_zero).despawn();
        })
        .on_iteration(2, |world, _state| {
            let focused = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .single(world)
                .expect("the followed window should be focused");
            let recreated = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|strip| strip.virtual_index == 0)
                .map(|strip| strip.contains(focused))
                .collect::<Vec<_>>();
            assert_eq!(
                recreated,
                vec![true],
                "the moved window should land on a single recreated row 0"
            );
        })
        .run(commands);
}

/// Issuing a keyboard focus command to an off-edge window must compute the
/// strip target, project all window targets against that strip target, and
/// advance their positions on the very first `app.update()` frame (Frame 0),
/// rather than lagging by extra frames.
#[test]
fn test_focus_command_starts_animation_on_first_frame() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(10.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    let initial_strip_x = {
        let world = harness.world();
        world
            .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active strip")
            .x
    };
    let initial_win0_x = {
        let world = harness.world();
        let entity = find_window_entity(0, world);
        world.get::<Position>(entity).expect("window 0 pos").x
    };

    // Issue Focus(Last) to move focus from window 0 (at index 0) to window 2
    // (at index 2, x=800..1200, partially offscreen right), scrolling the strip on Frame 0.
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        });

    // Run a single frame (Frame 0).
    harness.app.update();

    let world = harness.world();
    let (strip_pos, strip_reposition) = world
        .query_filtered::<(&Position, Option<&RepositionMarker>), With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip");
    assert!(
        strip_reposition.is_some(),
        "active strip should have RepositionMarker on Frame 0"
    );
    assert_ne!(
        strip_pos.x, initial_strip_x,
        "active strip should already have advanced on Frame 0"
    );

    let win0_entity = find_window_entity(0, world);
    let win0_pos = world.get::<Position>(win0_entity).expect("window 0 pos");
    let win0_reposition = world.get::<RepositionMarker>(win0_entity);
    assert!(
        win0_reposition.is_some(),
        "window 0 should have RepositionMarker on Frame 0"
    );
    assert_ne!(
        win0_pos.x, initial_win0_x,
        "window 0 should already have advanced on Frame 0"
    );
}

// Captured live Emacs relaunch failed registration before an
// Application entity existed. Retry the same observer rather than recreating it.
#[test]
fn observer_registration_failure_keeps_application() {
    observer_registration_recovery(true);
}

#[test]
fn observer_registration_partial_keeps_application() {
    observer_registration_recovery(false);
}

fn observer_registration_recovery(all_failed: bool) {
    use crate::ecs::{BProcess, FreshMarker};
    use crate::manager::{Application, WindowManager};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 44;
    harness.mock_state.spawn_app(pid, "org.gnu.Emacs", "Emacs");
    let ready = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut wm = harness.mock_state.create_window_manager();
    let state = harness.mock_state.clone();
    let app_ready = ready.clone();
    let app_calls = calls.clone();
    wm.expect_new_application()
        .times(1)
        .returning(move |process| {
            let ready = app_ready.clone();
            let calls = app_calls.clone();
            Ok(
                state.create_application_with_observer(process.pid(), move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    if ready.load(Ordering::Relaxed) {
                        Ok(true)
                    } else if all_failed {
                        Err(crate::errors::Error::Generic(
                            "AX temporarily unavailable".into(),
                        ))
                    } else {
                        Ok(false)
                    }
                }),
            )
        });
    harness.world().insert_resource(WindowManager(Box::new(wm)));
    let process = harness.mock_state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));
    harness.advance(Duration::from_millis(200));
    let world = harness.world();
    assert!(
        world
            .query::<&Application>()
            .iter(world)
            .any(|app| app.pid() == pid),
        "failed registration must retain Application and its observer"
    );

    harness.advance(Duration::from_secs(12));
    // Poll windows independently of successful subscription. There is no
    // creation/focus notification to rescue this launch.
    harness.mock_state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        44,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness.advance(Duration::from_secs(2));
    find_window_entity(44, harness.world());
    assert!(calls.load(Ordering::Relaxed) > 1, "registration must retry");

    ready.store(true, Ordering::Relaxed);
    harness.advance(Duration::from_secs(2));
    let settled_calls = calls.load(Ordering::Relaxed);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        settled_calls,
        "successful registration must stop retrying"
    );
}

/// Installs a `WindowManager` mock that accepts newly launched applications and
/// returns a counter of main-thread accessibility calls made to `pid`.
fn count_main_thread_calls(harness: &mut TestHarness, pid: Pid) -> impl Fn() -> usize + use<> {
    use crate::manager::WindowManager;

    let state = harness.mock_state.clone();
    let mut wm = state.create_window_manager();
    let apps = state.clone();
    wm.expect_new_application()
        .returning(move |process| Ok(apps.create_application(process.pid())));
    harness.world().insert_resource(WindowManager(Box::new(wm)));
    move || state.take_app_observes(pid) + state.take_app_reads(pid)
}

/// Each main-thread call to an application that does not answer holds every
/// keystroke for the accessibility timeout. After the first one, only worker
/// threads may ask, and the application is adopted once it answers.
#[test]
fn launched_app_that_stops_answering_is_probed_off_the_main_thread() {
    use crate::ecs::{BProcess, FreshMarker};

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 44;
    let state = harness.mock_state.clone();
    state.spawn_app(pid, "com.example.Busy", "Busy");
    state.update_app(pid, |app| app.unresponsive = true);
    state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        44,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let main_thread_calls = count_main_thread_calls(&mut harness, pid);
    let process = state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));

    harness.advance(Duration::from_secs(30));
    assert_eq!(
        main_thread_calls(),
        1,
        "only the first registration may wait on the stuck application"
    );

    state.update_app(pid, |app| app.unresponsive = false);
    harness.advance(Duration::from_secs(9));
    find_window_entity(44, harness.world());
    main_thread_calls();
    harness.advance(Duration::from_secs(5));
    assert_eq!(main_thread_calls(), 0, "an adopted application is settled");
}

/// The same holds for an application that was already stuck when Paneru started.
#[test]
fn running_app_that_stops_answering_is_probed_off_the_main_thread() {
    let pid = TEST_PROCESS_ID + 1;
    let mut harness = TestHarness::new().with_app(pid, "com.example.Busy", "Busy", |app| {
        app.unresponsive = true;
    });
    let state = harness.mock_state.clone();
    state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        44,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness.advance(Duration::from_secs(1));
    state.take_app_reads(pid);

    harness.advance(Duration::from_secs(30));
    assert_eq!(
        state.take_app_reads(pid),
        0,
        "a stuck application must not be listed on the main thread"
    );

    state.update_app(pid, |app| app.unresponsive = false);
    harness.advance(Duration::from_secs(9));
    find_window_entity(44, harness.world());
}

/// Failed worker probes must rest with capped backoff instead of spinning
/// continuously, and stop after a bounded budget while keeping the
/// `Application` entity alive for focus-based discovery.
#[test]
fn unresponsive_app_backs_off_worker_probes_and_eventually_stops() {
    let pid = TEST_PROCESS_ID + 1;
    let mut harness = TestHarness::new().with_app(pid, "com.example.Busy", "Busy", |app| {
        app.unresponsive = true;
    });
    let state = harness.mock_state.clone();
    harness.advance(Duration::from_secs(30));

    let probes_first_30s = state.take_app_probes(pid);
    assert!(
        (4..=8).contains(&probes_first_30s),
        "expected backed-off worker probes in first 30s, got {probes_first_30s}"
    );
    assert_eq!(state.take_app_reads(pid), 0);

    // Advance well past the ~2 minute bounded budget.
    harness.advance(Duration::from_secs(150));
    state.take_app_probes(pid);
    state.take_app_observes(pid);
    state.take_app_reads(pid);

    // Once the budget expires, neither worker probes nor main-thread calls continue,
    // while the Application entity remains present for focus-based discovery.
    harness.advance(Duration::from_secs(30));
    assert_eq!(
        state.take_app_probes(pid),
        0,
        "worker probes must stop once the budget is exhausted"
    );
    assert_eq!(
        state.take_app_observes(pid) + state.take_app_reads(pid),
        0,
        "main-thread polling must stay idle after giving up"
    );
    let mut apps = harness.world().query::<&crate::manager::Application>();
    assert!(
        apps.iter(harness.world()).any(|app| app.pid() == pid),
        "Application entity should stay alive for focus-based discovery"
    );
}

/// When an app answers worker probes (`kAXRoleAttribute`) but main-thread
/// `observe()` still stalls past the timeout threshold, Paneru must skip
/// `window_list()` on that tick and stop retrying once the stall cap is reached.
#[test]
fn probe_answering_app_that_stalls_observe_skips_window_list_and_caps_retries() {
    use crate::ecs::{BProcess, FreshMarker};

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 45;
    let state = harness.mock_state.clone();
    state.spawn_app(pid, "com.example.HalfBusy", "HalfBusy");
    state.update_app(pid, |app| {
        app.unresponsive = true;
        app.probe_answers = Some(true);
        app.observe_delay = Duration::from_millis(105);
    });
    let _ = count_main_thread_calls(&mut harness, pid);
    let process = state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));

    harness.advance(Duration::from_secs(60));
    assert_eq!(
        state.take_app_reads(pid),
        0,
        "window_list must not run on the main thread when observe() stalled"
    );
    assert_eq!(
        state.take_app_observes(pid),
        6,
        "expected 1 initial observe() plus 5 capped stall retries"
    );
    assert_eq!(
        state.take_app_probes(pid),
        5,
        "expected 5 worker probes matching the 5 stall retries"
    );

    // Advancing further must not resume main-thread polling via PendingWindowRecovery
    // or retry_application_observers.
    harness.advance(Duration::from_secs(30));
    assert_eq!(state.take_app_reads(pid), 0);
    assert_eq!(state.take_app_observes(pid), 0);
    assert_eq!(state.take_app_probes(pid), 0);
}

/// Adopting a launched app inside its `FreshMarker` grace period clears
/// `FreshMarker` right away instead of letting `add_launched_application` do a
/// redundant main-thread `window_list()` round-trip 200ms later.
#[test]
fn adopted_app_removes_fresh_marker_without_redundant_window_list() {
    use crate::ecs::{BProcess, FreshMarker};

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 46;
    let state = harness.mock_state.clone();
    state.spawn_app(pid, "com.example.SlowLaunch", "SlowLaunch");
    state.update_app(pid, |app| app.unresponsive = true);
    state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        46,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let _ = count_main_thread_calls(&mut harness, pid);
    let process = state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));

    // Initial observe() times out; still well within the 10s FreshMarker window.
    harness.advance(Duration::from_millis(500));
    assert_eq!(state.take_app_reads(pid), 0);

    state.update_app(pid, |app| app.unresponsive = false);
    harness.advance(Duration::from_secs(3));
    find_window_entity(46, harness.world());
    assert_eq!(
        state.take_app_reads(pid),
        1,
        "adoption should list windows once without a follow-up FreshMarker poll"
    );
}

/// Exit cleanup must leave a floating window exactly where the user put it,
/// while a tiled window parked off-screen still comes back onto a display.
///
/// Driven directly at `systems::cleanup_on_exit` to assert the restored frames
/// in isolation.
#[test]
fn test_exit_cleanup_leaves_floating_windows_in_place() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const FLOAT_PID: Pid = TEST_PROCESS_ID + 1;
    const TILED: WinID = 0;
    const FLOATING: WinID = 1;

    let mut params = WindowParams::new(".*", Some("float.app".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut harness =
        TestHarness::new()
            .with_config(config)
            .with_app(FLOAT_PID, "float.app", "FloatApp", |_| {});
    let state = harness.mock_state.clone();
    let tiled = state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        TILED,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let floating = state.spawn_window(
        FLOAT_PID,
        TEST_WORKSPACE_ID,
        FLOATING,
        IRect::new(37, 41, 37 + 300, 41 + 200),
    );
    harness
        .world()
        .trigger(SpawnWindowTrigger(vec![tiled, floating]));
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let floating_entity = find_window_entity(FLOATING, world);
    assert!(
        matches!(
            world.entity(floating_entity).get::<Unmanaged>(),
            Some(Unmanaged::Floating)
        ),
        "the floating rule should apply"
    );

    // A scrolled strip parks tiled windows past the display edge.
    state.os_move_window(TILED, Origin::new(TEST_DISPLAY_WIDTH + 500, 100));

    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let frame_of = |world: &mut World, id: WinID| {
        world
            .query::<&Window>()
            .iter(world)
            .find(|window| window.id() == id)
            .expect("window exists")
            .frame()
    };

    assert_eq!(
        frame_of(world, FLOATING),
        IRect::new(37, 41, 337, 241),
        "exit cleanup must not move or resize a floating window"
    );

    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let tiled_frame = frame_of(world, TILED);
    assert!(
        display.contains(tiled_frame.min) && display.contains(tiled_frame.max),
        "exit cleanup must bring a tiled window fully onto a display, got {tiled_frame:?}"
    );
}

/// Exit cleanup must leave a minimized window's frame alone, so it comes back
/// where it was when the user restores it.
#[test]
fn test_exit_cleanup_leaves_minimized_windows_in_place() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const MINIMIZED: WinID = 1;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    state.os_minimize_window(MINIMIZED, true);
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let entity = find_window_entity(MINIMIZED, world);
    assert!(
        matches!(
            world.entity(entity).get::<Unmanaged>(),
            Some(Unmanaged::Minimized)
        ),
        "the window should be minimized"
    );
    let before = world
        .entity(entity)
        .get::<Window>()
        .expect("window")
        .frame();

    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let after = world
        .entity(entity)
        .get::<Window>()
        .expect("window")
        .frame();
    assert_eq!(
        after, before,
        "exit cleanup must not move or resize a minimized window"
    );
}

/// Hiding an app marks its tiled windows `Unmanaged::Hidden` but leaves their
/// tiled frames, some of them parked at the display edge. Exit cleanup must
/// still center them, or they come back as slivers when the user unhides the
/// app after Paneru has quit.
#[test]
fn test_exit_cleanup_centers_hidden_app_windows() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const WINDOWS: i32 = 5;

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
    ];

    TestHarness::new()
        .with_windows(WINDOWS)
        .on_iteration(1, |world, _state| {
            let mut query = world.query::<(&Window, Option<&Unmanaged>)>();
            let off_screen = query
                .iter(world)
                .inspect(|(window, unmanaged)| {
                    assert!(
                        matches!(unmanaged, Some(Unmanaged::Hidden)),
                        "window {} should be hidden with its app",
                        window.id()
                    );
                })
                .filter(|(window, _)| window.frame().max.x > TEST_DISPLAY_WIDTH)
                .count();
            assert!(
                off_screen > 0,
                "some windows should reach past the display edge"
            );

            world.write_message(AppExit::Success);
            world
                .run_system_once(crate::ecs::systems::cleanup_on_exit)
                .expect("running cleanup_on_exit");

            let mut query = world.query::<&Window>();
            let mut frames = query
                .iter(world)
                .map(|window| (window.id(), window.frame()))
                .collect::<Vec<_>>();
            frames.sort_by_key(|(id, _)| *id);
            let centered = frames
                .iter()
                .map(|(id, frame)| {
                    let origin = Origin::new(
                        (TEST_DISPLAY_WIDTH - frame.width()) / 2,
                        TEST_MENUBAR_HEIGHT
                            + (TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT - frame.height()) / 2,
                    );
                    (*id, IRect::from_corners(origin, origin + frame.size()))
                })
                .collect::<Vec<_>>();
            assert_eq!(frames.len(), WINDOWS as usize);
            assert_eq!(
                frames, centered,
                "exit cleanup must center every hidden window"
            );
        })
        .run(commands);
}

/// Quitting while the strip is still animating must not let the animation
/// write over the frames exit cleanup restores in the same frame.
#[test]
fn test_exit_mid_animation_keeps_the_restored_frames() {
    use bevy::app::{AppExit, Last, PostUpdate};
    use bevy::ecs::system::RunSystemOnce;

    use crate::manager::Display;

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
        .with_window(0, |window| {
            window.frame = IRect::new(100, 120, 100 + 700, 120 + 400);
        })
        .with_window(1, |window| {
            window.frame = IRect::new(200, 150, 200 + 700, 150 + 300);
        });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(3));
    harness.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.advance(Duration::from_millis(40));

    let world = harness.world();
    assert!(
        world
            .query_filtered::<(), With<RepositionMarker>>()
            .iter(world)
            .next()
            .is_some(),
        "the strip is still animating"
    );

    // One exit frame. Exit cleanup stands in for `Update`, where it used to
    // run, because `Update`'s state-saving exit systems would write the real
    // user state file. The animation's frame writes follow in `PostUpdate`.
    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");
    world.run_schedule(PostUpdate);
    world.run_schedule(Last);

    let bounds = world
        .query::<&Display>()
        .single(world)
        .expect("one display")
        .bounds();
    for window in world.query::<&Window>().iter(world) {
        let frame = window.frame();
        let centered = bounds.min + (bounds.size() - frame.size()) / 2;
        assert_eq!(
            frame.min,
            centered,
            "window {} must stay centered on the display after exit, got {frame:?}",
            window.id()
        );
    }
}

/// AX move echoes can wake the event loop much faster than the display period.
/// Rounded per-frame feedback used to leave reposition markers stuck forever.
#[test]
fn test_focus_animation_finishes_with_one_millisecond_event_intervals() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(16.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness
        .app
        .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(1),
        ));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.app.update();
    assert!(
        harness
            .world()
            .query::<&RepositionMarker>()
            .iter(harness.world())
            .next()
            .is_some()
    );
    for _ in 0..1000 {
        harness.app.update();
    }
    let world = harness.world();
    assert_eq!(world.query::<&RepositionMarker>().iter(world).count(), 0);
    assert_focused!(world, 2);
}

/// A wakeup must update the clock in the same frame: alternating long and
/// short pump intervals must not feed the preceding interval to animation.
#[test]
fn test_clock_samples_the_current_event_pump_interval() {
    use bevy::app::First;
    use bevy::ecs::schedule::IntoScheduleConfigs;
    use bevy::ecs::system::{Local, ResMut};
    use bevy::time::{Real, Time, TimeUpdateStrategy};

    let mut harness = TestHarness::new().with_windows(1);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    let start = harness
        .world()
        .resource::<Time<Real>>()
        .last_update()
        .expect("clock initialized by warm-up");
    // Simulate the time observed when a blocking pump returns. Updating the
    // manual clock strategy in the pump phase avoids wall-clock sleeps.
    let intervals = [Duration::from_millis(200), Duration::from_millis(4)];
    harness.app.add_systems(
        First,
        (move |mut strategy: ResMut<TimeUpdateStrategy>, mut step: Local<usize>| {
            let elapsed: Duration = intervals[..=*step].iter().sum();
            *strategy = TimeUpdateStrategy::ManualInstant(start + elapsed);
            *step += 1;
        })
        .in_set(crate::ecs::FirstSet::Pump)
        .after(crate::ecs::systems::pump_events),
    );
    for interval in intervals {
        harness.app.update();
        let world = harness.world();
        assert_eq!(world.resource::<Time<Real>>().delta(), interval);
        assert_eq!(world.resource::<Time>().delta(), interval);
    }
}

#[test]
fn swipe_ignores_stale_entity_at_strip_end() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(true),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    let initial_x = {
        let world = harness.world();
        let (mut strip, position) = world
            .query_filtered::<(&mut LayoutStrip, &Position), With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        let x = position.0.x;
        strip.append(stale);
        x
    };

    let world = harness.world();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let position = world
        .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip");
    assert!(
        position.0.x < initial_x,
        "a stale entity at the strip end must not block horizontal scrolling (initial={initial_x}, got={})",
        position.0.x
    );
}

#[test]
fn swipe_uses_second_live_column_as_the_right_bound_with_stale_leading_or_second_entry() {
    use crate::ecs::LayoutPosition;

    for insert_index in [0usize, 1] {
        let config: Config = (
            MainOptions {
                swipe_gesture_fingers: Some(3),
                continuous_swipe: Some(true),
                auto_center: Some(false),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.advance(Duration::from_millis(40));

        let second_live = find_window_entity(1, harness.world());
        let second_live_x = harness
            .world()
            .get::<LayoutPosition>(second_live)
            .expect("second live window layout position")
            .0
            .x;

        let stale = harness.world().spawn_empty().id();
        harness.world().entity_mut(stale).despawn();
        {
            let world = harness.world();
            let mut strip = world
                .query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>()
                .single_mut(world)
                .expect("active strip");
            strip.insert_at(insert_index, stale);
        }

        // Negative delta under default Natural direction swipes the strip far
        // rightward, hitting the continuous_swipe right-snap clamp bound.
        let world = harness.world();
        world.write_message::<Event>(Event::TouchpadDown);
        world.write_message::<Event>(Event::Swipe {
            delta: -2.0,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.016),
        });
        harness.advance(Duration::from_millis(20));

        let world = harness.world();
        let (_, right) = world
            .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active scroll")
            .ends
            .expect("layout bounds");
        let expected = f64::from(TEST_DISPLAY_WIDTH - second_live_x);
        assert!(
            (right - expected).abs() < f64::EPSILON,
            "stale entity at index {insert_index} must leave the bound at the second live column"
        );
    }
}

#[test]
fn swipe_non_continuous_ignores_stale_entity_at_strip_end() {
    use crate::ecs::{Bounds, LayoutPosition};

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let last_live = find_window_entity(2, harness.world());
    let total_live_width = {
        let world = harness.world();
        let x = world
            .get::<LayoutPosition>(last_live)
            .expect("last live layout position")
            .0
            .x;
        let width = world
            .get::<Bounds>(last_live)
            .expect("last live bounds")
            .0
            .x;
        x + width
    };

    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    {
        let world = harness.world();
        let mut strip = world
            .query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        strip.append(stale);
    }

    let world = harness.world();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 2.0,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let (left, _) = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active scroll")
        .ends
        .expect("layout bounds");
    assert!(
        (left - f64::from(TEST_DISPLAY_WIDTH - total_live_width)).abs() < f64::EPSILON,
        "non-continuous swipe must use the last live column width past a trailing stale entry"
    );
}

#[test]
fn swipe_prefers_active_tab_over_narrower_parked_tab() {
    use crate::ecs::{Bounds, LayoutPosition};

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(4);
    harness.advance(Duration::from_millis(40));

    let parked_top = find_window_entity(2, harness.world());
    let active_tab = find_window_entity(3, harness.world());
    {
        let world = harness.world();
        let mut strip = world
            .query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        strip.stack(active_tab).expect("stack onto column 2");
        strip.toggle_tabbed_display(active_tab);
    }
    harness.advance(Duration::from_millis(40));

    let expected_total_width = {
        let world = harness.world();
        let x = world
            .get::<LayoutPosition>(active_tab)
            .expect("active tab layout position")
            .0
            .x;
        let width = world
            .get::<Bounds>(active_tab)
            .expect("active tab bounds")
            .0
            .x;
        x + width
    };
    assert!(
        expected_total_width > TEST_DISPLAY_WIDTH,
        "setup requires a scrollable strip"
    );

    // Start scrolling so `Scrolling` is present on the strip before the
    // parked-tab undershoot check runs in the next single frame.
    {
        let world = harness.world();
        world.write_message::<Event>(Event::TouchpadDown);
        world.write_message::<Event>(Event::Swipe {
            delta: 0.01,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.016),
        });
    }
    harness.advance(Duration::from_millis(20));

    // Simulate macOS undershooting a parked off-screen tab's width.
    // `UpdateSet::Input` computes the strip bounds before
    // `UpdateSet::Layout` reconciles sizes in this frame.
    {
        let world = harness.world();
        world
            .get_mut::<Bounds>(parked_top)
            .expect("parked tab bounds")
            .0
            .x = 100;
        world.write_message::<Event>(Event::Swipe {
            delta: 2.0,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.016),
        });
    }
    harness.app.update();

    let world = harness.world();
    let (left, _) = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active scroll")
        .ends
        .expect("layout bounds");
    assert!(
        (left - f64::from(TEST_DISPLAY_WIDTH - expected_total_width)).abs() < f64::EPSILON,
        "tabbed column scroll bounds must prefer the active tab over a narrower parked tab"
    );
}

#[test]
fn swipe_falls_back_past_stale_stack_top() {
    use crate::ecs::layout::{Column, StackItem};
    use crate::ecs::{Bounds, LayoutPosition};

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let last_live = find_window_entity(2, harness.world());
    let expected_total_width = {
        let world = harness.world();
        let x = world
            .get::<LayoutPosition>(last_live)
            .expect("last live layout position")
            .0
            .x;
        let width = world
            .get::<Bounds>(last_live)
            .expect("last live bounds")
            .0
            .x;
        x + width
    };

    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    {
        let world = harness.world();
        let mut strip = world
            .query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        let last_col = strip.get_column_mut(2).expect("third column");
        *last_col = Column::Stack(vec![StackItem::Single(stale), StackItem::Single(last_live)]);
    }

    let world = harness.world();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 2.0,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.016),
    });
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let (left, _) = world
        .query_filtered::<&crate::ecs::Scrolling, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active scroll")
        .ends
        .expect("layout bounds");
    assert!(
        (left - f64::from(TEST_DISPLAY_WIDTH - expected_total_width)).abs() < f64::EPSILON,
        "stack with a stale top entry must fall back to its surviving member for scroll bounds"
    );
}

#[test]
fn reshuffle_enforces_edge_invariant_with_stale_entity_at_strip_end() {
    use crate::ecs::{Bounds, LayoutPosition, ReshuffleAroundMarker};

    let config: Config = (
        MainOptions {
            auto_center: Some(false),
            animation_speed: Some(30.0),
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let middle = find_window_entity(1, harness.world());
    let last_live = find_window_entity(2, harness.world());
    let total_live_width = {
        let world = harness.world();
        let x = world
            .get::<LayoutPosition>(last_live)
            .expect("last live layout position")
            .0
            .x;
        let width = world
            .get::<Bounds>(last_live)
            .expect("last live bounds")
            .0
            .x;
        x + width
    };
    let expected_min_x = TEST_DISPLAY_WIDTH - total_live_width;

    // Append a stale trailing entity and pull the strip further left than the
    // right-edge invariant allows, leaving an empty gap on the right.
    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    {
        let world = harness.world();
        let (strip_entity, mut strip, mut position) = world
            .query_filtered::<(Entity, &mut LayoutStrip, &mut Position), With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        strip.append(stale);
        position.0.x = expected_min_x - 120;
        world.entity_mut(strip_entity).remove::<RepositionMarker>();
        // Middle window is already fully on screen at this offset, so only the
        // right-edge invariant pulls the strip back to `expected_min_x`.
        world.entity_mut(middle).insert(ReshuffleAroundMarker);
    }

    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    let strip_x = world
        .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip")
        .0
        .x;
    assert_eq!(
        strip_x, expected_min_x,
        "reshuffle must enforce the right-edge invariant past a trailing stale entry"
    );
}

#[test]
fn window_removal_clears_despawned_entity_from_all_strips() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(40));

    let target = find_window_entity(1, harness.world());
    let duplicate_strip = {
        let world = harness.world();
        let mut extra = LayoutStrip::new(99, 1);
        extra.append(target);
        world.spawn((extra, Position(Origin::ZERO))).id()
    };

    harness.world().entity_mut(target).despawn();

    let world = harness.world();
    let remaining: Vec<_> = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .filter(|(_, strip)| strip.contains(target))
        .map(|(entity, _)| entity)
        .collect();
    assert!(
        remaining.is_empty(),
        "despawning a window must remove it from every strip (duplicate_strip={duplicate_strip:?}, still present in {remaining:?})"
    );
}

/// Jumping to a column by position (first, last, or a number) focuses the
/// window that last had focus in that column, as niri does, not the top of
/// its stack.
#[test]
fn test_column_jumps_focus_the_stacks_last_focused_window() {
    let focus = |direction| Event::Command {
        command: Command::Window(Operation::Focus(direction)),
    };
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::Last),
        // Column 1 becomes the stack [1, 2], with window 2 focused.
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        focus(Direction::First),
        focus(Direction::Last),
        focus(Direction::First),
        focus(Direction::Nth(1)),
        focus(Direction::North),
        focus(Direction::First),
        focus(Direction::Last),
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            let stacked = [1, 2].map(|id| find_window_entity(id, world));
            let mut strips = world.query::<&LayoutStrip>();
            assert!(
                strips
                    .iter(world)
                    .any(|strip| stacked.iter().all(|e| strip.index_of(*e).ok() == Some(1))),
                "windows 1 and 2 share column 1"
            );
            assert_focused!(world, 2);
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 0))
        .on_iteration(4, |world, _state| assert_focused!(world, 2))
        .on_iteration(5, |world, _state| assert_focused!(world, 0))
        .on_iteration(6, |world, _state| assert_focused!(world, 2))
        .on_iteration(7, |world, _state| assert_focused!(world, 1))
        .on_iteration(8, |world, _state| assert_focused!(world, 0))
        .on_iteration(9, |world, _state| assert_focused!(world, 1))
        .run(commands);
}

/// `window center` sent while a workspace switch is still sliding the strip up
/// from its parked corner must only move the strip sideways. Taking the
/// focused window's mid-slide height for the strip's left every window on the
/// workspace stranded low on the screen once the animation ended.
#[test]
fn test_center_mid_switch_keeps_strip_height() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(true),
            animation_speed: Some(12.0),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(4);
    let settle = |h: &mut TestHarness, frames: usize| {
        for _ in 0..frames {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let send = |h: &mut TestHarness, operation: Operation| {
        h.app.world_mut().write_message::<Event>(Event::Command {
            command: Command::Window(operation),
        });
    };
    let heights = |h: &mut TestHarness| {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        let mut ys: Vec<(WinID, i32)> = q.iter(world).map(|w| (w.id(), w.frame().min.y)).collect();
        ys.sort_unstable();
        ys
    };

    settle(&mut h, 8);
    let top = heights(&mut h)[0].1;

    // Two windows go to workspace 2, which then sits parked.
    send(&mut h, Operation::VirtualMoveNumber(1, MoveFocus::Stay));
    settle(&mut h, 200);
    send(&mut h, Operation::VirtualMoveNumber(1, MoveFocus::Stay));
    settle(&mut h, 200);

    // Switch to it, and center a couple of frames into the slide.
    send(&mut h, Operation::VirtualNumber(1));
    settle(&mut h, 2);

    let shown: Vec<WinID> = {
        let world = h.app.world_mut();
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let entities: Vec<Entity> = strips
            .iter(world)
            .flat_map(LayoutStrip::all_windows)
            .collect();
        entities
            .into_iter()
            .filter_map(|e| world.get::<Window>(e).map(|w| w.id()))
            .collect()
    };
    assert_eq!(
        shown.len(),
        2,
        "test setup: workspace 2 shows the two moved windows"
    );
    for (id, y) in heights(&mut h) {
        if shown.contains(&id) {
            assert!(
                y > top,
                "test setup: window {id} must still be mid-slide before Center (y={y}, top={top})"
            );
        }
    }

    send(&mut h, Operation::Center);
    settle(&mut h, 300);

    for (id, y) in heights(&mut h) {
        if shown.contains(&id) {
            assert_eq!(
                y, top,
                "window {id} must end at the top of the display, not at {y}"
            );
        }
    }

    let focused_frame = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Window, With<FocusedMarker>>();
        q.single(world)
            .expect("focused window should exist after centering")
            .frame()
    };
    let expected_x = TEST_DISPLAY_WIDTH / 2 - focused_frame.width() / 2;
    assert_eq!(
        focused_frame.min.x, expected_x,
        "focused window must end horizontally centered (got x={}, expected {expected_x})",
        focused_frame.min.x
    );
}

/// `window snap` must only move the strip sideways. If a stacked window is
/// vertically displaced (e.g. nudged by macOS/the app), clamping its shorter
/// frame into the viewport keeps that displaced y and drags the whole strip
/// down unless `snap_strip_position` preserves the strip's target y.
#[test]
fn test_snap_keeps_strip_height_for_shorter_window() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(true),
            auto_center: Some(false),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    let settle = |h: &mut TestHarness, frames: usize| {
        for _ in 0..frames {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let send_op = |h: &mut TestHarness, op: Operation| {
        h.app.world_mut().write_message::<Event>(Event::Command {
            command: Command::Window(op),
        });
    };
    let window_frame = |h: &mut TestHarness, id: WinID| {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        q.iter(world)
            .find(|w| w.id() == id)
            .expect("window should exist")
            .frame()
    };

    settle(&mut h, 8);
    let top = window_frame(&mut h, 0).min.y;

    // Stack windows 0 and 1, then focus the top window (id 0).
    send_op(&mut h, Operation::Focus(Direction::East));
    settle(&mut h, 8);
    send_op(&mut h, Operation::Stack(true));
    settle(&mut h, 8);
    send_op(&mut h, Operation::Focus(Direction::North));
    settle(&mut h, 8);

    // Swipe partially left so the stacked column overhangs the left edge.
    let world = h.app.world_mut();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    settle(&mut h, 4);
    h.app.world_mut().write_message::<Event>(Event::TouchpadUp);
    settle(&mut h, 8);

    let clipped = window_frame(&mut h, 0);
    assert!(
        clipped.min.x < 0,
        "test setup: window 0 must overhang the left edge before Snap (x={})",
        clipped.min.x
    );

    // Simulate the OS/app nudging the shorter stacked window downward.
    h.mock_state
        .os_move_window(0, Origin::new(clipped.min.x, top + 100));
    settle(&mut h, 4);

    // Snap must pull the strip back horizontally without lowering its y.
    send_op(&mut h, Operation::Snap);
    settle(&mut h, 10);

    let strip_y = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("active strip").0.y
    };
    assert_eq!(
        strip_y, top,
        "strip must keep y={top} after Snap, not drop to {strip_y}"
    );
    assert_eq!(
        window_frame(&mut h, 0).min.x,
        0,
        "snapped window 0 must align with the left viewport edge"
    );
    assert_eq!(
        window_frame(&mut h, 2).min.y,
        top,
        "sibling column must remain aligned at top={top}"
    );
}

#[test]
fn a_trackpad_pull_stretches_past_the_edge_and_springs_back_on_lift() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;
    assert_eq!(x(&mut harness), 0);

    harness.world().write_message(Event::TouchpadDown);
    let mut positions = Vec::new();
    for _ in 0..8 {
        harness.world().write_message(Event::Swipe {
            delta: -0.025,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.02),
        });
        harness.advance(Duration::from_millis(20));
        positions.push(x(&mut harness));
    }
    assert!(
        positions[0] > 0 && positions[7] > positions[0],
        "{positions:?}"
    );
    assert!(
        positions[7] - positions[6] < positions[1] - positions[0],
        "{positions:?}"
    );

    harness.advance(Duration::from_millis(150));
    assert_eq!(x(&mut harness), positions[7]);

    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_secs(1));
    assert_eq!(x(&mut harness), 0);
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none()
    );
}

#[test]
fn a_fast_single_frame_flick_into_the_edge_is_capped_and_springs_back() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;
    assert_eq!(x(&mut harness), 0);

    // Swipe + TouchpadUp in the same frame creates a high-speed release on
    // frame 1; bounds must already be populated so MAX_SPEED_PAST_END caps it.
    harness.world().write_message(Event::Swipe {
        delta: -0.05,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.004),
    });
    harness.world().write_message(Event::TouchpadUp);

    let mut peak = 0;
    for _ in 0..50 {
        harness.advance(Duration::from_millis(20));
        peak = peak.max(x(&mut harness));
    }
    assert!(
        peak > 0 && peak < 160,
        "single-frame edge flick should bounce moderately under MAX_SPEED_PAST_END, peaked at {peak}px"
    );
    assert_eq!(x(&mut harness), 0);
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none()
    );
}

#[test]
fn auto_center_snap_force_never_stretches_past_non_continuous_bounds() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    // 2 × 400px on 1024px gives scroll bounds [0, 224], while window 0's
    // centered target (+312) lies outside the right bound (224).
    let right_bound = TEST_DISPLAY_WIDTH - 2 * TEST_WINDOW_WIDTH;
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;

    // Move inside [0, 224] closer to window 0's center (+312) than window 1's (-88),
    // so apply_snap_force pulls toward +312 while inside the scroll bounds.
    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: 0.08,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.1),
    });
    harness.advance(Duration::from_millis(20));
    assert!(
        (120..=right_bound).contains(&x(&mut harness)),
        "strip should start inside bounds on window 0's side of the midpoint, got {}",
        x(&mut harness)
    );
    harness.world().write_message(Event::Swipe {
        delta: -0.002,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.05),
    });
    harness.world().write_message(Event::TouchpadUp);

    let mut max_x = i32::MIN;
    for _ in 0..40 {
        harness.advance(Duration::from_millis(20));
        max_x = max_x.max(x(&mut harness));
    }
    assert!(
        max_x <= right_bound,
        "auto_center snap force must not rubber-band past right_bound={right_bound}, reached {max_x}"
    );
}

#[test]
fn stretched_swipe_recovers_on_timeout_and_programmatic_reposition() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;

    // 1. Lost TouchpadUp recovers once STRETCHED_GESTURE_TIMEOUT (2s) elapses.
    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: -0.05,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    harness.advance(Duration::from_millis(20));
    assert!(x(&mut harness) > 0, "strip should be stretched");

    harness.advance(Duration::from_millis(2100));
    assert_eq!(x(&mut harness), 0, "timeout must restore the resting bound");
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none()
    );

    // 2. A programmatic strip command (Snap) stops an active stretch immediately.
    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: -0.05,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    harness.advance(Duration::from_millis(20));
    assert!(x(&mut harness) > 0, "strip should be stretched again");

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Snap),
    });
    harness.advance(Duration::from_millis(400));
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none(),
        "programmatic RepositionMarker must cancel active Scrolling"
    );
    assert_eq!(x(&mut harness), 0);
}

#[test]
fn duplicate_touchpad_up_after_release_does_not_zero_spring_velocity() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());

    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: -0.05,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message(Event::TouchpadUp);

    // Advance past FINGER_LIFT_THRESHOLD (100ms) while still springing back.
    harness.advance(Duration::from_millis(120));
    let vel_before = harness
        .world()
        .get::<crate::ecs::Scrolling>(strip)
        .expect("strip still springing back")
        .velocity;
    assert!(vel_before.abs() > 0.01, "expected nonzero spring velocity");

    // A duplicate trailing TouchpadUp must not zero the active spring velocity.
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));
    let vel_after = harness
        .world()
        .get::<crate::ecs::Scrolling>(strip)
        .expect("strip still springing back")
        .velocity;
    assert!(
        vel_after.abs() > 0.01,
        "duplicate TouchpadUp must not kill spring velocity (before={vel_before}, after={vel_after})"
    );
}

#[test]
fn gesture_rubber_band_false_clamps_hard_at_strip_edges_and_stops_inertia() {
    let config = Config::try_from(
        "[options]\nauto_center = false\n[swipe]\ncontinuous = false\n[swipe.gesture]\nfingers_count = 3\nrubber_band = false\n",
    )
    .expect("valid rubber_band=false config");
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;
    let right_edge = TEST_DISPLAY_WIDTH - 3 * TEST_WINDOW_WIDTH;
    assert_eq!(x(&mut harness), 0);

    // Dragging past the left edge (x > 0) stays clamped at 0.
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..5 {
        harness.world().write_message(Event::Swipe {
            delta: -0.05,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.02),
        });
        harness.advance(Duration::from_millis(20));
        assert_eq!(
            x(&mut harness),
            0,
            "rubber_band = false must never stretch past the left edge"
        );
    }
    harness.world().write_message(Event::TouchpadUp);

    // Hitting the hard edge on release clears velocity and finishes Scrolling promptly.
    harness.advance(Duration::from_millis(160));
    assert_eq!(x(&mut harness), 0);
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none(),
        "inertia hitting a clamped edge with rubber_band = false must settle immediately"
    );

    // Flicking fast toward the right edge stops hard at right_edge without overshooting.
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..8 {
        harness.world().write_message(Event::Swipe {
            delta: 0.08,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.01),
        });
        harness.advance(Duration::from_millis(20));
        assert!(
            x(&mut harness) >= right_edge,
            "rubber_band = false must never stretch past right_edge ({right_edge}), got {}",
            x(&mut harness)
        );
    }
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_millis(160));
    assert_eq!(x(&mut harness), right_edge);
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none(),
        "Scrolling must clear once clamped at the right edge"
    );
}

#[test]
fn stretched_swipe_interrupted_by_workspace_switch_restores_bound_on_return() {
    let config = Config::try_from(
        "default_workspaces = 2\n[options]\nswipe_gesture_fingers = 3\ncontinuous_swipe = false\nauto_center = false\n",
    )
    .expect("valid config");
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(100));
    let strip = active_strip_entity(harness.world());
    let x = |harness: &mut TestHarness| harness.world().get::<Position>(strip).expect("strip").x;

    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: -0.05,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: Some(0.02),
    });
    harness.advance(Duration::from_millis(20));
    assert!(x(&mut harness) > 0, "strip should be stretched");

    // Switch away to workspace 2 while still stretched, then switch back.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualNumber(1)),
    });
    harness.advance(Duration::from_millis(200));
    assert!(
        harness
            .world()
            .get::<crate::ecs::Scrolling>(strip)
            .is_none()
    );

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualNumber(0)),
    });
    harness.advance(Duration::from_millis(300));
    assert_eq!(
        x(&mut harness),
        0,
        "returning to the workspace must restore the resting bound, not the stretched offset"
    );
}

#[test]
fn modifier_scroll_and_swipe_move_strip_in_the_same_direction() {
    use crate::config::swipe::SwipeGestureDirection;

    for direction in [
        SwipeGestureDirection::Natural,
        SwipeGestureDirection::Reversed,
    ] {
        let make_harness = || {
            let config: Config = (
                MainOptions {
                    swipe_gesture_fingers: Some(3),
                    swipe_gesture_direction: Some(direction),
                    continuous_swipe: Some(true),
                    auto_center: Some(false),
                    ..Default::default()
                },
                vec![],
            )
                .into();
            let mut harness = TestHarness::new().with_config(config).with_windows(3);
            harness.advance(Duration::from_millis(100));
            harness
        };

        let mut swipe_harness = make_harness();
        let swipe_strip = active_strip_entity(swipe_harness.world());
        let swipe_start = swipe_harness
            .world()
            .get::<Position>(swipe_strip)
            .expect("strip")
            .x;
        swipe_harness.world().write_message(Event::TouchpadDown);
        swipe_harness.world().write_message(Event::Swipe {
            delta: 0.05,
            fingers: 3,
            distance_cm: 0.0,
            elapsed_secs: Some(0.02),
        });
        swipe_harness.advance(Duration::from_millis(20));
        let swipe_dx = swipe_harness
            .world()
            .get::<Position>(swipe_strip)
            .expect("strip")
            .x
            - swipe_start;

        let mut scroll_harness = make_harness();
        let scroll_strip = active_strip_entity(scroll_harness.world());
        let scroll_start = scroll_harness
            .world()
            .get::<Position>(scroll_strip)
            .expect("strip")
            .x;
        scroll_harness
            .world()
            .write_message(Event::Scroll { delta: 5.0 });
        scroll_harness.advance(Duration::from_millis(20));
        let scroll_dx = scroll_harness
            .world()
            .get::<Position>(scroll_strip)
            .expect("strip")
            .x
            - scroll_start;

        assert_ne!(swipe_dx, 0, "swipe should move strip ({direction:?})");
        assert_ne!(scroll_dx, 0, "scroll should move strip ({direction:?})");
        assert_eq!(
            swipe_dx.signum(),
            scroll_dx.signum(),
            "direction={direction:?}: swipe moved by {swipe_dx}px while scroll moved by {scroll_dx}px"
        );
    }
}

#[test]
fn virtual_move_follow_returns_full_width_neighbour_into_view() {
    let config: Config = (
        MainOptions {
            auto_center: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::FullWidth),
        }, // 1: A (window 0) becomes full width
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 2: focus B (window 1), scrolling A off the left edge
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        }, // 3: move B to virtual workspace 1 and follow
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        }, // 4: return to virtual workspace 0
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 1);
            assert!(
                window_x(world, 0) < 0,
                "setup: focusing B should scroll full-width A off the left edge, got {}",
                window_x(world, 0)
            );
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
            assert_eq!(
                window_x(world, 0),
                0,
                "returning after moving B away must bring full-width A back into view"
            );
        })
        .run(commands);
}

#[test]
fn virtual_move_follow_centers_narrow_neighbour_and_clamps_right_edge_void() {
    // 1. auto_center = true: returning to a narrow remaining neighbour centers it,
    // matching MoveFocus::Stay and window close.
    let centered_config: Config = (
        MainOptions {
            auto_center: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let centered_commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 1: center window 1 (400px -> x=312, pushing window 0 to x=-88)
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        }, // 2: move window 1 to VW 1
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        }, // 3: return to VW 0
    ];
    TestHarness::new()
        .with_config(centered_config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 1);
            assert!(window_x(world, 0) < 0);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 0);
            assert_eq!(
                window_x(world, 0),
                (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2,
                "auto_center = true must center the remaining neighbour on return"
            );
        })
        .run(centered_commands);

    // 2. auto_center = false, continuous_swipe = false: moving the rightmost
    // column away must slide the remaining columns back to eliminate dead space
    // past the right edge.
    let edge_config = Config::try_from(
        r#"
[options]
auto_center = false
continuous_swipe = false

[windows.all]
title = ".*"
width = 0.5
"#,
    )
    .expect("config parses");
    let edge_commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1: focus window 2 (strip at -512, window 0 off-screen left)
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        }, // 2: move window 2 to VW 1
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        }, // 3: return to VW 0
    ];
    TestHarness::new()
        .with_config(edge_config)
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 2);
            let mut strips = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
            let strip_x = strips.single(world).expect("active strip").0.x;
            assert_eq!(strip_x, -(TEST_DISPLAY_WIDTH / 2));
            assert!(window_x(world, 0) < 0);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 1);
            assert_eq!(
                window_x(world, 0),
                0,
                "remaining windows must fill the viewport with no right-edge gap"
            );
            assert_eq!(window_x(world, 1), TEST_DISPLAY_WIDTH / 2);
        })
        .run(edge_commands);
}

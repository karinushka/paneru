//! [`WidthRatio`] is the width a window was given, not the one it shows.

use std::time::Duration;

use bevy::math::{IRect, IVec2};
use bevy::prelude::*;

use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::{Config, InitialWindowWidth, MainOptions, WindowParams};
use crate::ecs::{Bounds, ResizeMarker, SpawnCommandsExt, SpawnWindowTrigger, WidthRatio};
use crate::events::Event;
use crate::platform::WinID;
use crate::tests::harness::{TestHarness, find_window_entity, width_share};
use crate::tests::*;

const SETTLE: Duration = Duration::from_secs(1);

fn harness(windows: i32) -> TestHarness {
    let mut h = TestHarness::new().with_windows(windows);
    h.advance(SETTLE);
    h
}

/// A second display, there from the start as displays are read at launch.
fn harness_beside(width: i32, windows: i32) -> TestHarness {
    let bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, width, 0);
    let mut h = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
        .with_windows(windows);
    h.advance(SETTLE);
    h
}

fn run(h: &mut TestHarness, focused: WinID, operation: Operation) {
    h.mock_state.focus_window(focused);
    h.advance(SETTLE);
    h.world().write_message(Event::Command {
        command: Command::Window(operation),
    });
    h.advance(SETTLE * 3);
}

fn width(h: &TestHarness, id: WinID) -> i32 {
    h.mock_state.create_window(id).frame().width()
}

/// The app resizes its window itself.
fn app_resizes(h: &mut TestHarness, id: WinID, width: i32) {
    h.mock_state.update_window(id, |window| {
        window.frame.max.x = window.frame.min.x + width;
    });
    h.world()
        .write_message(Event::WindowResized { window_id: id });
    h.advance(SETTLE);
}

/// An app's least width on a narrow display isn't scaled up on the way back.
#[test]
fn a_least_width_on_a_narrow_display_is_not_kept() {
    let mut h = harness_beside(640, 3);
    let before = width(&h, 1);
    let least = before - 20;
    h.mock_state
        .update_window(1, |window| window.min_width = least);

    run(&mut h, 1, Operation::ToNextDisplay(MoveFocus::Follow));
    assert_eq!(width(&h, 1), least);
    run(&mut h, 1, Operation::ToNextDisplay(MoveFocus::Follow));
    assert_eq!(width(&h, 1), before);
}

/// Leaving full width returns to the share, not to the width the app showed.
#[test]
fn full_width_returns_to_the_share() {
    let mut h = harness(2);
    run(&mut h, 1, Operation::SetWidth(0.3));
    app_resizes(&mut h, 1, TEST_DISPLAY_WIDTH / 2);
    run(&mut h, 1, Operation::FullWidth);
    assert_eq!(width_share(1, h.world()), 1.0);
    run(&mut h, 1, Operation::FullWidth);
    assert_eq!(width_share(1, h.world()), 0.3);
    assert_eq!(
        width(&h, 1),
        crate::util::round_px(0.3 * f64::from(TEST_DISPLAY_WIDTH))
    );
}

#[test]
fn a_resolution_change_keeps_the_share() {
    let mut h = harness(3);
    run(&mut h, 1, Operation::SetWidth(0.5));
    let narrower = TEST_DISPLAY_WIDTH * 3 / 4;
    h.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, narrower, TEST_DISPLAY_HEIGHT),
    );
    h.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    h.advance(SETTLE * 3);
    assert_eq!(width(&h, 1), narrower / 2);
}

/// A rule's width is of the display the window opens on, not the active one.
#[test]
fn a_rule_is_of_the_windows_own_display() {
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut h = harness_beside(EXT_DISPLAY_WIDTH, 1);
    h.world().insert_resource(config);
    let origin = IVec2::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let window = h.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + IVec2::new(400, TEST_WINDOW_HEIGHT)),
    );
    h.world().trigger(SpawnWindowTrigger(vec![window]));
    h.advance(SETTLE * 2);
    assert_eq!(width(&h, 100), EXT_DISPLAY_WIDTH / 2);
    assert_eq!(width_share(100, h.world()), 0.5);
}

/// A tabbed stack crosses displays as one unit and one width.
#[test]
fn a_tabbed_stack_sent_to_the_next_display_has_one_share() {
    let mut h = harness_beside(EXT_DISPLAY_WIDTH, 3);
    run(&mut h, 0, Operation::Focus(Direction::East));
    run(&mut h, 1, Operation::Stack(true));
    run(&mut h, 1, Operation::ToggleTabbedDisplay);
    let world = h.world();
    let entity = find_window_entity(1, world);
    world.entity_mut(entity).insert(WidthRatio(0.7));
    run(&mut h, 0, Operation::ToNextDisplay(MoveFocus::Follow));
    assert_eq!(width_share(0, h.world()), width_share(1, h.world()));
}

/// Tiling a floating window keeps the width it was resized to.
#[test]
fn a_floating_windows_width_becomes_its_share() {
    let mut h = harness(2);
    run(&mut h, 1, Operation::Manage);
    let wider = TEST_DISPLAY_WIDTH * 3 / 4;
    app_resizes(&mut h, 1, wider);
    run(&mut h, 1, Operation::Manage);
    assert_eq!(width(&h, 1), wider);
    assert_eq!(width_share(1, h.world()), 0.75);
}

/// Balancing during a resize goes by the width it is heading for.
#[test]
fn balance_uses_the_width_a_resize_is_heading_for() {
    let mut h = harness(3);
    h.mock_state.focus_window(1);
    h.advance(SETTLE);
    let world = h.world();
    let entity = find_window_entity(1, world);
    let size = world.get::<Bounds>(entity).expect("bounds").0;
    let target = TEST_DISPLAY_WIDTH / 2;
    world
        .entity_mut(entity)
        .insert(ResizeMarker(size.with_x(target)));
    world.write_message(Event::Command {
        command: Command::Window(Operation::Balance),
    });
    h.advance(SETTLE);
    for id in [0, 1, 2] {
        assert_eq!(width(&h, id), target);
        assert_eq!(width_share(id, h.world()), 0.5);
    }
}

#[test]
fn a_share_that_is_not_a_positive_number_is_ignored() {
    let mut world = World::new();
    let entity = world.spawn(WidthRatio(0.4)).id();
    for share in [f64::NAN, f64::INFINITY, 0.0, -0.5] {
        world.commands().set_width_share(entity, share);
        world.flush();
        assert_eq!(world.get::<WidthRatio>(entity).map(|w| w.0), Some(0.4));
    }
}

#[test]
fn minimizing_and_hiding_keep_the_width_share() {
    let mut h = harness(2);
    h.mock_state
        .update_window(1, |window| window.min_width = 450);
    run(&mut h, 1, Operation::SetWidth(0.3));
    assert_eq!(width(&h, 1), 450);
    assert_eq!(width_share(1, h.world()), 0.3);

    h.world()
        .write_message(Event::WindowMinimized { window_id: 1 });
    h.advance(SETTLE);
    h.world()
        .write_message(Event::WindowDeminimized { window_id: 1 });
    h.advance(SETTLE);
    assert_eq!(width_share(1, h.world()), 0.3);

    h.world().write_message(Event::ApplicationHidden {
        pid: TEST_PROCESS_ID,
    });
    h.advance(SETTLE);
    h.world().write_message(Event::ApplicationVisible {
        pid: TEST_PROCESS_ID,
    });
    h.advance(SETTLE);
    assert_eq!(width_share(1, h.world()), 0.3);
}

#[test]
fn a_share_over_one_survives_crossing_displays() {
    let mut h = harness_beside(640, 2);
    let entity = find_window_entity(1, h.world());
    h.world().commands().set_width_share(entity, 1.2);
    h.world().flush();

    run(&mut h, 1, Operation::ToNextDisplay(MoveFocus::Follow));
    assert_eq!(width(&h, 1), 640);
    assert_eq!(width_share(1, h.world()), 1.2);
}

#[test]
fn stacking_and_consuming_give_the_joined_window_the_columns_share() {
    use crate::types::windowset::LayoutOp;

    let mut h = harness(3);
    run(&mut h, 0, Operation::SetWidth(0.6));
    run(&mut h, 1, Operation::SetWidth(0.3));
    run(&mut h, 2, Operation::SetWidth(0.25));

    run(&mut h, 1, Operation::Stack(true));
    assert_eq!(width_share(1, h.world()), 0.6);

    run(&mut h, 0, Operation::Consume);
    assert_eq!(width_share(2, h.world()), 0.6);

    run(&mut h, 2, Operation::Stack(false));
    run(&mut h, 2, Operation::SetWidth(0.25));
    assert_eq!(width_share(2, h.world()), 0.25);

    h.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: 2,
            onto: 0,
            tabs: false,
        }]),
    });
    h.advance(SETTLE * 2);
    assert_eq!(width_share(2, h.world()), 0.6);
}

//! Window pinning (spike). The mock harness has no `PinMirrorManager`, so
//! these cover the ECS side only: the toggle and the mirror lifecycle events.

use bevy::prelude::*;

use crate::commands::{Command, Operation};
use std::time::Duration;

use crate::ecs::pin::{PinOrderedOut, Pinned};
use crate::ecs::{FocusedMarker, Unmanaged};
use crate::events::Event;
use crate::manager::Window;

use super::*;

fn pin_command() -> Event {
    Event::Command {
        command: Command::Window(Operation::Pin),
    }
}

fn focused_id(world: &mut World) -> i32 {
    let mut query = world.query_filtered::<&Window, With<FocusedMarker>>();
    query.single(world).expect("one focused window").id()
}

fn is_pinned(world: &mut World, window_id: i32) -> bool {
    let entity = find_window_entity(window_id, world);
    world.get::<Pinned>(entity).is_some()
}

fn is_floating(world: &mut World, window_id: i32) -> bool {
    let entity = find_window_entity(window_id, world);
    matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating))
}

/// `Operation::Pin` pins the focused window, floating it if it was tiled, and
/// a second `Pin` unpins it while leaving it floating.
#[test]
fn test_pin_toggles_and_floats_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0: warm-up
        pin_command(),                      // 1: pin
        pin_command(),                      // 2: unpin
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let id = focused_id(world);
            assert!(is_pinned(world, id), "focused window should be pinned");
            assert!(is_floating(world, id), "pinning a tiled window floats it");
        })
        .on_iteration(2, |world, _state| {
            let id = focused_id(world);
            assert!(!is_pinned(world, id), "second pin should unpin");
            assert!(
                is_floating(world, id),
                "unpinning leaves the window floating"
            );
        })
        .run(commands);
}

/// A stopped mirror (window closed, permission revoked) drops the pin instead
/// of leaving a pin with no mirror behind.
#[test]
fn test_pin_mirror_stopped_unpins() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0: warm-up
        pin_command(),                      // 1: pin the focused window
        Event::PinMirrorStopped { window_id: 0 },
        Event::PinMirrorStopped { window_id: 1 }, // 3: whichever was pinned is unpinned
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let id = focused_id(world);
            assert!(is_pinned(world, id), "precondition: focused window pinned");
        })
        .on_iteration(3, |world, _state| {
            assert!(!is_pinned(world, 0));
            assert!(!is_pinned(world, 1));
        })
        .run(commands);
}

/// Clicking a pinned window's mirror focuses the real window.
#[test]
fn test_pin_mirror_click_focuses_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },       // 0: warm-up
        Event::PinMirrorClicked { window_id: 1 }, // 1
        Event::PinMirrorClicked { window_id: 0 }, // 2
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_eq!(focused_id(world), 1);
        })
        .on_iteration(2, |world, _state| {
            assert_eq!(focused_id(world), 0);
        })
        .run(commands);
}

fn manage_command() -> Event {
    Event::Command {
        command: Command::Window(Operation::Manage),
    }
}

fn pin_floating_config(enabled: bool) -> crate::config::Config {
    (
        crate::config::MainOptions {
            pin_floating: Some(enabled),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// With `pin_floating`, floating a window pins it, re-tiling unpins it, and a
/// manual `window_pin` still unpins one (and it stays unpinned).
#[test]
fn test_pin_floating_option_pins_floated_windows() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0: warm-up
        manage_command(),                   // 1: float -> auto-pinned
        pin_command(),                      // 2: manual unpin
        manage_command(),                   // 3: re-tile
        manage_command(),                   // 4: float again -> auto-pinned
    ];

    TestHarness::new()
        .with_windows(2)
        .with_config(pin_floating_config(true))
        .on_iteration(0, |world, _state| {
            let id = focused_id(world);
            assert!(!is_pinned(world, id), "tiled windows are not auto-pinned");
        })
        .on_iteration(1, |world, _state| {
            let id = focused_id(world);
            assert!(is_floating(world, id));
            assert!(
                is_pinned(world, id),
                "floating window should be auto-pinned"
            );
        })
        .on_iteration(2, |world, _state| {
            let id = focused_id(world);
            assert!(!is_pinned(world, id), "manual pin toggle unpins");
        })
        .on_iteration(3, |world, _state| {
            let id = focused_id(world);
            assert!(!is_floating(world, id));
            assert!(!is_pinned(world, id));
        })
        .on_iteration(4, |world, _state| {
            let id = focused_id(world);
            assert!(
                is_pinned(world, id),
                "re-floating re-pins after opt-out reset"
            );
        })
        .run(commands);
}

/// `pin_floating` leaves windows that float only because their size is fixed
/// (dialogs, alerts) unpinned.
#[test]
fn test_pin_floating_skips_fixed_size_windows() {
    let frame = IRect::new(100, 100, 500, 400);
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0: spawn the dialog
        Event::Command {
            command: Command::PrintState,
        }, // 1: settled
    ];

    TestHarness::new()
        .with_windows(1)
        .with_focused_window(0)
        .with_config(pin_floating_config(true))
        .on_iteration(0, move |world, state| {
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.update_window(1, |window| window.fixed_size = true);
            world.trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert!(is_floating(world, 1), "a fixed-size window floats");
            assert!(!is_pinned(world, 1), "but is not auto-pinned");
        })
        .run(commands);
}

/// Default off: floating a window does not pin it.
#[test]
fn test_pin_floating_option_defaults_off() {
    let commands = vec![Event::MenuOpened { window_id: 0 }, manage_command()];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let id = focused_id(world);
            assert!(is_floating(world, id));
            assert!(!is_pinned(world, id));
        })
        .run(commands);
}

/// `manage` on a manually pinned window re-tiles it and drops the pin.
#[test]
fn test_retiling_a_pinned_window_unpins_it() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        pin_command(),                      // 1: pin (floats it)
        manage_command(),                   // 2: re-tile
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let id = focused_id(world);
            assert!(is_pinned(world, id));
        })
        .on_iteration(2, |world, _state| {
            let id = focused_id(world);
            assert!(!is_floating(world, id));
            assert!(!is_pinned(world, id), "re-tiled window should be unpinned");
        })
        .run(commands);
}

fn is_ordered_out(world: &mut World, window_id: i32) -> bool {
    let entity = find_window_entity(window_id, world);
    world.get::<PinOrderedOut>(entity).is_some()
}

/// An app that hides a pinned window instead of closing it (no destroy
/// event) gets the window marked ordered out, which takes its mirror down.
/// The pin survives, the mark clears when the window is shown again, and it
/// goes away with the pin.
#[test]
fn test_ordered_out_pinned_window_is_marked_until_it_returns() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    harness
        .app
        .world_mut()
        .write_message::<Event>(pin_command());
    harness.advance(Duration::from_millis(100));
    let id = focused_id(harness.app.world_mut());
    assert!(is_pinned(harness.app.world_mut(), id));

    // Past the 1-second check with the window still on its Space.
    harness.advance(Duration::from_millis(1100));
    assert!(!is_ordered_out(harness.app.world_mut(), id));

    harness.mock_state.os_order_out_window(id, true);
    harness.advance(Duration::from_millis(1100));
    assert!(is_ordered_out(harness.app.world_mut(), id));
    assert!(is_pinned(harness.app.world_mut(), id), "the pin is kept");

    harness.mock_state.os_order_out_window(id, false);
    harness.advance(Duration::from_millis(1100));
    assert!(!is_ordered_out(harness.app.world_mut(), id));

    // Unpinning an ordered-out window drops the mark with the pin.
    harness.mock_state.os_order_out_window(id, true);
    harness.advance(Duration::from_millis(1100));
    assert!(is_ordered_out(harness.app.world_mut(), id));
    harness
        .app
        .world_mut()
        .write_message::<Event>(pin_command());
    harness.advance(Duration::from_millis(100));
    assert!(!is_pinned(harness.app.world_mut(), id));
    assert!(!is_ordered_out(harness.app.world_mut(), id));
}

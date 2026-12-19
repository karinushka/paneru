//! What the engine does while an app has yet to apply a move. The test decides
//! when each held move lands, so nothing here depends on threads or timing.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::prelude::{Entity, IRect, With, World};

use super::*;
use crate::commands::{Command, Direction, Operation};
use crate::config::{Config, MainOptions};
use crate::ecs::{
    Bounds, PendingPositionWrite, Position, ResizeMarker, Scrolling, VerifyWindowPosition,
};
use crate::manager::position_writer::{PositionWrite, PositionWriterApi};
use crate::manager::{Origin, PositionWriter, Size};
use crate::platform::{Pid, WinID};
use crate::types::wire::Response;

/// Holds the moves of chosen windows until the test lands them, keeping only
/// the newest of each. Writes the moves of every other window at once.
#[derive(Clone, Default)]
struct HeldWriter(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    holding: HashSet<WinID>,
    writes: Vec<(WinID, PositionWrite)>,
}

impl HeldWriter {
    fn install(harness: &mut TestHarness) -> Self {
        let writer = Self::default();
        harness
            .world()
            .insert_resource(PositionWriter(Box::new(writer.clone())));
        writer
    }

    fn hold(&self, window_id: WinID) {
        self.0.lock().unwrap().holding.insert(window_id);
    }

    /// Lands the held moves and holds no more.
    fn release(&self) {
        self.0.lock().unwrap().holding.clear();
        self.land();
    }

    /// Lands the held moves.
    fn land(&self) {
        let writes = std::mem::take(&mut self.0.lock().unwrap().writes);
        for (_, write) in writes {
            write.run();
        }
    }
}

impl PositionWriterApi for HeldWriter {
    fn queue(&self, _: Pid, window_id: WinID, write: PositionWrite) {
        let mut held = self.0.lock().unwrap();
        if held.holding.contains(&window_id) {
            held.writes.retain(|(id, _)| *id != window_id);
            held.writes.push((window_id, write));
        } else {
            drop(held);
            write.run();
        }
    }

    fn is_pending(&self, _: Pid, window_id: WinID) -> bool {
        let held = self.0.lock().unwrap();
        held.writes.iter().any(|(id, _)| *id == window_id)
    }

    fn close(&self, _: Duration) {
        self.0.lock().unwrap().writes.clear();
    }
}

const FRAME: Duration = Duration::from_millis(20);

fn animated() -> Config {
    let options = MainOptions {
        preset_column_widths: vec![0.25, 0.5, 0.75],
        animation_speed: Some(8.0),
        ..Default::default()
    };
    (options, vec![]).into()
}

/// Three tiled windows at rest, with the first one focused.
fn tiled() -> TestHarness {
    let mut harness = TestHarness::new().with_config(animated()).with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    harness.advance(Duration::from_secs(1));
    harness
}

fn window_command(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

fn center() -> Event {
    window_command(Operation::Center)
}

fn real_frame(harness: &TestHarness, window_id: WinID) -> IRect {
    harness.mock_state.create_window(window_id).frame()
}

fn position(harness: &mut TestHarness, window_id: WinID) -> Origin {
    let world = harness.world();
    let entity = find_window_entity(window_id, world);
    world.get::<Position>(entity).unwrap().0
}

fn is_pending(harness: &mut TestHarness, window_id: WinID) -> bool {
    let world = harness.world();
    let entity = find_window_entity(window_id, world);
    world.entity(entity).contains::<PendingPositionWrite>()
}

#[test]
fn a_held_window_does_not_hold_up_the_others() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    let before = real_frame(&harness, 1);
    writer.hold(1);

    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));

    assert_eq!(real_frame(&harness, 0).min.x, 312);
    let parked = position(&mut harness, 2);
    assert_eq!(real_frame(&harness, 2).min, parked);
    assert_eq!(real_frame(&harness, 1), before);
    assert!(is_pending(&mut harness, 1));
    assert!(!is_pending(&mut harness, 0));

    harness.mock_state.take_reposition_calls(1);
    writer.release();
    harness.advance(FRAME);

    assert_eq!(real_frame(&harness, 1).min.x, 312 + 400);
    assert_eq!(
        harness.mock_state.take_reposition_calls(1),
        1,
        "only the newest position is written"
    );
    assert!(!is_pending(&mut harness, 1));
}

#[test]
fn a_resize_waits_for_a_pending_move_of_the_same_window() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(0);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));
    assert!(is_pending(&mut harness, 0));
    harness.mock_state.take_geometry_ops();

    harness
        .world()
        .write_message(window_command(Operation::SetWidth(0.75)));
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .mock_state
            .take_geometry_ops()
            .iter()
            .all(|(id, ..)| *id != 0),
        "the window was written to while its move was pending"
    );

    writer.release();
    harness.advance(Duration::from_secs(2));

    let frame = real_frame(&harness, 0);
    assert_eq!(frame.width(), 768);
    assert_eq!(frame.min, position(&mut harness, 0));
    assert!(!is_pending(&mut harness, 0));
}

/// A resize animation changes the position and the size on every frame. Its
/// size must land along the way even when every move takes a frame.
#[test]
fn a_resizing_window_keeps_resizing_when_moves_are_slow() {
    let mut harness = tiled();
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));
    let writer = HeldWriter::install(&mut harness);
    writer.hold(0);

    harness
        .world()
        .write_message(window_command(Operation::SetWidth(0.75)));
    let mut widths = Vec::new();
    for _ in 0..100 {
        harness.advance(FRAME);
        writer.land();
        widths.push(real_frame(&harness, 0).width());
    }

    assert!(
        widths[..20].iter().any(|width| (401..768).contains(width)),
        "the size never moved during the animation: {widths:?}"
    );
    assert_eq!(widths.last(), Some(&768));
    assert_eq!(real_frame(&harness, 0).min, position(&mut harness, 0));
}

#[test]
fn a_move_reported_while_pending_is_read_after_it_lands() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(1);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));
    let target = position(&mut harness, 1);

    // An echo of an older move: the window is not there to stay.
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 1 });
    harness.advance(FRAME * 3);
    assert_eq!(position(&mut harness, 1), target);

    // The app settles a little off the position it was given.
    writer.release();
    let settled = target + Origin::new(7, 0);
    harness.mock_state.update_window(1, |window| {
        window.frame = IRect::from_corners(settled, settled + window.frame.size());
    });
    harness.advance(FRAME * 2);
    assert_eq!(position(&mut harness, 1), settled);
}

/// A scroll that coasts moves every window on every frame. Reading each echo
/// would wait for a slow app in between its writes.
#[test]
fn a_coasting_strip_is_not_read_until_it_rests() {
    use bevy::ecs::system::RunSystemOnce;

    let mut harness = tiled();
    let before = position(&mut harness, 1);
    let moved = before + Origin::new(5, 0);
    harness.mock_state.update_window(1, |window| {
        window.frame = IRect::from_corners(moved, moved + window.frame.size());
    });

    let world = harness.world();
    let strip = world
        .query_filtered::<Entity, With<crate::ecs::layout::LayoutStrip>>()
        .iter(world)
        .next()
        .expect("a strip");
    let report = |world: &mut World| {
        world.write_message(Event::WindowMoved { window_id: 1 });
        world
            .run_system_once(crate::ecs::systems::window_moved_update_frame)
            .unwrap();
    };
    world.entity_mut(strip).insert(Scrolling {
        velocity: 0.5,
        position: 0.0,
        is_user_swiping: false,
        last_event: Duration::ZERO,
        rubber_band: false,
        ends: None,
    });
    report(world);
    assert_eq!(position(&mut harness, 1), before);

    harness.world().entity_mut(strip).remove::<Scrolling>();
    harness.advance(FRAME * 2);
    assert_eq!(position(&mut harness, 1), moved);
}

#[test]
fn verification_waits_for_a_pending_move() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(1);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));
    let target = position(&mut harness, 1);
    harness.mock_state.take_reposition_calls(1);

    let world = harness.world();
    let entity = find_window_entity(1, world);
    world
        .entity_mut(entity)
        .insert(VerifyWindowPosition::default());
    harness.advance(FRAME * 10);
    assert_eq!(
        harness.mock_state.take_reposition_calls(1),
        0,
        "verification wrote to a window whose move was pending"
    );
    assert!(
        harness
            .world()
            .entity(entity)
            .contains::<VerifyWindowPosition>()
    );

    writer.release();
    harness.advance(FRAME * 5);
    assert_eq!(real_frame(&harness, 1).min, target);
    assert!(
        !harness
            .world()
            .entity(entity)
            .contains::<VerifyWindowPosition>()
    );
}

#[test]
fn a_refused_resize_is_read_after_a_pending_move_lands() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(1);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));

    // The size the layout believes differs from the one the app settled on.
    let world = harness.world();
    let entity = find_window_entity(1, world);
    world
        .entity_mut(entity)
        .insert(ResizeMarker(Size::new(400, 748)))
        .remove::<ResizeMarker>();
    harness.mock_state.update_window(1, |window| {
        window.frame.max.x = window.frame.min.x + 450;
    });
    harness.advance(FRAME * 5);
    let width = |harness: &mut TestHarness| harness.world().get::<Bounds>(entity).unwrap().0.x;
    assert_eq!(width(&mut harness), 400);

    writer.release();
    harness.advance(FRAME * 3);
    assert_eq!(width(&mut harness), 450);
}

#[test]
fn layout_waiters_wait_for_pending_moves() {
    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(1);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(1));

    let (respond_to, settled) = async_channel::bounded(1);
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to });
    harness.advance(FRAME * 5);
    assert!(settled.try_recv().is_err());

    writer.release();
    harness.advance(FRAME * 2);
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

/// A move that lands after exit has centered the windows would leave one
/// where the layout parked it, out of reach once Paneru is gone.
#[test]
fn exit_drops_pending_moves_before_it_centers_windows() {
    use bevy::app::{AppExit, Last};

    let mut harness = tiled();
    let writer = HeldWriter::install(&mut harness);
    writer.hold(1);
    harness.world().write_message(center());
    harness.advance(Duration::from_secs(2));
    assert!(is_pending(&mut harness, 1));

    let world = harness.world();
    world.write_message(AppExit::Success);
    world.run_schedule(Last);
    let centered = real_frame(&harness, 0).min;
    writer.release();

    assert_eq!(real_frame(&harness, 1).min, centered);
}

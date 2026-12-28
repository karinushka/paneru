use std::time::Duration;

use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, NativeFullscreenMarker, Position};
use crate::events::Event;
use crate::platform::WorkspaceId;
use crate::tests::harness::TestHarness;
use crate::tests::{TEST_DISPLAY_ID, TEST_WORKSPACE_ID};
use bevy::prelude::*;

const FULLSCREEN_WORKSPACE_ID: WorkspaceId = TEST_WORKSPACE_ID + 100;

fn swipe_config(options: &str) -> crate::config::Config {
    crate::config::Config::try_from(
        format!("[options]\nauto_center = false\n[swipe.gesture]\nfingers_count = 3\n{options}")
            .as_str(),
    )
    .expect("valid swipe config")
}

fn swipe_frame(harness: &mut TestHarness) {
    harness.world().write_message(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.advance(Duration::from_millis(20));
}

fn strip_x_of(harness: &mut TestHarness, space: WorkspaceId) -> i32 {
    let world = harness.world();
    world
        .query::<(&LayoutStrip, &Position)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == space)
        .expect("a strip")
        .1
        .x
}

#[test]
fn a_swipe_or_scroll_leaves_a_fullscreen_window_in_place() {
    let mut harness = TestHarness::new()
        .with_config(swipe_config(""))
        .with_windows(3);
    harness.advance(Duration::from_secs(2));
    harness.mock_state.update_window(0, |window| {
        window.workspace_id = FULLSCREEN_WORKSPACE_ID;
        window.is_full_screen = true;
    });
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, FULLSCREEN_WORKSPACE_ID, true);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
    let world = harness.world();
    world
        .query_filtered::<(), (With<ActiveWorkspaceMarker>, With<NativeFullscreenMarker>)>()
        .single(world)
        .expect("the full-screen space is active");
    let before = strip_x_of(&mut harness, FULLSCREEN_WORKSPACE_ID);

    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..4 {
        swipe_frame(&mut harness);
        assert_eq!(strip_x_of(&mut harness, FULLSCREEN_WORKSPACE_ID), before);
    }
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_secs(1));
    harness.world().write_message(Event::Scroll { delta: 5.0 });
    harness.advance(Duration::from_millis(20));
    assert_eq!(strip_x_of(&mut harness, FULLSCREEN_WORKSPACE_ID), before);
}

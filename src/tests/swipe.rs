use std::time::Duration;

use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, NativeFullscreenMarker, Position,
    SelectedVirtualMarker,
};
use crate::events::Event;
use crate::platform::WorkspaceId;
use crate::tests::harness::{TestHarness, find_window_entity};
use crate::tests::{
    EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, TEST_DISPLAY_ID,
    TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT, TEST_WORKSPACE_ID,
};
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

/// Two displays, the second above the first, each with more windows than fit;
/// the first is active.
fn swiping_across(follow_pointer: bool) -> TestHarness {
    let config = swipe_config(&format!("follow_pointer = {follow_pointer}\n"));
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    for id in 100..106 {
        harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |_| {});
    }
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );
    harness
}

fn pointer_on(harness: &TestHarness, display_id: u32) {
    harness
        .mock_state
        .set_cursor_position(if display_id == EXT_DISPLAY_ID {
            IVec2::new(100, -100)
        } else {
            IVec2::new(100, 100)
        });
}

/// The active workspace and the active display.
fn active_places(harness: &mut TestHarness) -> (u64, u32) {
    let world = harness.world();
    let space = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("one active workspace")
        .id();
    let display = world
        .query_filtered::<&crate::manager::Display, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("one active display")
        .id();
    (space, display)
}

#[test]
fn swipe_follow_pointer_scrolls_the_display_under_the_pointer() {
    let mut harness = swiping_across(true);
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..5 {
        swipe_frame(&mut harness);
    }

    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
    assert_eq!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
    let travel = second - strip_x_of(&mut harness, EXT_WORKSPACE_ID);
    assert!(travel > TEST_DISPLAY_WIDTH / 5, "travelled {travel}");
}

#[test]
fn swipe_follow_pointer_stops_the_last_glide() {
    let mut harness = swiping_across(true);
    pointer_on(&harness, TEST_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    let before = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    swipe_frame(&mut harness);
    swipe_frame(&mut harness);
    assert_ne!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), before);
    harness.world().write_message(Event::TouchpadUp);

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    swipe_frame(&mut harness);
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);
    for _ in 0..3 {
        swipe_frame(&mut harness);
    }

    assert_eq!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
    assert_ne!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

#[test]
fn swipe_follow_pointer_keeps_its_display_when_the_pointer_leaves_it() {
    let mut harness = swiping_across(true);
    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    swipe_frame(&mut harness);
    pointer_on(&harness, TEST_DISPLAY_ID);
    for _ in 0..3 {
        swipe_frame(&mut harness);
    }
    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );

    // The next swipe decides again.
    harness.world().write_message(Event::TouchpadUp);
    harness.world().write_message(Event::TouchpadDown);
    swipe_frame(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );
}

#[test]
fn swipe_follow_pointer_keeps_its_display_while_the_fingers_rest() {
    let mut harness = swiping_across(true);
    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    swipe_frame(&mut harness);
    pointer_on(&harness, TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(200));
    swipe_frame(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
}

#[test]
fn swipe_follow_pointer_decides_a_modifier_scroll_again_after_a_pause() {
    let mut harness = swiping_across(true);
    let scroll = |harness: &mut TestHarness| {
        harness.world().write_message(Event::Scroll { delta: 5.0 });
        harness.advance(Duration::from_millis(20));
    };
    pointer_on(&harness, EXT_DISPLAY_ID);
    scroll(&mut harness);
    pointer_on(&harness, TEST_DISPLAY_ID);
    scroll(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );

    harness.advance(Duration::from_millis(200));
    scroll(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );
}

#[test]
fn swipe_follow_pointer_ignores_resting_fingers_and_other_finger_counts() {
    let mut harness = swiping_across(true);
    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::Swipe {
        delta: 0.04,
        fingers: 4,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.world().write_message(Event::Swipe {
        delta: f64::NAN,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.world().write_message(Event::Swipe {
        delta: 0.0,
        fingers: 3,
        distance_cm: 0.0,
        elapsed_secs: None,
    });
    harness.world().write_message(Event::Scroll { delta: 0.0 });
    harness.world().write_message(Event::Scroll {
        delta: f64::INFINITY,
    });
    harness.advance(Duration::from_millis(20));
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );
}

#[test]
fn swipe_without_follow_pointer_scrolls_the_active_display() {
    let mut harness = swiping_across(false);
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);
    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..3 {
        swipe_frame(&mut harness);
    }
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );
    assert_ne!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
    assert_eq!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

/// Turns the workspace the other display shows into a full-screen one.
fn make_fullscreen(harness: &mut TestHarness) {
    let window = find_window_entity(100, harness.world());
    let world = harness.world();
    let (row, mut strip) = world
        .query::<(Entity, &mut LayoutStrip)>()
        .iter_mut(world)
        .find(|(_, strip)| strip.id() == EXT_WORKSPACE_ID)
        .expect("the other display's strip");
    *strip = LayoutStrip::fullscreen(EXT_WORKSPACE_ID, window);
    world
        .entity_mut(row)
        .remove::<SelectedVirtualMarker>()
        .insert(NativeFullscreenMarker {
            layout_strip: row,
            workspace_id: EXT_WORKSPACE_ID,
            index: 0,
        });
    harness.advance(Duration::from_millis(500));
}

#[test]
fn swipe_follow_pointer_moves_nothing_over_a_fullscreen_window() {
    let mut harness = swiping_across(true);
    make_fullscreen(&mut harness);
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..4 {
        swipe_frame(&mut harness);
    }
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_secs(1));

    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
    assert_eq!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
    assert_eq!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

#[test]
fn swipe_follow_pointer_activates_an_empty_display() {
    let mut harness = TestHarness::new()
        .with_config(swipe_config("follow_pointer = true\n"))
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(Duration::from_secs(2));
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..4 {
        swipe_frame(&mut harness);
    }

    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
    assert_eq!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
}

#[test]
fn swipe_follow_pointer_needs_no_active_workspace_or_display() {
    let mut harness = swiping_across(true);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);
    let world = harness.world();
    let marked = world
        .query_filtered::<Entity, Or<(With<ActiveWorkspaceMarker>, With<ActiveDisplayMarker>)>>()
        .iter(world)
        .collect::<Vec<_>>();
    for entity in marked {
        world
            .entity_mut(entity)
            .remove::<(ActiveWorkspaceMarker, ActiveDisplayMarker)>();
    }

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..4 {
        swipe_frame(&mut harness);
    }

    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
    assert_ne!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

#[test]
fn swipe_follow_pointer_includes_the_menu_bar() {
    let mut harness = swiping_across(true);
    let first = strip_x_of(&mut harness, TEST_WORKSPACE_ID);
    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);

    // Inside the second display's menu bar: inside `frame()`, above `bounds()`.
    let in_menubar = IVec2::new(100, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT / 2);
    harness.mock_state.set_cursor_position(in_menubar);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..4 {
        swipe_frame(&mut harness);
    }

    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
    assert_eq!(strip_x_of(&mut harness, TEST_WORKSPACE_ID), first);
    assert_ne!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

#[test]
fn swipe_follow_pointer_scrolls_the_selected_virtual_workspace() {
    use crate::commands::Command;
    use crate::types::windowset::LayoutOp;

    let mut harness = swiping_across(true);
    // Move two windows to virtual workspace 2 on the second display, show it,
    // then return focus/activation to the first display.
    let ops = vec![
        LayoutOp::Place {
            window: 100,
            space: EXT_WORKSPACE_ID,
            workspace: 2,
            index: None,
            onto: None,
        },
        LayoutOp::Place {
            window: 101,
            space: EXT_WORKSPACE_ID,
            workspace: 2,
            index: None,
            onto: None,
        },
        LayoutOp::Place {
            window: 102,
            space: EXT_WORKSPACE_ID,
            workspace: 2,
            index: None,
            onto: None,
        },
        LayoutOp::Place {
            window: 103,
            space: EXT_WORKSPACE_ID,
            workspace: 2,
            index: None,
            onto: None,
        },
        LayoutOp::View {
            workspace: 2,
            snap: true,
            space: Some(EXT_WORKSPACE_ID),
        },
    ];
    harness.world().write_message(Event::Command {
        command: Command::Layout(ops),
    });
    harness.advance(Duration::from_secs(1));

    // Return focus and active display to the first display while the second
    // keeps virtual workspace 2 shown.
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    {
        let world = harness.world();
        let first_display = world
            .query::<(Entity, &crate::manager::Display)>()
            .iter(world)
            .find_map(|(entity, display)| (display.id() == TEST_DISPLAY_ID).then_some(entity))
            .expect("first display");
        world.entity_mut(first_display).insert(ActiveDisplayMarker);
    }
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );

    let (ws1, ws2, ws2_before) = {
        let world = harness.world();
        let mut strips = world.query::<(
            Entity,
            &LayoutStrip,
            &Position,
            Has<PreviousStripPosition>,
            Has<SelectedVirtualMarker>,
        )>();
        let mut ws1 = None;
        let mut ws2 = None;
        for (entity, strip, pos, parked, selected) in strips.iter(world) {
            if strip.id() == EXT_WORKSPACE_ID {
                if strip.virtual_index == 0 {
                    assert!(parked && !selected, "ws1 should be parked");
                    ws1 = Some(entity);
                } else if strip.virtual_index == 1 {
                    assert!(!parked && selected, "ws2 should be selected");
                    ws2 = Some((entity, pos.0.x));
                }
            }
        }
        let (ws2, ws2_before) = ws2.expect("ws2");
        (ws1.expect("ws1"), ws2, ws2_before)
    };

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..5 {
        swipe_frame(&mut harness);
    }

    let world = harness.world();
    assert!(
        world.get::<ActiveWorkspaceMarker>(ws2).is_some(),
        "selected virtual workspace 2 should become active"
    );
    assert!(
        world.get::<PreviousStripPosition>(ws1).is_some(),
        "virtual workspace 1 should stay parked"
    );
    assert_ne!(world.get::<Position>(ws2).expect("ws2 pos").0.x, ws2_before);
}

#[test]
fn swipe_follow_pointer_skips_paged_swipes_but_scrolls_modifier_scroll() {
    let config = swipe_config("follow_pointer = true\npaging = true\n");
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    for id in 100..106 {
        harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |_| {});
    }
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );

    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    for _ in 0..3 {
        swipe_frame(&mut harness);
    }
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID),
        "paged swipe should not switch active display"
    );

    let second = strip_x_of(&mut harness, EXT_WORKSPACE_ID);
    harness.world().write_message(Event::Scroll { delta: 5.0 });
    harness.advance(Duration::from_millis(20));
    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID),
        "modifier scroll should still follow pointer with paging = true"
    );
    assert_ne!(strip_x_of(&mut harness, EXT_WORKSPACE_ID), second);
}

#[test]
fn swipe_follow_pointer_toggling_config_clears_stale_touch() {
    let mut harness = swiping_across(true);
    pointer_on(&harness, EXT_DISPLAY_ID);
    harness.world().write_message(Event::TouchpadDown);
    harness.advance(Duration::from_millis(20));

    // Disabling follow_pointer drops the TouchpadUp while the system is off.
    harness
        .world()
        .insert_resource(swipe_config("follow_pointer = false\n"));
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(Duration::from_millis(20));

    // Re-enabling mid-swipe must not reuse the stale TouchpadDown.
    harness
        .world()
        .insert_resource(swipe_config("follow_pointer = true\n"));
    swipe_frame(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (TEST_WORKSPACE_ID, TEST_DISPLAY_ID)
    );

    // The next fresh touch switches displays as expected.
    harness.world().write_message(Event::TouchpadDown);
    swipe_frame(&mut harness);
    assert_eq!(
        active_places(&mut harness),
        (EXT_WORKSPACE_ID, EXT_DISPLAY_ID)
    );
}

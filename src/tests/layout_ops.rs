use std::time::Duration;

use bevy::prelude::*;

use crate::assert_focused;
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};
use crate::events::Event;
use crate::manager::Display;
use crate::platform::WinID;
use crate::tests::{
    TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID, active_row, animated, answer_within,
    apply_answered, apply_layout, assert_columns_fill, back_to_the_test_display, boards,
    extract_query_state, extract_window_set, focus_on_the_monitor, land_on, monitor_boards,
    monitor_with_workspaces, place, reaping, renumbering, two_displays, view, width_share,
    workspace_numbers,
};

#[test]
fn test_layout_ops_apply_to_the_named_window_not_the_focused_one() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = before.current().expect("an active workspace");
    let order: Vec<i32> = workspace
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(order.len(), 3);
    let focused = before.focused().expect("something is focused");

    // Swap the two windows that are *not* focused: every existing command
    // handler would have acted on the focused one instead.
    let (left, right) = (order[1], order[2]);
    assert!(
        left != focused && right != focused,
        "swapping unfocused windows"
    );

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Swap(left, right)]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let swapped: Vec<i32> = after
        .current()
        .expect("an active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(swapped, vec![order[0], right, left]);
    assert_eq!(after.focused(), Some(focused), "the focus did not move");
}

#[test]
fn test_layout_op_swap_reorders_vertical_stack_members() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    let stack_order = |harness: &mut TestHarness| -> Vec<i32> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("active workspace")
            .columns[0]
            .windows
            .iter()
            .map(|window| window.id)
            .collect()
    };
    assert_eq!(stack_order(&mut harness), vec![0, 1]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Swap(0, 1)]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(stack_order(&mut harness), vec![1, 0]);
}

#[test]
fn test_layout_op_place_reorders_and_ignores_invalid_destinations() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();
    let layout = |harness: &mut TestHarness| {
        let state = extract_window_set(harness.world()).unwrap();
        let columns = state
            .current()
            .unwrap()
            .columns
            .iter()
            .map(|column| column.top().unwrap().id)
            .collect::<Vec<_>>();
        (columns, state.focused())
    };
    let (before, focused) = layout(&mut harness);
    let window = before[0];
    for (workspace, index) in [(1, 2), (1, 3), (0, 0)] {
        harness.world().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::Place {
                window,
                space: TEST_WORKSPACE_ID,
                workspace,
                index: Some(index),
                onto: None,
            }]),
        });
        harness.app.update();
        assert_eq!(
            layout(&mut harness),
            (vec![before[1], before[2], window], focused)
        );
    }
}

#[test]
fn test_layout_op_stack_lands_in_the_named_column() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    // Onto the first column, not the middle one that sits to its left: the
    // window set promised the script `onto`'s column, and so should the layout.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(columns(&mut harness), vec![vec![first, last], vec![middle]]);
}

#[test]
fn test_layout_op_stack_onto_fullscreen_column_leaves_window_in_place() {
    use crate::commands::Command;
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    let first_entity = find_window_entity(first, harness.world());
    let middle_entity = find_window_entity(middle, harness.world());
    let last_entity = find_window_entity(last, harness.world());
    {
        let world = harness.world();
        let strip_entity = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        let mut strip = world
            .get_mut::<LayoutStrip>(strip_entity)
            .expect("layout strip");
        *strip = LayoutStrip::fullscreen(TEST_WORKSPACE_ID, first_entity);
        strip.append(middle_entity);
        strip.append(last_entity);
    }

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(
        columns(&mut harness),
        vec![vec![first], vec![middle], vec![last]],
        "refused fullscreen stack must not move `last` next to `first`"
    );
}

#[test]
fn test_layout_ops_skip_a_vanished_window_and_apply_its_neighbours() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let live = before.focused().expect("something is focused");
    let gone = 9999;
    assert!(before.window(gone).is_none(), "no such window");

    // The handler ran against a stale snapshot: one of its targets is gone.
    // That op is dropped; the rest of the batch still applies.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Focus(gone),
            LayoutOp::SetFloating {
                window: live,
                floating: true,
            },
        ]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = after.current().expect("an active workspace");
    assert!(
        workspace.floating.iter().any(|window| window.id == live),
        "the surviving op applied"
    );
}

#[test]
fn test_set_frame_places_a_floating_window() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(1);
    // Let the window settle into the strip first: a window still being added
    // is appended to the layout on the tick it appears, which would undo the
    // float on the very tick that asked for it.
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let window = before.focused().expect("something is focused");

    // xmonad's customFloating: take it out of the layout, then place it.
    let placed = Frame {
        x: 100,
        y: 120,
        width: 640,
        height: 480,
    };
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::SetFloating {
                window,
                floating: true,
            },
            LayoutOp::SetFrame {
                window,
                frame: placed,
            },
        ]),
    });
    // Several ticks: the placement has to survive the layout passes that follow,
    // not just land for one frame.
    for _ in 0..4 {
        harness.app.update();
    }

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let record = after.window(window).expect("the window survived");
    assert!(record.floating, "it should be out of the tiling layout");
    assert_eq!(
        record.frame,
        Some(placed),
        "and sitting exactly where it was put"
    );
}

fn apply_ops(
    harness: &mut crate::tests::harness::TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) -> crate::types::wire::Response {
    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops,
        respond_to: tx,
    });
    harness.app.update();
    rx.try_recv().expect("Event::Apply reply")
}

#[test]
fn test_apply_event_returns_ordered_outcomes_and_continues_past_refusals() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (w0, w1, w2) = (before[0][0], before[1][0], before[2][0]);

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();

    // Empty batch returns an empty outcome list and does not notify subscribers.
    assert_eq!(
        apply_ops(&mut harness, Vec::new()),
        Response::Applied(Vec::new())
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "empty Apply must not write LayoutOpsProcessed"
    );

    // Mixed batch returns ordered Applied/Refused outcomes and still executes later ops.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Swap(w0, w1),
                LayoutOp::Focus(9999),
                LayoutOp::Stack {
                    window: w2,
                    onto: w1,
                    tabs: false,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window 9999 is gone".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        1
    );
    assert_eq!(columns(&mut harness), vec![vec![w1, w2], vec![w0]]);

    // Multiple Event::Apply batches in one tick each receive their own reply in order.
    let (tx_a, rx_a) = async_channel::bounded(1);
    let (tx_b, rx_b) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Unstack(w2)],
        respond_to: tx_a,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![
            LayoutOp::View {
                workspace: 0,
                snap: false,
                space: None,
            },
            LayoutOp::Focus(w0),
        ],
        respond_to: tx_b,
    });
    harness.app.update();
    assert_eq!(
        rx_a.try_recv().expect("first same-tick reply"),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert_eq!(
        rx_b.try_recv().expect("second same-tick reply"),
        Response::Applied(vec![
            OpOutcome::Refused("workspaces are numbered from 1".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(columns(&mut harness), vec![vec![w1], vec![w2], vec![w0]]);
}

#[test]
fn test_apply_event_refuses_invalid_unstack_and_self_stack_without_dirtying_strip() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let first = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");

    let strip_entity = {
        let world = harness.world();
        world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip")
    };
    let strip_last_changed = |harness: &mut TestHarness| {
        harness
            .world()
            .entity(strip_entity)
            .get_ref::<LayoutStrip>()
            .expect("layout strip")
            .last_changed()
    };

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();
    let tick_before = strip_last_changed(&mut harness);

    // Refused unstack, refused self-stack, and idempotent self-swap must neither
    // mutate/mark Changed<LayoutStrip> nor emit LayoutOpsProcessed.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Unstack(first),
                LayoutOp::Stack {
                    window: first,
                    onto: first,
                    tabs: true,
                },
                LayoutOp::Swap(first, first),
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Refused("the window is not in a stack".to_string()),
            OpOutcome::Refused("cannot stack a window onto itself".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        strip_last_changed(&mut harness),
        tick_before,
        "refused or no-op strip ops must not mark LayoutStrip changed"
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "refused or no-op strip ops must not write LayoutOpsProcessed"
    );
}

#[test]
fn test_apply_event_refuses_strip_ops_on_floating_windows() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let first = before.focused().expect("focused window");
    let second = before
        .current()
        .expect("active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .find(|&id| id != first)
        .expect("second window");

    // Floating a window earlier in the batch must refuse subsequent strip-only ops in that batch.
    let floated_reason = "window was floated in this batch".to_string();
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::SetFloating {
                    window: first,
                    floating: true,
                },
                LayoutOp::Swap(first, second),
                LayoutOp::Stack {
                    window: first,
                    onto: second,
                    tabs: false,
                },
                LayoutOp::Unstack(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason),
        ])
    );

    // Once floating and focused, SetWidth must still be refused consistently with unfocused floats.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Focus(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("the window is in no strip".to_string()),
        ])
    );
}

#[test]
fn test_apply_event_cancels_resize_intent_except_focused_set_width() {
    use crate::ecs::ResizeAnchor;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let focused = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");
    let other = i32::from(focused == 0);
    let focused_entity = find_window_entity(focused, harness.world());

    harness
        .world()
        .entity_mut(focused_entity)
        .insert(ResizeAnchor(0));

    // SetWidth targeting the focused window preserves ResizeAnchor.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![LayoutOp::SetWidth {
                window: focused,
                ratio: 0.5,
            }],
        ),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        harness
            .world()
            .entity(focused_entity)
            .contains::<ResizeAnchor>(),
        "focused SetWidth via Event::Apply must keep ResizeAnchor"
    );

    // Other ops via Event::Apply cancel ResizeAnchor, matching Command::Layout.
    assert_eq!(
        apply_ops(&mut harness, vec![LayoutOp::Swap(focused, other)]),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        !harness
            .world()
            .entity(focused_entity)
            .contains::<ResizeAnchor>(),
        "non-SetWidth Event::Apply must cancel ResizeAnchor"
    );
}

#[test]
fn layout_waiter_waits_for_motion_but_apply_does_not() {
    use crate::ecs::RepositionMarker;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![],
        respond_to: applied_to,
    });
    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 2), None);

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    assert_eq!(
        answer_within(&mut harness, &settled, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_replies_on_next_tick_when_idle() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let (tx, rx) = async_channel::bounded(1);
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // Consumes the first_tick grace frame on the arrival tick, then settles on the next.
    assert_eq!(answer_within(&mut harness, &rx, 1), None);
    assert_eq!(
        answer_within(&mut harness, &rx, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_times_out_after_two_seconds() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;
    use std::time::Duration;

    let mut harness = TestHarness::new();
    harness.world().spawn(RepositionMarker(Origin::new(0, 0)));
    let (tx, rx) = async_channel::bounded(1);
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // A large frame-clock jump must not consume the wall-clock deadline.
    harness.advance(Duration::from_secs(3));
    assert!(rx.try_recv().is_err());

    harness
        .world()
        .resource_mut::<LayoutWaiters>()
        .expire_for_test();
    harness.app.update();
    assert_eq!(rx.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiter_observes_motion_from_applied_swap() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Swap(0, 1)],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 1), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiters_answer_multiple_concurrent_and_drop_closed_receivers() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (tx1, rx1) = async_channel::bounded(1);
    let (tx2, rx2) = async_channel::bounded(1);
    let (tx_dropped, rx_dropped) = async_channel::bounded(1);
    drop(rx_dropped);

    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx1 });
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx2 });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: tx_dropped,
    });

    harness.app.update();
    assert!(!harness.world().resource::<LayoutWaiters>().is_empty());
    assert!(rx1.try_recv().is_err());
    assert!(rx2.try_recv().is_err());

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    harness.app.update();

    assert_eq!(rx1.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert_eq!(rx2.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert!(harness.world().resource::<LayoutWaiters>().is_empty());
}

#[test]
fn layout_waiter_observes_motion_from_focused_set_width() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let focused_id = {
        let world = harness.world();
        let mut query =
            world.query_filtered::<&crate::manager::Window, bevy::prelude::With<crate::ecs::FocusedMarker>>();
        query.iter(world).next().expect("focused window").id()
    };

    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::SetWidth {
            window: focused_id,
            ratio: 0.75,
        }],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    // Focused SetWidth inserts ResizeMarker immediately; the waiter stays
    // parked until the resize animation settles.
    assert_eq!(answer_within(&mut harness, &settled, 2), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

/// A window floated wider than the display, as one sized on a wider monitor,
/// is tiled again no wider than the display.
#[test]
fn test_a_window_tiled_again_is_no_wider_than_its_display() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }
    let before = extract_window_set(harness.world()).expect("window set extraction");
    let window = before.focused().expect("something is focused");
    let wide = TEST_DISPLAY_WIDTH * 3 / 2;
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::SetFloating {
                window,
                floating: true,
            },
            LayoutOp::SetFrame {
                window,
                frame: Frame {
                    x: 0,
                    y: 0,
                    width: wide,
                    height: 480,
                },
            },
        ]),
    });
    harness.advance(std::time::Duration::from_secs(1));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetFloating {
            window,
            floating: false,
        }]),
    });
    harness.advance(std::time::Duration::from_secs(1));

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let record = after.window(window).expect("the window survived");
    assert!(!record.floating, "tiled again");
    let width = record.frame.expect("a frame").width;
    assert!(
        width <= TEST_DISPLAY_WIDTH,
        "{width} wide on a display {TEST_DISPLAY_WIDTH} wide"
    );
}

/// Windows 0 and 1 on workspace 1, 2 on 2, 3 on 3, of the test display.
fn three_workspaces(harness: &mut crate::tests::harness::TestHarness) {
    use crate::types::windowset::LayoutOp;

    // Past the start-up scan, which puts every window of the space back on
    // the first workspace.
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        harness,
        vec![
            LayoutOp::MoveToWorkspace {
                window: 2,
                workspace: 2,
                follow: false,
            },
            LayoutOp::MoveToWorkspace {
                window: 3,
                workspace: 3,
                follow: false,
            },
        ],
    );
}

fn move_workspace(
    harness: &mut crate::tests::harness::TestHarness,
    (space, workspace): (u64, u32),
    (to_space, to_workspace): (u64, u32),
) {
    apply_layout(
        harness,
        vec![crate::types::windowset::LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        }],
    );
}

fn frame_width(harness: &mut crate::tests::harness::TestHarness, id: WinID) -> i32 {
    let world = harness.world();
    let entity = crate::tests::harness::find_window_entity(id, world);
    world
        .get::<crate::manager::Window>(entity)
        .expect("window")
        .frame()
        .width()
}

#[test]
fn test_layout_op_move_workspace_reorders_a_display() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2]]),
                (3, false, vec![vec![3]]),
            ]
        )]
    );

    // Up: the last first, the others a place down, the shown one still shown.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 3), (TEST_WORKSPACE_ID, 1));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, false, vec![vec![3]]),
                (2, true, vec![vec![0], vec![1]]),
                (3, false, vec![vec![2]]),
            ]
        )]
    );

    // Down: the first last, the others a place up.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (TEST_WORKSPACE_ID, 3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2]]),
                (3, false, vec![vec![3]]),
            ]
        )]
    );
}

#[test]
fn test_layout_op_move_workspace_to_another_display_keeps_its_layout() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    let widths = |harness: &mut TestHarness, display: i32| -> Vec<f64> {
        (0..3)
            .map(|id| {
                let entity = crate::tests::harness::find_window_entity(id, harness.world());
                let width = harness
                    .world()
                    .get::<crate::ecs::Bounds>(entity)
                    .expect("window bounds")
                    .0
                    .x;
                f64::from(width) / f64::from(display)
            })
            .collect()
    };
    let before = widths(&mut harness, TEST_DISPLAY_WIDTH);

    // The only one, shown, goes after the other display's: its display keeps
    // an empty first one to show.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    let expected = vec![
        (TEST_DISPLAY_ID, vec![(1, true, vec![])]),
        (
            EXT_DISPLAY_ID,
            vec![(1, true, vec![]), (2, false, vec![vec![0, 1], vec![2]])],
        ),
    ];
    let after = boards(&mut harness);
    assert_eq!(after, expected, "the stack arrives whole, parked");
    for (old, new) in before.iter().zip(widths(&mut harness, EXT_DISPLAY_WIDTH)) {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }

    land_on(&mut harness, &[0, 1, 2], EXT_WORKSPACE_ID);
    let settled = boards(&mut harness);
    assert_eq!(settled, expected, "and stays");
}

#[test]
fn test_layout_op_move_workspace_to_another_display_takes_its_height() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0, 1], &[2]]);

    // To a taller display and back, each settled within a second.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0, 1], &[2]]);

    move_workspace(&mut harness, (EXT_WORKSPACE_ID, 2), (TEST_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0, 1], &[2]]);
}

#[test]
fn test_layout_op_move_workspace_drops_a_resize_under_way() {
    use crate::ecs::{Bounds, ResizeMarker};
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));

    // A widening the old display's height goes with, just begun.
    let world = harness.world();
    let entity = find_window_entity(1, world);
    let size = world.get::<Bounds>(entity).expect("window bounds").0;
    world
        .entity_mut(entity)
        .insert(ResizeMarker(size.with_x(size.x + 200)));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0], &[1]]);
}

fn move_the_shown_workspace_away(config: Config, left: [u32; 2]) {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(4);
    three_workspaces(&mut harness);

    // The shown first one goes ahead of the other display's: its display
    // shows the one after it.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 1));
    let after = boards(&mut harness);
    assert_eq!(
        after,
        vec![
            (
                TEST_DISPLAY_ID,
                vec![
                    (left[0], true, vec![vec![2]]),
                    (left[1], false, vec![vec![3]]),
                ]
            ),
            (
                EXT_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
        ]
    );
    let active = harness
        .world()
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(harness.world())
        .map(|strip| (strip.id(), strip.virtual_index))
        .expect("one active workspace");
    assert_eq!(
        active,
        (TEST_WORKSPACE_ID, left[0] - 1),
        "the neighbour is active"
    );

    land_on(&mut harness, &[0, 1], EXT_WORKSPACE_ID);
    let settled = boards(&mut harness);
    assert_eq!(settled, after, "nothing takes the windows back");
}

#[test]
fn test_layout_op_move_workspace_shows_a_neighbour_in_its_place() {
    move_the_shown_workspace_away(reaping(false), [2, 3]);
}

#[test]
fn test_layout_op_move_workspace_closes_the_numbers_up_when_renumbered() {
    move_the_shown_workspace_away(renumbering(), [1, 2]);
}

#[test]
fn test_layout_op_move_workspace_skips_a_move_to_nowhere() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    let before = boards(&mut harness);

    // Onto itself, from a number not in use, and from 0.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 2), (TEST_WORKSPACE_ID, 2));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 7), (TEST_WORKSPACE_ID, 1));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 0), (TEST_WORKSPACE_ID, 1));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_layout_op_move_workspace_rejects_same_display_other_space() {
    use crate::ecs::Position;
    use crate::ecs::layout::LayoutStrip;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    let other_space = 99;
    {
        let world = harness.world();
        let display_entity = world
            .query_filtered::<Entity, With<Display>>()
            .single(world)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(other_space, 0),
            Position(Origin::default()),
            ChildOf(display_entity),
        ));
    }
    let before = boards(&mut harness);

    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (other_space, 1));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_width_a_resize_in_flight_does_not_undo_a_move_across() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    let share = width_share(1, harness.world());
    let before = frame_width(&mut harness, 1);
    {
        let world = harness.world();
        let entity = crate::tests::harness::find_window_entity(1, world);
        let size = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0;
        world
            .entity_mut(entity)
            .insert(crate::ecs::ResizeMarker(size));
    }
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_secs(3));
    let there = frame_width(&mut harness, 1);
    assert_ne!(there, before);
    assert!(
        (f64::from(there) - share * f64::from(EXT_DISPLAY_WIDTH)).abs() <= 1.0,
        "a share of {share} is {there} px on the monitor"
    );
    assert!((width_share(1, harness.world()) - share).abs() < 1e-9);
}

#[test]
fn test_view_of_another_space_switches_its_display_alone() {
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 2)]),
        vec![OpOutcome::Applied]
    );
    let after = boards(&mut harness);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, false, vec![vec![0]]), (2, true, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 2))
        )
    );
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[1]]);
}

#[test]
fn test_view_of_the_active_space_is_view_without_one() {
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let viewed = |space| {
        let mut harness = focus_on_the_monitor();
        apply_answered(&mut harness, vec![view(space, 2)]);
        let after = boards(&mut harness);
        (after, active_row(&mut harness))
    };
    let expected = (
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])],
            ),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, false, vec![]),
                    (2, true, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ],
            ),
        ],
        Some((EXT_WORKSPACE_ID, 2)),
    );
    assert_eq!(viewed(None), expected, "without a space");
    assert_eq!(
        viewed(Some(EXT_WORKSPACE_ID)),
        expected,
        "with the active one"
    );
}

#[test]
fn test_view_of_a_missing_number_makes_it_on_its_spaces_display() {
    let mut harness = focus_on_the_monitor();
    apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 3)]);
    let after = boards(&mut harness);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![
                        (1, false, vec![vec![0]]),
                        (2, false, vec![vec![1]]),
                        (3, true, vec![])
                    ]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 3))
        )
    );
}

#[test]
fn test_view_of_a_workspace_already_shown_leaves_everything() {
    use crate::tests::EXT_WORKSPACE_ID;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 1)]),
        vec![crate::types::wire::OpOutcome::Applied]
    );
    let after = boards(&mut harness);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((EXT_WORKSPACE_ID, 3))
        )
    );
}

#[test]
fn test_view_of_an_unknown_space_is_refused() {
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(999), 1)]),
        vec![OpOutcome::Refused("no such space 999".to_string())]
    );
}

fn workspace_columns(
    harness: &mut crate::tests::harness::TestHarness,
    number: u32,
) -> Option<Vec<Vec<WinID>>> {
    boards(harness)
        .into_iter()
        .flat_map(|(_, workspaces)| workspaces)
        .find(|(n, _, _)| *n == number)
        .map(|(_, _, columns)| columns)
}

#[test]
fn test_a_workspace_placed_out_of_sight_stays_out_of_sight() {
    let mut harness = focus_on_the_monitor();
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

#[test]
fn test_layout_op_place_puts_a_column_in_a_slot_of_another_workspace() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(3, 1, Some(1), None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![3], vec![1]])
    );
    assert_eq!(
        boards(&mut harness)
            .into_iter()
            .flat_map(|(_, workspaces)| workspaces)
            .find(|(number, _, _)| *number == 1)
            .map(|(_, shown, _)| shown),
        Some(true),
        "what was shown still is"
    );
}

#[test]
fn test_layout_op_place_reorders_within_a_workspace() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    apply_answered(&mut harness, vec![place(1, 1, Some(0), None)]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![1], vec![0]])
    );
    apply_answered(&mut harness, vec![place(1, 1, None, None)]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![1]])
    );
}

#[test]
fn test_layout_op_place_makes_the_workspace_it_names() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(1, 6, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(workspace_columns(&mut harness, 6), Some(vec![vec![1]]));
}

#[test]
fn test_layout_op_place_makes_the_next_workspace_and_only_that_when_renumbered() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(1, 6, None, None)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("isn't the next")),
        "{outcomes:?}"
    );
    assert_eq!(workspace_columns(&mut harness, 6), None);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![1]]),
        "a refusal moves nothing"
    );

    let outcomes = apply_answered(&mut harness, vec![place(1, 4, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(workspace_columns(&mut harness, 4), Some(vec![vec![1]]));
    let shown = boards(&mut harness)
        .into_iter()
        .flat_map(|(_, workspaces)| workspaces)
        .filter(|(_, shown, _)| *shown)
        .map(|(number, _, _)| number)
        .collect::<Vec<_>>();
    assert_eq!(shown, vec![1], "the new one is out of sight");
}

#[test]
fn test_layout_op_place_carries_a_whole_stack() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0, 1]]),
        "stacked"
    );

    apply_answered(&mut harness, vec![place(1, 2, None, None)]);
    assert_eq!(
        workspace_columns(&mut harness, 2),
        Some(vec![vec![2], vec![0, 1]])
    );
}

#[test]
fn test_layout_op_place_tiles_a_float_and_stacks_onto_a_column() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 2,
            floating: true,
        }],
    );

    let outcomes = apply_answered(&mut harness, vec![place(2, 1, Some(0), None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![2], vec![0], vec![1]]),
        "tiled where it was put"
    );

    let outcomes = apply_answered(&mut harness, vec![place(3, 1, None, Some(0))]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![2], vec![0, 3], vec![1]])
    );
}

#[test]
fn test_layout_op_place_refuses_with_a_reason_and_changes_nothing() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    let before = boards(&mut harness);

    let outcomes = apply_answered(
        &mut harness,
        vec![
            place(9999, 1, None, None),
            place(0, 0, None, None),
            place(0, 2, None, Some(2)),
            place(0, 2, None, Some(9999)),
            place(0, 3, None, Some(3)),
        ],
    );
    let refused = outcomes
        .iter()
        .map(|outcome| match outcome {
            OpOutcome::Refused(why) => why.as_str(),
            OpOutcome::Applied => "applied",
        })
        .collect::<Vec<_>>();
    assert_eq!(
        refused,
        vec![
            "window 9999 is gone",
            "workspaces are numbered from 1",
            "a stack can't be stacked onto a column; take a window out of it first",
            "window 9999 is gone",
            "a stack can't be stacked onto a column; take a window out of it first",
        ],
        "{refused:?}"
    );

    let outcomes = apply_answered(&mut harness, vec![place(0, 2, None, Some(2))]);
    assert!(matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_layout_op_place_sends_a_column_to_another_display() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![crate::types::windowset::LayoutOp::Place {
            window: 1,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let boards = boards(&mut harness);
    let columns = |display: u32| {
        boards
            .iter()
            .filter(|(id, _)| *id == display)
            .flat_map(|(_, workspaces)| workspaces.iter())
            .find(|(number, _, _)| *number == 1)
            .map(|(_, _, columns)| columns.clone())
    };
    assert_eq!(columns(EXT_DISPLAY_ID), Some(vec![vec![1]]));
    assert!(
        !columns(TEST_DISPLAY_ID)
            .unwrap_or_default()
            .iter()
            .flatten()
            .any(|window| *window == 1),
        "it left the first display"
    );
}

#[test]
fn test_layout_op_place_sends_a_stack_to_another_display_at_its_height() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));

    apply_layout(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    harness.advance(std::time::Duration::from_millis(500));
    let after = boards(&mut harness);
    assert_eq!(
        after[1],
        (EXT_DISPLAY_ID, vec![(1, true, vec![vec![0, 1]])]),
        "the stack went whole"
    );
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0, 1]]);
}

#[test]
fn test_layout_op_place_across_displays_and_back_keeps_the_width() {
    use crate::config::MainOptions;
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let options = MainOptions {
        padding_left: Some(4),
        padding_right: Some(4),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(std::time::Duration::from_secs(1));
    let width = |harness: &mut TestHarness| {
        let entity = crate::tests::harness::find_window_entity(1, harness.world());
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .expect("window bounds")
            .0
            .x
    };
    let before = width(&mut harness);
    for (space, workspace) in [(EXT_WORKSPACE_ID, 1), (TEST_WORKSPACE_ID, 1)] {
        apply_answered(
            &mut harness,
            vec![LayoutOp::Place {
                window: 1,
                space,
                workspace,
                index: Some(0),
                onto: None,
            }],
        );
        harness.advance(std::time::Duration::from_secs(1));
    }
    let after = width(&mut harness);
    assert!((before - after).abs() <= 1, "width {before} became {after}");
}

#[test]
fn test_a_window_placed_on_a_display_is_no_wider_than_it() {
    use crate::tests::EXT_WORKSPACE_ID;
    use crate::types::windowset::LayoutOp;

    let mut harness = monitor_with_workspaces();
    let entity = crate::tests::harness::find_window_entity(4, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::WidthRatio(1.42));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Place {
            window: 4,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: None,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));
    let entity = crate::tests::harness::find_window_entity(4, harness.world());
    let width = harness
        .world()
        .get::<crate::ecs::Bounds>(entity)
        .expect("bounds")
        .0
        .x;
    assert!(
        width <= TEST_DISPLAY_WIDTH,
        "{width} wide on a display {TEST_DISPLAY_WIDTH} wide"
    );
    assert!((width_share(4, harness.world()) - 1.42).abs() < 1e-9);
    let _ = EXT_WORKSPACE_ID;
}

#[test]
fn test_layout_op_place_floating_onto_column_adopts_its_width_share() {
    use crate::config::{InitialWindowWidth, MainOptions, WindowParams};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut rule = WindowParams::new(".*", None);
    rule.width = Some(InitialWindowWidth::Ratio(0.3));
    let config: Config = (MainOptions::default(), vec![rule]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.7,
            },
            LayoutOp::SetFloating {
                window: 2,
                floating: true,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(500));

    let outcomes = apply_answered(&mut harness, vec![place(2, 1, None, Some(0))]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0, 2], vec![1]])
    );
    assert!(
        (width_share(2, harness.world()) - 0.7).abs() < 1e-6,
        "floating window stacked onto 0.7 column must adopt 0.7 share, got {}",
        width_share(2, harness.world())
    );
    let expected_px = crate::util::round_px(0.7 * f64::from(TEST_DISPLAY_WIDTH));
    assert!((frame_width(&mut harness, 2) - expected_px).abs() <= 2);
}

#[test]
fn test_layout_op_place_onto_column_on_another_display_adopts_its_width_share() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 2,
                ratio: 0.65,
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.3,
            },
        ],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: Some(2),
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    harness.advance(std::time::Duration::from_secs(1));
    assert!(
        (width_share(0, harness.world()) - 0.65).abs() < 1e-6,
        "placed window must adopt target column share 0.65, got {}",
        width_share(0, harness.world())
    );
    let expected_px = crate::util::round_px(0.65 * f64::from(EXT_DISPLAY_WIDTH));
    assert!(
        (frame_width(&mut harness, 0) - expected_px).abs() <= 2,
        "expected ~{expected_px} px on monitor, got {}",
        frame_width(&mut harness, 0)
    );
}

#[test]
fn test_layout_op_place_floating_onto_fullscreen_strip_is_refused() {
    use crate::ecs::NativeFullscreenMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 1,
            floating: true,
        }],
    );
    let fs_space = TEST_WORKSPACE_ID + 50;
    let world = harness.world();
    let display = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let strip = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, s)| s.id() == TEST_WORKSPACE_ID)
        .map(|(e, _)| e)
        .expect("strip");
    let w0 = find_window_entity(0, world);
    world.spawn((
        LayoutStrip::fullscreen(fs_space, w0),
        crate::ecs::Position(crate::manager::Origin::default()),
        ChildOf(display),
    ));
    world.entity_mut(w0).insert(NativeFullscreenMarker {
        layout_strip: strip,
        workspace_id: TEST_WORKSPACE_ID,
        index: 0,
    });

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: fs_space,
            workspace: 1,
            index: None,
            onto: None,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("fullscreen")),
        "expected fullscreen refusal, got {outcomes:?}"
    );
}

#[test]
fn test_layout_op_place_onto_same_active_workspace_keeps_focus() {
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(200));
    {
        let world = harness.world();
        let w1 = find_window_entity(1, world);
        assert!(
            world.get::<crate::ecs::FocusedMarker>(w1).is_some(),
            "window 1 should be focused before Place"
        );
    }

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: Some(0),
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let world = harness.world();
    let w1 = find_window_entity(1, world);
    assert!(
        world.get::<crate::ecs::FocusedMarker>(w1).is_some(),
        "stacking the focused window on the same active workspace must keep focus on it"
    );
}

#[test]
fn test_layout_op_place_onto_rejects_same_display_other_space() {
    use crate::ecs::Position;
    use crate::ecs::layout::LayoutStrip;
    use crate::manager::Origin;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    let other_space = TEST_WORKSPACE_ID + 51;
    {
        let world = harness.world();
        let display = world
            .query_filtered::<Entity, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display");
        let w1 = find_window_entity(1, world);
        if let Some(mut strip) = world
            .query::<&mut LayoutStrip>()
            .iter_mut(world)
            .find(|s| s.id() == TEST_WORKSPACE_ID)
        {
            strip.remove(w1);
        }
        let mut other = LayoutStrip::new(other_space, 0);
        other.append(w1);
        world.spawn((other, Position(Origin::default()), ChildOf(display)));
    }
    let before = boards(&mut harness);

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 0,
            space: other_space,
            workspace: 1,
            index: None,
            onto: Some(1),
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("same display")),
        "expected same-display Space refusal, got {outcomes:?}"
    );
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_layout_op_view_refuses_hidden_space_and_flashes_once_on_target_display() {
    use crate::ecs::{FlashMessage, Position};
    use crate::manager::Origin;
    use crate::tests::EXT_DISPLAY_ID;
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();

    // Add a hidden native Space on the test display: viewing it must be refused.
    let hidden_space = TEST_WORKSPACE_ID + 77;
    {
        let world = harness.world();
        let test_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == TEST_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(hidden_space, 0),
            Position(Origin::default()),
            ChildOf(test_display),
        ));
    }
    let outcomes = apply_answered(&mut harness, vec![view(Some(hidden_space), 1)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("not shown")),
        "expected hidden native Space refusal, got {outcomes:?}"
    );

    // Clear any leftover FlashMessages before switching to TEST_DISPLAY row 2.
    {
        let world = harness.world();
        let existing: Vec<Entity> = world
            .query_filtered::<Entity, With<FlashMessage>>()
            .iter(world)
            .collect();
        for entity in existing {
            world.despawn(entity);
        }
    }

    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![view(Some(TEST_WORKSPACE_ID), 2)],
        respond_to: tx,
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        rx.try_recv().ok(),
        Some(crate::types::wire::Response::Applied(vec![
            OpOutcome::Applied
        ]))
    );

    let world = harness.world();
    let active_display_id = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .map(Display::id)
        .expect("one active display");
    assert_eq!(
        active_display_id, TEST_DISPLAY_ID,
        "viewing another display's workspace moves ActiveDisplayMarker there"
    );
    let flashes: Vec<String> = world
        .query::<&FlashMessage>()
        .iter(world)
        .map(|f| f.0.clone())
        .collect();
    assert_eq!(
        flashes.len(),
        1,
        "expected exactly one flash popup (not duplicate), got {flashes:?}"
    );
    let _ = EXT_DISPLAY_ID;
}

#[test]
fn test_layout_op_view_refuses_past_next_when_renumbered() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));

    let outcomes = apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 5)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]),
        "expected refusal past next workspace with renumber_workspaces, got {outcomes:?}"
    );
}

#[test]
fn test_layout_op_move_workspace_refuses_invalid_clears_focus_and_batches_with_view() {
    use crate::config::MainOptions;
    use crate::ecs::{FocusedMarker, Position};
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let config: Config = (
        MainOptions {
            padding_top: Some(12),
            padding_left: Some(8),
            ..MainOptions::default()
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
        .with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));

    // Missing source workspace reports Refused (not silent Applied).
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::MoveWorkspace {
            space: TEST_WORKSPACE_ID,
            workspace: 9,
            to_space: EXT_WORKSPACE_ID,
            to_workspace: 1,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]),
        "expected Refused for missing source workspace, got {outcomes:?}"
    );

    // Moving the sole active workspace away refills workspace 1 at the padded
    // viewport origin and clears stale FocusedMarker from the parked windows.
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::MoveWorkspace {
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            to_space: EXT_WORKSPACE_ID,
            to_workspace: 2,
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    {
        let world = harness.world();
        let focused_count = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .count();
        assert_eq!(
            focused_count, 0,
            "moving the sole active workspace away must not leave FocusedMarker on parked windows"
        );
        let refilled_pos = world
            .query_filtered::<(&LayoutStrip, &Position), With<ActiveWorkspaceMarker>>()
            .single(world)
            .map(|(strip, pos)| (strip.id(), pos.0))
            .expect("active refilled strip");
        assert_eq!(refilled_pos.0, TEST_WORKSPACE_ID);
        assert!(
            refilled_pos.1.x >= 8 && refilled_pos.1.y >= 12,
            "refilled workspace should respect display padding, got {:?}",
            refilled_pos.1
        );
    }

    // Same-batch [MoveWorkspace, View] executes in order: moves workspace 2 back
    // from EXT to TEST workspace 2 and activates it there.
    let outcomes = apply_answered(
        &mut harness,
        vec![
            LayoutOp::MoveWorkspace {
                space: EXT_WORKSPACE_ID,
                workspace: 2,
                to_space: TEST_WORKSPACE_ID,
                to_workspace: 2,
            },
            LayoutOp::View {
                workspace: 2,
                snap: true,
                space: Some(TEST_WORKSPACE_ID),
            },
        ],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied, OpOutcome::Applied]);
    assert_eq!(active_row(&mut harness), Some((TEST_WORKSPACE_ID, 2)));
}

#[test]
fn test_layout_op_place_refuses_new_workspace_on_fullscreen_space() {
    use crate::ecs::NativeFullscreenMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    let fs_space = TEST_WORKSPACE_ID + 60;
    {
        let world = harness.world();
        let display = world
            .query_filtered::<Entity, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display");
        let strip = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, s)| s.id() == TEST_WORKSPACE_ID)
            .map(|(e, _)| e)
            .expect("strip");
        let w0 = find_window_entity(0, world);
        world.spawn((
            LayoutStrip::fullscreen(fs_space, w0),
            crate::ecs::Position(crate::manager::Origin::default()),
            ChildOf(display),
        ));
        world.entity_mut(w0).insert(NativeFullscreenMarker {
            layout_strip: strip,
            workspace_id: TEST_WORKSPACE_ID,
            index: 0,
        });
    }

    // Targeting workspace 2 on a native fullscreen Space must still be refused.
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: fs_space,
            workspace: 2,
            index: None,
            onto: None,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("fullscreen")),
        "expected fullscreen refusal for workspace 2 on fullscreen Space, got {outcomes:?}"
    );
    let fs_strips = harness
        .world()
        .query::<&LayoutStrip>()
        .iter(harness.world())
        .filter(|s| s.id() == fs_space)
        .count();
    assert_eq!(fs_strips, 1, "no second strip spawned on fullscreen Space");
}

#[test]
fn test_layout_op_place_merges_multiple_columns_into_one_new_workspace_in_batch() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(4);
    three_workspaces(&mut harness);

    // Three placements targeting the same newly created workspace 4 in one batch
    // must populate a single strip (not spawn duplicate strips at virtual_index 3).
    let outcomes = apply_answered(
        &mut harness,
        vec![
            place(0, 4, None, None),
            place(1, 4, None, None),
            place(2, 4, None, Some(0)),
        ],
    );
    assert_eq!(
        outcomes,
        vec![OpOutcome::Applied, OpOutcome::Applied, OpOutcome::Applied]
    );
    // Workspace 2 was emptied (window 2 moved into workspace 4) and reaped,
    // so workspace 3 closes up to 2 and the single merged workspace 4 closes
    // up to 3 — rather than spawning duplicate strips.
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![]),
                (2, false, vec![vec![3]]),
                (3, false, vec![vec![0, 2], vec![1]]),
            ]
        )]
    );
}

#[test]
fn test_layout_op_place_sole_focused_window_to_new_workspace_clears_focus() {
    use crate::ecs::FocusedMarker;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(std::time::Duration::from_millis(200));

    let outcomes = apply_answered(&mut harness, vec![place(0, 2, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let focused_count = harness
        .world()
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(harness.world())
        .count();
    assert_eq!(
        focused_count, 0,
        "moving the sole focused window to a new parked workspace must clear FocusedMarker"
    );
}

#[test]
fn test_layout_op_place_floating_across_displays_spawns_column_in_transit() {
    use crate::ecs::drag::ColumnInTransit;
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 0,
            floating: true,
        }],
    );

    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: None,
        }],
        respond_to: tx,
    });
    harness.app.update();
    assert_eq!(
        rx.try_recv().ok(),
        Some(crate::types::wire::Response::Applied(vec![
            OpOutcome::Applied
        ]))
    );
    let in_transit = harness
        .world()
        .query::<&ColumnInTransit>()
        .iter(harness.world())
        .count();
    assert!(
        in_transit >= 1,
        "placing a floating window onto another display must spawn ColumnInTransit"
    );
}

#[test]
fn test_layout_op_place_onto_cross_display_honors_following_set_width_in_batch() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetWidth {
            window: 2,
            ratio: 0.65,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: None,
                onto: Some(2),
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.8,
            },
        ],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied, OpOutcome::Applied]);
    harness.advance(std::time::Duration::from_secs(1));
    assert!(
        (width_share(0, harness.world()) - 0.8).abs() < 1e-6,
        "following SetWidth in the same batch must win over onto share, got {}",
        width_share(0, harness.world())
    );
}

#[test]
fn test_layout_batch_focused_set_width_followed_by_focus_resizes_named_window() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    let before_1 = width_share(1, harness.world());

    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::Focus(1),
        ],
    );
    harness.advance(std::time::Duration::from_millis(500));

    assert!(
        (width_share(0, harness.world()) - 0.75).abs() < 0.02,
        "window 0 must keep its requested 0.75 width share"
    );
    assert!(
        (width_share(1, harness.world()) - before_1).abs() < 0.02,
        "window 1 must not be resized by window 0's SetWidth"
    );
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.focused_window_id, Some(1));
}

#[test]
fn test_layout_batch_place_float_then_set_floating_stays_floating_and_unstripped() {
    use crate::ecs::Unmanaged;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 1,
            floating: true,
        }],
    );

    apply_layout(
        &mut harness,
        vec![
            place(1, 1, Some(0), None),
            LayoutOp::SetFloating {
                window: 1,
                floating: true,
            },
        ],
    );
    let world = harness.world();
    let e1 = find_window_entity(1, world);
    assert!(
        matches!(world.get::<Unmanaged>(e1), Some(Unmanaged::Floating)),
        "window floated after Place in the same batch must remain floating"
    );
    assert!(
        !world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.contains(e1)),
        "window floated after Place in the same batch must not linger in any strip"
    );
}

#[test]
fn test_layout_batch_view_new_workspace_then_place_merges_into_one_strip() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));

    apply_layout(&mut harness, vec![view(None, 2), place(1, 2, None, None)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
    assert_eq!(
        boards(&mut harness),
        vec![(
            crate::tests::TEST_DISPLAY_ID,
            vec![(1, false, vec![vec![0]]), (2, true, vec![vec![1]])]
        )]
    );
}

#[test]
fn test_layout_batch_view_twice_keeps_final_workspace_active() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(&mut harness, vec![place(1, 2, None, None)]);

    // Viewing workspace 2 then workspace 1 in one batch must end on workspace 1
    // without inserting two ActiveWorkspaceMarkers in the same tick.
    apply_layout(&mut harness, vec![view(None, 2), view(None, 1)]);
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_layout_batch_set_width_then_cross_display_place_carries_new_share() {
    use crate::tests::harness::find_window_entity;
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: Some(0),
                onto: None,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(900));
    let e0 = find_window_entity(0, harness.world());
    let width = harness
        .world()
        .get::<crate::manager::Window>(e0)
        .expect("window 0")
        .frame()
        .width();
    assert_eq!(
        width,
        crate::util::round_px(f64::from(EXT_DISPLAY_WIDTH) * 0.75),
        "cross-display Place must carry SetWidth share from earlier in the same batch"
    );
}

#[test]
fn test_layout_batch_place_float_then_place_onto_keeps_onto_width_share() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::SetFloating {
                window: 1,
                floating: true,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(400));

    apply_layout(
        &mut harness,
        vec![place(1, 1, None, None), place(1, 1, None, Some(0))],
    );
    harness.advance(std::time::Duration::from_millis(400));
    assert!(
        (width_share(1, harness.world()) - 0.75).abs() < 0.02,
        "re-placing a just-tiled float onto a column must preserve the target's width share"
    );
}

#[test]
fn test_window_focus_id_focuses_tiled_stacked_virtual_floating_and_refuses_hidden() {
    use crate::ecs::{Position, Unmanaged};
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::argv::parse_command;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;
    use std::time::Duration;

    let mut harness = TestHarness::new().with_windows(5);
    harness.advance(Duration::from_millis(200));

    // Stack window 2 onto window 1, place window 3 on inactive workspace 2,
    // and float window 4.
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::Stack {
                window: 2,
                onto: 1,
                tabs: false,
            },
            place(3, 2, None, None),
            LayoutOp::SetFloating {
                window: 4,
                floating: true,
            },
        ],
    );
    harness.advance(Duration::from_millis(500));

    let send_focus_id = |harness: &mut TestHarness, id: WinID| {
        let token = id.to_string();
        let command =
            parse_command(&["window", "focus", "id", &token]).expect("valid focus id command");
        harness.world().write_message(Event::Command { command });
        harness.advance(Duration::from_millis(600));
    };

    let focused_id = |harness: &mut TestHarness| {
        extract_query_state(harness.world())
            .expect("query state")
            .active
            .focused_window_id
    };

    // Focus a window inside a stack on the active workspace.
    send_focus_id(&mut harness, 2);
    assert_eq!(focused_id(&mut harness), Some(2));
    assert_eq!(active_row(&mut harness), Some((TEST_WORKSPACE_ID, 1)));

    // Focus a window on an inactive virtual workspace -> activates that workspace.
    send_focus_id(&mut harness, 3);
    assert_eq!(focused_id(&mut harness), Some(3));
    assert_eq!(active_row(&mut harness), Some((TEST_WORKSPACE_ID, 2)));

    // Focus a floating window.
    send_focus_id(&mut harness, 4);
    assert_eq!(focused_id(&mut harness), Some(4));

    // Switch back to window 1 on workspace 1.
    send_focus_id(&mut harness, 1);
    assert_eq!(focused_id(&mut harness), Some(1));
    assert_eq!(active_row(&mut harness), Some((TEST_WORKSPACE_ID, 1)));

    // Re-focusing an already-focused tiled window that was panned off-screen
    // pulls it back into view.
    {
        let world = harness.world();
        let strip_entity = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        world
            .get_mut::<Position>(strip_entity)
            .expect("strip position")
            .0
            .x = -2000;
    }
    harness.advance(Duration::from_millis(100));
    send_focus_id(&mut harness, 1);
    let e1 = find_window_entity(1, harness.world());
    let frame = harness
        .world()
        .get::<crate::manager::Window>(e1)
        .expect("window 1")
        .frame();
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "re-focusing already-focused off-screen window must scroll it into view, got {frame:?}"
    );

    // Unknown ID is a no-op.
    send_focus_id(&mut harness, 99999);
    assert_eq!(focused_id(&mut harness), Some(1));

    // Minimized and hidden windows are refused without stealing focus.
    let e2 = find_window_entity(2, harness.world());
    harness.world().entity_mut(e2).insert(Unmanaged::Minimized);
    harness.app.update();
    assert_eq!(
        apply_answered(&mut harness, vec![LayoutOp::Focus(2)]),
        vec![OpOutcome::Refused("the window is minimized".to_string())]
    );
    send_focus_id(&mut harness, 2);
    assert_eq!(focused_id(&mut harness), Some(1));

    harness.world().entity_mut(e2).insert(Unmanaged::Hidden);
    harness.app.update();
    assert_eq!(
        apply_answered(&mut harness, vec![LayoutOp::Focus(2)]),
        vec![OpOutcome::Refused("the window is hidden".to_string())]
    );
    send_focus_id(&mut harness, 2);
    assert_eq!(focused_id(&mut harness), Some(1));
}

/// Five 400 px windows on a 1024 px display, window 2 focused, the strip then
/// left with window 0 more than half off the left edge: further than
/// `window_hidden_ratio` leaves a window focus goes to.
fn strip_left_with_the_first_window_hanging_off(
    auto_center: bool,
) -> crate::tests::harness::TestHarness {
    use crate::config::MainOptions;
    use crate::ecs::Position;
    use crate::manager::Origin;
    use crate::tests::TEST_MENUBAR_HEIGHT;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            auto_center: Some(auto_center),
            window_hidden_ratio: Some(0.15),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    apply_layout(&mut harness, vec![LayoutOp::Focus(2)]);
    // Any guard of the start's own is out of the way.
    harness.advance(Duration::from_secs(3));

    let world = harness.world();
    let strip = world
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .single(world)
        .expect("one active strip");
    world
        .entity_mut(strip)
        .insert(Position(Origin::new(HANGING_OFF, TEST_MENUBAR_HEIGHT)));
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 2);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF, "test setup");
    harness
}

const HANGING_OFF: i32 = -250;

fn first_window_x(harness: &mut crate::tests::harness::TestHarness) -> i32 {
    window_x(harness, 0)
}

#[test]
fn test_focus_in_place_leaves_the_strip_where_it_is() {
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    for auto_center in [false, true] {
        let mut harness = strip_left_with_the_first_window_hanging_off(auto_center);
        assert_eq!(
            apply_answered(&mut harness, vec![LayoutOp::FocusInPlace(0)]),
            vec![OpOutcome::Applied]
        );
        assert_focused!(harness.world(), 0);
        // macOS acknowledges a focus late, and may say it twice.
        for _ in 0..2 {
            harness
                .world()
                .write_message(Event::WindowFocused { window_id: 0 });
            harness.advance(Duration::from_millis(500));
        }
        assert_focused!(harness.world(), 0);
        assert_eq!(first_window_x(&mut harness), HANGING_OFF);

        // The same focus asked for plainly moves the strip.
        let mut harness = strip_left_with_the_first_window_hanging_off(auto_center);
        apply_layout(&mut harness, vec![LayoutOp::Focus(0)]);
        assert_focused!(harness.world(), 0);
        assert!(first_window_x(&mut harness) >= 0);
    }
}

#[test]
fn test_the_last_focus_of_a_batch_says_whether_the_strip_moves() {
    use crate::types::windowset::LayoutOp;

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(
        &mut harness,
        vec![LayoutOp::FocusInPlace(0), LayoutOp::Focus(0)],
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), 0);

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Focus(0), LayoutOp::FocusInPlace(0)],
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
}

/// Focus given in place holds the strip only for that focus: going away and
/// straight back, or clicking the window, exposes it as ever.
#[test]
fn test_focus_in_place_does_not_hold_the_strip_against_a_later_focus() {
    use crate::events::MouseButton;
    use crate::platform::Modifiers;
    use crate::types::windowset::LayoutOp;
    use objc2_core_foundation::CGPoint;

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    // A frame apart, sooner than macOS says anything of either.
    for op in [LayoutOp::FocusInPlace(1), LayoutOp::Focus(0)] {
        harness.world().write_message(Event::Command {
            command: crate::commands::Command::Layout(vec![op]),
        });
        harness.app.update();
    }
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), 0, "focused again");

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    let point = CGPoint { x: 50.0, y: 300.0 };
    harness.world().write_message(Event::MouseDown {
        point,
        button: MouseButton::Left,
        modifiers: Modifiers::empty(),
    });
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::MouseUp {
        point,
        button: MouseButton::Left,
        modifiers: Modifiers::empty(),
    });
    harness.advance(Duration::from_millis(500));
    assert_eq!(first_window_x(&mut harness), 0, "clicked");

    // Re-focusing an already-focused window in place leaves the strip alone,
    // and a plain focus on that same window immediately exposes it.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    assert_eq!(
        first_window_x(&mut harness),
        HANGING_OFF,
        "re-focused in place"
    );
    apply_layout(&mut harness, vec![LayoutOp::Focus(0)]);
    assert_eq!(first_window_x(&mut harness), 0, "plain focus clears guard");
}

#[test]
fn test_focus_in_place_refuses_gone_minimized_and_hidden_windows() {
    use crate::ecs::Unmanaged;
    use crate::tests::harness::find_window_entity;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    assert_eq!(
        apply_answered(&mut harness, vec![LayoutOp::FocusInPlace(9999)]),
        vec![OpOutcome::Refused("window 9999 is gone".to_string())]
    );
    assert_focused!(harness.world(), 2);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);

    let e0 = find_window_entity(0, harness.world());
    harness.world().entity_mut(e0).insert(Unmanaged::Minimized);
    harness.app.update();
    assert_eq!(
        apply_answered(&mut harness, vec![LayoutOp::FocusInPlace(0)]),
        vec![OpOutcome::Refused("the window is minimized".to_string())]
    );
    assert_focused!(harness.world(), 2);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);

    harness.world().entity_mut(e0).insert(Unmanaged::Hidden);
    harness.app.update();
    assert_eq!(
        apply_answered(&mut harness, vec![LayoutOp::FocusInPlace(0)]),
        vec![OpOutcome::Refused("the window is hidden".to_string())]
    );
    assert_focused!(harness.world(), 2);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
}

fn window_x(harness: &mut crate::tests::harness::TestHarness, id: WinID) -> i32 {
    let world = harness.world();
    let entity = crate::tests::find_window_entity(id, world);
    world
        .get::<crate::manager::Window>(entity)
        .expect("window")
        .frame()
        .min
        .x
}

/// Parks virtual workspace 2 at `HANGING_OFF` (holding windows 0..3) while
/// virtual workspace 1 (holding window 3) is active and focused.
fn parked_workspace_hanging_off() -> crate::tests::harness::TestHarness {
    use crate::ecs::Position;
    use crate::manager::Origin;
    use crate::tests::TEST_MENUBAR_HEIGHT;
    use crate::types::windowset::LayoutOp;

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    // Move windows 3 and 4 onto workspace 2, show workspace 2, park workspace 1
    // at HANGING_OFF so workspace 1 is the hidden strip we return to.
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::Place {
                window: 3,
                space: TEST_WORKSPACE_ID,
                workspace: 2,
                index: None,
                onto: None,
            },
            LayoutOp::Place {
                window: 4,
                space: TEST_WORKSPACE_ID,
                workspace: 2,
                index: None,
                onto: None,
            },
        ],
    );
    // Leave workspace 1 scrolled so window 0 hangs off the left edge.
    {
        let world = harness.world();
        let ws1 = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find_map(|(entity, strip)| (strip.virtual_index == 0).then_some(entity))
            .expect("ws1");
        world
            .entity_mut(ws1)
            .insert(Position(Origin::new(HANGING_OFF, TEST_MENUBAR_HEIGHT)));
    }
    harness.advance(Duration::from_millis(500));
    assert_eq!(window_x(&mut harness, 0), HANGING_OFF);

    // Switch to workspace 2 (parking workspace 1 with saved origin HANGING_OFF)
    // and focus window 3 on workspace 2.
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::View {
                workspace: 2,
                snap: true,
                space: None,
            },
            LayoutOp::Focus(3),
        ],
    );
    harness.advance(Duration::from_secs(3));
    assert_focused!(harness.world(), 3);
    harness
}

#[test]
fn test_focus_in_place_on_hidden_virtual_workspace_keeps_saved_origin() {
    use crate::types::windowset::LayoutOp;

    // Standalone FocusInPlace onto a window of a parked workspace restores
    // that workspace at its saved offset without scrolling to expose the window.
    let mut harness = parked_workspace_hanging_off();
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(&mut harness, 0), HANGING_OFF);

    // Paired with View in the same batch behaves the same way.
    let mut harness = parked_workspace_hanging_off();
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::View {
                workspace: 1,
                snap: true,
                space: None,
            },
            LayoutOp::FocusInPlace(0),
        ],
    );
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(&mut harness, 0), HANGING_OFF);

    // Plain Focus onto the same hidden workspace exposes window 0.
    let mut harness = parked_workspace_hanging_off();
    apply_layout(&mut harness, vec![LayoutOp::Focus(0)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert!(window_x(&mut harness, 0) >= 0);
}

#[test]
fn test_focus_in_place_on_another_display_leaves_its_strip_in_place() {
    use crate::config::MainOptions;
    use crate::ecs::Position;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::tests::{
        EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
        TEST_MENUBAR_HEIGHT,
    };
    use crate::types::windowset::LayoutOp;

    let setup = || {
        let config: Config = (
            MainOptions {
                animation_speed: Some(10000.0),
                auto_center: Some(false),
                window_hidden_ratio: Some(0.15),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new()
            .with_config(config)
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(
                    TEST_DISPLAY_WIDTH,
                    0,
                    TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                    EXT_DISPLAY_HEIGHT,
                ),
                vec![EXT_WORKSPACE_ID],
            )
            .with_windows(2);
        for id in 100..105 {
            harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |_| {});
        }
        harness.advance(Duration::from_secs(3));
        {
            let world = harness.world();
            let ext_strip = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find_map(|(entity, strip)| (strip.id() == EXT_WORKSPACE_ID).then_some(entity))
                .expect("ext strip");
            world.entity_mut(ext_strip).insert(Position(Origin::new(
                TEST_DISPLAY_WIDTH + HANGING_OFF,
                TEST_MENUBAR_HEIGHT,
            )));
        }
        harness.advance(Duration::from_millis(500));
        assert_focused!(harness.world(), 0);
        assert_eq!(
            window_x(&mut harness, 100),
            TEST_DISPLAY_WIDTH + HANGING_OFF
        );
        harness
    };

    let mut harness = setup();
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(100)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 100);
    assert_eq!(
        window_x(&mut harness, 100),
        TEST_DISPLAY_WIDTH + HANGING_OFF
    );

    let mut harness = setup();
    apply_layout(&mut harness, vec![LayoutOp::Focus(100)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 100);
    assert!(window_x(&mut harness, 100) >= TEST_DISPLAY_WIDTH);
}

#[test]
fn test_focus_in_place_guard_clears_on_keyboard_focus_away_and_focus_clear() {
    use crate::commands::{Command, Direction, Operation};
    use crate::ecs::workspace::RestoreFocusMarker;
    use crate::types::windowset::LayoutOp;

    // Moving focus away via a keyboard focus command clears the guard at once,
    // without waiting for an OS WindowFocused round-trip.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
    {
        let world = harness.world();
        assert_eq!(
            world.query::<&RestoreFocusMarker>().iter(world).count(),
            1,
            "guard spawned for window 0"
        );
    }

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.app.update();
    assert_focused!(harness.world(), 1);
    {
        let world = harness.world();
        assert_eq!(
            world.query::<&RestoreFocusMarker>().iter(world).count(),
            0,
            "keyboard focus away should clear the guard at once"
        );
    }

    // Clearing focus (moving the sole focused window to another workspace)
    // also clears any existing restore focus guard.
    let mut harness = crate::tests::harness::TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(3));
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(0)]);
    {
        let world = harness.world();
        assert_eq!(world.query::<&RestoreFocusMarker>().iter(world).count(), 1);
    }
    apply_layout(
        &mut harness,
        vec![LayoutOp::Place {
            window: 0,
            space: TEST_WORKSPACE_ID,
            workspace: 2,
            index: None,
            onto: None,
        }],
    );
    {
        let world = harness.world();
        assert_eq!(
            world.query::<&RestoreFocusMarker>().iter(world).count(),
            0,
            "clearing focus should drop stale guard"
        );
    }
}

#[test]
fn test_focus_in_place_on_stacked_tabbed_and_floating_windows() {
    use crate::ecs::Position;
    use crate::manager::Origin;
    use crate::tests::TEST_MENUBAR_HEIGHT;
    use crate::types::windowset::LayoutOp;

    // Stacked column hanging off the left edge.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    {
        let world = harness.world();
        let strip = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        world
            .entity_mut(strip)
            .insert(Position(Origin::new(HANGING_OFF, TEST_MENUBAR_HEIGHT)));
    }
    harness.advance(Duration::from_millis(500));
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(1)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(&mut harness, 1), HANGING_OFF);

    // Tabbed column hanging off the left edge: focusing a parked tab activates
    // the tab without scrolling the strip.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: true,
        }],
    );
    {
        let world = harness.world();
        let strip = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        world
            .entity_mut(strip)
            .insert(Position(Origin::new(HANGING_OFF, TEST_MENUBAR_HEIGHT)));
    }
    harness.advance(Duration::from_millis(500));
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(1)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(&mut harness, 1), HANGING_OFF);
    {
        let e1 = crate::tests::find_window_entity(1, harness.world());
        let world = harness.world();
        let strip = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active strip");
        assert!(
            !strip.is_parked_tab(e1),
            "focused tab should become the column's active tab"
        );
    }

    // Floating window focuses in place without moving the tiled strip.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 4,
            floating: true,
        }],
    );
    harness.advance(Duration::from_millis(500));
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
    apply_layout(&mut harness, vec![LayoutOp::FocusInPlace(4)]);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 4);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
}

#[test]
fn test_focus_in_place_with_refused_follow_up_and_multi_client_same_tick() {
    use crate::commands::Command;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    // A refused Focus after FocusInPlace does not override FocusInPlace.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    assert_eq!(
        apply_answered(
            &mut harness,
            vec![LayoutOp::FocusInPlace(0), LayoutOp::Focus(9999)]
        ),
        vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window 9999 is gone".to_string()),
        ]
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);

    // Two clients sending separate layout requests in the same tick: last wins.
    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::FocusInPlace(0)]),
    });
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), 0);

    let mut harness = strip_left_with_the_first_window_hanging_off(false);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::FocusInPlace(0)]),
    });
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_eq!(first_window_x(&mut harness), HANGING_OFF);
}

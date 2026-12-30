use std::cell::RefCell;
use std::rc::Rc;

use bevy::ecs::message::Messages;
use bevy::ecs::query::Has;
use bevy::ecs::system::RunSystemOnce as _;
use bevy::ecs::world::World;
use bevy::math::IRect;

use super::*;
use crate::commands::{MouseMove, MoveFocus, Operation};
use crate::manager::{Origin, Size};
use crate::tests::{
    EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, TEST_DISPLAY_WIDTH,
    TEST_MENUBAR_HEIGHT, TEST_PROCESS_ID, TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, TEST_WORKSPACE_ID,
    TestHarness,
};
use crate::types::windowset::LayoutOp;

fn tick() -> Event {
    Event::Command {
        command: Command::PrintState,
    }
}

fn laptop_rows(world: &mut World) -> Vec<(u32, usize, bool)> {
    let mut strips = world.query::<(&LayoutStrip, Has<SelectedVirtualMarker>)>();
    let mut rows: Vec<_> = strips
        .iter(world)
        .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, selected)| (strip.virtual_index, strip.len(), selected))
        .collect();
    rows.sort_unstable();
    rows
}

fn window_origin(world: &mut World, id: i32) -> Option<Origin> {
    let mut windows = world.query::<(&Window, &Position)>();
    windows
        .iter(world)
        .find(|(window, _)| window.id() == id)
        .map(|(_, position)| position.0)
}

fn focused_ids(world: &mut World) -> Vec<i32> {
    let mut focus = world.query_filtered::<&Window, With<FocusedMarker>>();
    focus.iter(world).map(|window| window.id()).collect()
}

/// Laptop (3 virtual rows, windows 100 & 101) + external monitor (window 200).
fn dual_display_row_harness() -> TestHarness {
    let config = Config::try_from("default_workspaces = 3\n").expect("config parses");
    TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(100, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(200, EXT_WORKSPACE_ID, |data| {
            data.frame = IRect::new(
                0,
                -EXT_DISPLAY_HEIGHT,
                TEST_WINDOW_WIDTH,
                -EXT_DISPLAY_HEIGHT + TEST_WINDOW_HEIGHT,
            );
        })
}

fn scroll_laptop_to_row(entries: &mut [DisplayEntry], virtual_index: u32) {
    let entry = entries
        .iter_mut()
        .find(|entry| entry.cg_bounds.y >= 0.0)
        .expect("laptop joins");
    let target = entry
        .layout
        .strips
        .iter()
        .position(|strip| strip.virtual_index == virtual_index)
        .expect("target virtual row exists");
    while middle_row(&entry.layout) != Some(target) {
        assert!(
            entry.layout.scroll_by(10.0),
            "scrolls to row {virtual_index}"
        );
    }
}

fn assert_laptop_switched_to_second_row(world: &mut World) {
    let after = laptop_rows(world);
    let selected: Vec<_> = after.iter().filter(|row| row.2).map(|row| row.0).collect();
    assert_eq!(selected, [1], "the second row is shown: {after:?}");
    let shown = window_origin(world, 100).expect("window 100");
    assert!(
        (0..TEST_DISPLAY_WIDTH).contains(&shown.x) && shown.y == TEST_MENUBAR_HEIGHT,
        "100 is on the laptop screen: {shown}"
    );
    let hidden = window_origin(world, 101).expect("window 101");
    assert!(
        hidden.x >= TEST_DISPLAY_WIDTH - PARKED_STRIP_SLIVER,
        "101 stays parked: {hidden}"
    );
}

#[test]
fn typing_a_letter_starts_a_search_with_it() {
    let none = KeyModifiers {
        shift: false,
        command: false,
        control: false,
        option: false,
    };
    let shift = KeyModifiers {
        shift: true,
        ..none
    };
    let mut state: Option<Search> = None;
    assert_eq!(overview_key(&mut state, 5, "G", shift), KeyAction::Query);
    assert_eq!(overview_key(&mut state, 34, "i", none), KeyAction::Query);
    let search = state.as_ref().expect("searching");
    assert_eq!(search.query, "Gi");
    assert_eq!(search.pick, SearchPick::Best, "jumps to the best match");

    let mut state: Option<Search> = None;
    assert_eq!(overview_key(&mut state, 18, "1", none), KeyAction::Query);
    assert_eq!(state.as_ref().map(|s| s.query.as_str()), Some("1"));
}

#[test]
fn overview_keys_search_edit_and_move() {
    const NONE: KeyModifiers = KeyModifiers {
        shift: false,
        command: false,
        control: false,
        option: false,
    };
    const SHIFT: KeyModifiers = KeyModifiers {
        shift: true,
        ..NONE
    };
    const CMD: KeyModifiers = KeyModifiers {
        command: true,
        ..NONE
    };
    const CTRL: KeyModifiers = KeyModifiers {
        control: true,
        ..NONE
    };
    const OPT: KeyModifiers = KeyModifiers {
        option: true,
        ..NONE
    };
    let mut state: Option<Search> = None;
    let key = |state: &mut Option<Search>, code, text, keys| overview_key(state, code, text, keys);
    // Arrows move the selection, searching or not.
    assert_eq!(
        key(&mut state, 124, "\u{F703}", NONE),
        KeyAction::Move(Direction::Right)
    );
    assert_eq!(
        key(&mut state, 126, "\u{F700}", NONE),
        KeyAction::Move(Direction::Up)
    );
    // Modified arrows don't move the selection.
    assert_eq!(key(&mut state, 123, "\u{F702}", CMD), KeyAction::None);
    assert_eq!(key(&mut state, 125, "\u{F701}", OPT), KeyAction::None);
    assert_eq!(key(&mut state, 124, "\u{F703}", SHIFT), KeyAction::None);
    // `/` starts an empty search; Tab, punctuation, shortcuts and
    // Option's symbols do nothing until then.
    assert_eq!(key(&mut state, 48, "\t", NONE), KeyAction::None);
    assert_eq!(key(&mut state, 47, ".", NONE), KeyAction::None);
    assert_eq!(key(&mut state, 0, "a", CMD), KeyAction::None);
    assert_eq!(key(&mut state, 0, "å", OPT), KeyAction::None);
    assert_eq!(key(&mut state, 44, "/", CMD), KeyAction::None);
    assert!(state.is_none());
    assert_eq!(key(&mut state, 44, "/", NONE), KeyAction::Query);
    // Deleting from an empty query is a no-op (no unnecessary search refresh).
    assert_eq!(key(&mut state, 51, "\u{7f}", NONE), KeyAction::None);
    assert_eq!(key(&mut state, 51, "\u{7f}", CMD), KeyAction::None);
    assert_eq!(key(&mut state, 51, "\u{7f}", OPT), KeyAction::None);
    assert_eq!(key(&mut state, 0, "\u{17}", CTRL), KeyAction::None);
    // Once searching, `/` is text (URLs have it).
    for text in ["g", "h", "/"] {
        assert_eq!(key(&mut state, 0, text, NONE), KeyAction::Query);
    }
    let query = |state: &Option<Search>| state.as_ref().unwrap().query.clone();
    assert_eq!(query(&state), "gh/");
    assert_eq!(
        key(&mut state, 125, "\u{F701}", NONE),
        KeyAction::Move(Direction::Down)
    );
    assert_eq!(
        key(&mut state, 99, "\u{F704}", NONE),
        KeyAction::None,
        "F5 isn't text"
    );
    assert_eq!(
        key(&mut state, 0, "a", CMD),
        KeyAction::None,
        "Cmd-A isn't text"
    );
    assert_eq!(
        key(&mut state, 48, "\t", NONE),
        KeyAction::Step { forward: true }
    );
    assert_eq!(
        key(&mut state, 48, "\t", SHIFT),
        KeyAction::Step { forward: false }
    );
    assert_eq!(key(&mut state, 48, "\t", CMD), KeyAction::None);
    assert_eq!(key(&mut state, 48, "\t", CTRL), KeyAction::None);
    assert_eq!(key(&mut state, 48, "\t", OPT), KeyAction::None);
    assert_eq!(key(&mut state, 51, "\u{7f}", NONE), KeyAction::Query);
    assert_eq!(query(&state), "gh");
    assert_eq!(key(&mut state, 51, "\u{7f}", CMD), KeyAction::Query);
    assert_eq!(query(&state), "", "Cmd-Backspace clears");

    for text in ["brave", " ", "git", "-", "hub"] {
        key(&mut state, 0, text, NONE);
    }
    assert_eq!(key(&mut state, 51, "\u{7f}", CTRL), KeyAction::Query);
    assert_eq!(query(&state), "brave git-", "Control-Backspace: a word");
    assert_eq!(key(&mut state, 51, "\u{7f}", OPT), KeyAction::Query);
    assert_eq!(query(&state), "brave git", "Option-Backspace: the symbols");
    // Layout-independent Control-W (keycode differs on non-QWERTY layouts).
    assert_eq!(key(&mut state, 6, "\u{17}", CTRL), KeyAction::Query);
    assert_eq!(query(&state), "brave ", "Control-W: a word");
    assert_eq!(key(&mut state, 13, "\u{17}", CTRL), KeyAction::Query);
    assert_eq!(query(&state), "", "and the space before the next one");
}

#[test]
fn tab_steps_through_matches_and_wraps() {
    let window = |n: u32| Match {
        display: 0,
        key: Entity::from_raw_u32(n).unwrap(),
        window_id: n.cast_signed(),
        virtual_index: Some(0),
    };
    let matches = [window(1), window(2), window(3)];
    let key = |n: u32| Some(window(n).key);
    assert_eq!(stepped(&matches, None, true), Some(window(1)));
    assert_eq!(stepped(&matches, None, false), Some(window(3)));
    assert_eq!(stepped(&matches, key(2), true), Some(window(3)));
    assert_eq!(stepped(&matches, key(3), true), Some(window(1)), "wraps");
    assert_eq!(
        stepped(&matches, key(1), false),
        Some(window(3)),
        "wraps back"
    );
    assert_eq!(
        stepped(&matches, key(9), true),
        Some(window(1)),
        "not a match"
    );
    assert_eq!(stepped(&[], key(1), true), None);
}

#[test]
fn a_pan_on_a_display_without_focus_is_kept_after_closing() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    // Six 400pt columns on a 1920pt display: the strip can scroll.
    for i in 0..6 {
        let origin = Origin::new(
            i * TEST_WINDOW_WIDTH,
            -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT,
        );
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            EXT_WORKSPACE_ID,
            200 + i,
            IRect::from_corners(origin, origin + size),
        );
    }
    let ext_x = |world: &mut World| {
        let mut windows = world.query::<(&Window, &Position)>();
        let mut xs: Vec<_> = windows
            .iter(world)
            .filter(|(window, _)| window.id() >= 200)
            .map(|(window, position)| (window.id(), position.0.x))
            .collect();
        xs.sort_unstable();
        xs
    };
    let before = Rc::new(RefCell::new((Vec::new(), 0)));
    let (record, check) = (before.clone(), before);
    harness
        .on_iteration(0, move |world, _| {
            let xs = ext_x(world);
            let dx = world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    let entry = entries
                        .iter_mut()
                        .find(|entry| entry.cg_bounds.y < 0.0)
                        .expect("external display joins");
                    let row = entry
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("a shown row");
                    entry.layout.pan_by(row, -100_000.0);
                    #[allow(clippy::cast_possible_truncation)]
                    let dx = entry.layout.pan_points(row).round() as i32;
                    write_back(&entries, &scene.strips, &windows, &mut commands, None);
                    dx
                })
                .expect("commit runs");
            assert!(dx < 0, "the strip can pan: {dx}");
            *record.borrow_mut() = (xs, dx);
        })
        .on_iteration(5, move |world, _| {
            let (before, dx) = check.borrow().clone();
            let after = ext_x(world);
            let on_screen = |x: i32| (0..=EXT_DISPLAY_WIDTH - TEST_WINDOW_WIDTH).contains(&x);
            let kept: Vec<_> = before
                .iter()
                .zip(&after)
                .filter(|((_, x), (_, y))| on_screen(*x) && on_screen(*y))
                .map(|(&(id, x), &(_, y))| (id, y - x))
                .collect();
            assert!(kept.len() >= 2, "{before:?} -> {after:?}");
            assert!(
                kept.iter().all(|&(_, moved)| moved == dx),
                "panned by {dx} and stays there: {before:?} -> {after:?}"
            );
        })
        .run(vec![tick(); 6]);
}

#[test]
fn a_pan_on_the_focused_display_is_kept_and_focus_follows_it() {
    let harness = TestHarness::new();
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    // Five 400pt columns on a 1024pt display.
    for i in 0..5 {
        let origin = Origin::new(i * TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            100 + i,
            IRect::from_corners(origin, origin + size),
        );
    }
    let strip_x = |world: &mut World| {
        let mut strips = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        strips.single(world).map(|position| position.0.x).ok()
    };
    let focused = |world: &mut World| {
        let mut windows =
            world.query_filtered::<(&Window, &Position, &Bounds), With<FocusedMarker>>();
        windows
            .single(world)
            .map(|(window, position, bounds)| (window.id(), position.0.x, bounds.0.x))
            .ok()
    };
    let before = Rc::new(RefCell::new((None, 0, None)));
    let (record, check) = (before.clone(), before);
    harness
        .on_iteration(0, move |world, _| {
            let origin = strip_x(world);
            let was_focused = focused(world);
            let dx = world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    let entry = entries.first_mut().expect("the display joins");
                    let row = entry
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("a shown row");
                    let (lo, hi) = entry.layout.pan_range(row);
                    let pan = if lo.abs() > hi.abs() { lo } else { hi };
                    entry.layout.pan_by(row, pan);
                    #[allow(clippy::cast_possible_truncation)]
                    let dx = entry.layout.pan_points(row).round() as i32;
                    write_back(&entries, &scene.strips, &windows, &mut commands, None);
                    dx
                })
                .expect("commit runs");
            assert!(dx != 0, "the strip can pan");
            *record.borrow_mut() = (origin, dx, was_focused);
        })
        .on_iteration(5, move |world, _| {
            let (origin, dx, was_focused) = *check.borrow();
            let origin = origin.expect("a shown strip");
            assert_eq!(
                strip_x(world),
                Some(origin + dx),
                "panned by {dx} from {origin} and stays there (focus was {was_focused:?})"
            );
            let (id, x, width) = focused(world).expect("a focused window");
            assert!(
                x >= 0 && x + width <= TEST_DISPLAY_WIDTH,
                "focus {id} is on screen at {x} (was {was_focused:?})"
            );
        })
        .run(vec![tick(); 6]);
}

#[test]
fn clicking_another_display_keeps_the_row_scrolled_to_on_the_focused_one() {
    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        tick(),
        tick(),
        tick(),
        tick(),
        tick(),
    ];
    dual_display_row_harness()
        .on_iteration(3, |world, _| {
            let before = laptop_rows(world);
            assert_eq!(focused_ids(world), [101], "laptop focused: {before:?}");
            assert!(
                before.contains(&(1, 1, false)),
                "100 sits on the hidden second row: {before:?}"
            );
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    scroll_laptop_to_row(&mut entries, 1);
                    let external = entries
                        .iter()
                        .position(|entry| entry.cg_bounds.y < 0.0)
                        .expect("external joins");
                    let key = entries[external]
                        .layout
                        .strips
                        .iter()
                        .flat_map(|strip| &strip.windows)
                        .find(|w| w.window_id == 200)
                        .map(|w| w.key)
                        .expect("window 200 has a card");
                    let pick = Pick {
                        display: external,
                        virtual_index: Some(0),
                        focus: Some(key),
                    };
                    write_back(
                        &entries,
                        &scene.strips,
                        &windows,
                        &mut commands,
                        Some(&pick),
                    );
                    commands.focus_entity(key, true);
                })
                .expect("commit runs");
        })
        .on_iteration(6, |world, _| {
            assert_laptop_switched_to_second_row(world);
            assert_eq!(focused_ids(world), [200], "the clicked window has focus");
            let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            let active: Vec<_> = active.iter(world).map(LayoutStrip::id).collect();
            assert_eq!(
                active,
                [EXT_WORKSPACE_ID],
                "one active row, the clicked display's"
            );
        })
        .run(commands);
}

#[test]
fn scrolling_the_focused_display_to_another_row_switches_to_it_on_close() {
    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        tick(),
        tick(),
        tick(),
        tick(),
        tick(),
    ];
    dual_display_row_harness()
        .on_iteration(3, |world, _| {
            let before = laptop_rows(world);
            assert_eq!(focused_ids(world), [101], "laptop focused: {before:?}");
            assert!(
                before.contains(&(1, 1, false)),
                "100 sits on the hidden second row: {before:?}"
            );
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    scroll_laptop_to_row(&mut entries, 1);
                    write_back(&entries, &scene.strips, &windows, &mut commands, None);
                })
                .expect("commit runs");
        })
        .on_iteration(6, |world, _| {
            assert_laptop_switched_to_second_row(world);
            assert_eq!(focused_ids(world), [100], "focus moves into the row shown");
            let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            let active: Vec<_> = active.iter(world).map(|s| s.virtual_index).collect();
            assert_eq!(active, [1], "the second row is the active one");
        })
        .run(commands);
}

#[test]
fn scrolling_a_display_without_focus_to_another_row_shows_it_on_close() {
    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        },
        tick(),
        tick(),
        tick(),
        tick(),
    ];
    dual_display_row_harness()
        .on_iteration(3, |world, _| {
            let before = laptop_rows(world);
            assert_eq!(focused_ids(world), [200], "external focused: {before:?}");
            assert!(
                before.contains(&(1, 1, false)),
                "100 sits on the hidden second row: {before:?}"
            );
            // Simulate a secondary display whose shown row still holds a parked origin.
            let mut displays = world.query::<&Display>();
            let parked = displays
                .iter(world)
                .find(|display| display.bounds().min.y >= 0)
                .map(|display| display.bounds().max - PARKED_STRIP_SLIVER)
                .expect("laptop");
            let mut strips = world.query::<(&LayoutStrip, &mut Position)>();
            for (strip, mut position) in strips.iter_mut(world) {
                if strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0 {
                    position.0 = parked;
                }
            }
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    scroll_laptop_to_row(&mut entries, 1);
                    write_back(&entries, &scene.strips, &windows, &mut commands, None);
                })
                .expect("commit runs");
        })
        .on_iteration(6, |world, _| {
            assert_laptop_switched_to_second_row(world);
            assert_eq!(
                focused_ids(world),
                [200],
                "focus stays on the external display"
            );
            let mut previous = world.query::<(&LayoutStrip, &PreviousStripPosition)>();
            let remembered: Vec<_> = previous
                .iter(world)
                .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0)
                .map(|(_, previous)| previous.origin)
                .collect();
            assert_eq!(
                remembered.len(),
                1,
                "the first row is hidden: {remembered:?}"
            );
            assert!(
                remembered[0].x <= 0 && remembered[0].y < TEST_WINDOW_HEIGHT,
                "remembered on screen, not parked: {remembered:?}"
            );
        })
        .run(commands);
}

fn two_display_window_harness() -> TestHarness {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        200,
        IRect::from_corners(ext_origin, ext_origin + size),
    );
    harness
}

#[test]
fn shown_row_with_a_parked_origin_is_placed_where_its_windows_are() {
    two_display_window_harness()
        .on_iteration(0, |world, _| {
            let mut strips = world.query::<(&LayoutStrip, &ChildOf, &mut Position)>();
            let mut displays = world.query::<&Display>();
            let parks: Vec<_> = displays
                .iter(world)
                .filter(|display| display.id() == EXT_DISPLAY_ID)
                .map(|display| display.bounds().max - PARKED_STRIP_SLIVER)
                .collect();
            let [park] = parks[..] else {
                panic!("external display: {parks:?}")
            };
            for (strip, _, mut position) in strips.iter_mut(world) {
                if strip.id() == EXT_WORKSPACE_ID {
                    position.0 = park;
                }
            }
            let frames = world
                .run_system_once(|scene: Scene| {
                    gather(&scene, None)
                        .iter()
                        .filter(|entry| entry.cg_bounds.y < 0.0)
                        .flat_map(|entry| {
                            entry
                                .layout
                                .strips
                                .iter()
                                .filter(|strip| strip.active)
                                .flat_map(|strip| strip.windows.iter().map(|w| w.layout))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                })
                .expect("scene system runs");
            let [frame] = frames[..] else {
                panic!("one window on the external row: {frames:?}")
            };
            assert_eq!(
                (frame.x, frame.y),
                (0.0, f64::from(TEST_MENUBAR_HEIGHT)),
                "placed on screen, not a screen off"
            );
        })
        .run(vec![tick()]);
}

#[test]
fn every_display_joins_the_overview() {
    two_display_window_harness()
        .on_iteration(0, |world, _| {
            let shown = world
                .run_system_once(|scene: Scene| {
                    gather(&scene, None)
                        .iter()
                        .map(|entry| {
                            let active: Vec<_> = entry
                                .layout
                                .strips
                                .iter()
                                .filter(|strip| strip.active)
                                .flat_map(|strip| strip.windows.iter().map(|w| w.window_id))
                                .collect();
                            (entry.cg_bounds.y < 0.0, active)
                        })
                        .collect::<Vec<_>>()
                })
                .expect("scene system runs");
            assert_eq!(shown.len(), 2, "both displays join: {shown:?}");
            for (external, windows) in shown {
                let expected = if external { 200 } else { 100 };
                assert_eq!(windows, [expected], "external display: {external}");
            }
        })
        .run(vec![tick()]);
}

fn scrubbing(last_sample: Option<Instant>) -> Scrub {
    Scrub {
        state: ScrubState::new(0.0, last_sample),
        prebuilt_down_travel: None,
    }
}

#[test]
fn a_quiet_scrub_times_out() {
    let now = Instant::now();
    let fresh = scrubbing(Some(now));
    assert!(!fresh.state.timed_out(now + Duration::from_millis(100)));
    assert!(
        fresh
            .state
            .timed_out(now + SCRUB_TIMEOUT + Duration::from_millis(1))
    );
    // A scrub that never got a sample (opened by a grab) is released too.
    assert!(scrubbing(None).state.timed_out(now));
}

fn prebuilt() -> Scrub {
    Scrub {
        prebuilt_down_travel: Some(0.0),
        ..scrubbing(Some(Instant::now()))
    }
}

#[test]
fn a_swipe_down_cancels_an_overview_built_on_touch_down() {
    let mut scrub = prebuilt();
    // A little jitter downwards is ignored, not cancelled.
    assert_eq!(scrub.downward_cancel(-0.01), Some(false));
    assert_eq!(scrub.downward_cancel(-0.015), Some(true));
}

#[test]
fn once_swiped_up_a_swipe_down_scrubs_instead() {
    let mut scrub = prebuilt();
    assert_eq!(scrub.downward_cancel(-0.01), Some(false));
    assert_eq!(scrub.downward_cancel(0.01), None);
    assert_eq!(scrub.downward_cancel(-0.5), None);
    // Nor does it apply to an overview opened any other way.
    assert_eq!(scrubbing(None).downward_cancel(-0.5), None);
}

#[test]
fn tick_condition_stays_idle_during_gpu_springs_and_settled_open() {
    let mut world = World::new();
    for (phase, expected) in [
        (OverviewPhase::Closed, false),
        (OverviewPhase::Opening, false),
        (OverviewPhase::Open, false),
        (OverviewPhase::Closing, false),
        (OverviewPhase::Scrubbing, true),
    ] {
        world.insert_resource(phase);
        assert_eq!(
            world
                .run_system_once(overview_tick_needed)
                .expect("run condition evaluates"),
            expected,
            "phase: {phase:?}"
        );
    }
}

#[test]
fn session_lifecycle_and_drop_own_overview_open_flag() {
    let _guard = crate::overview::OVERVIEW_OPEN_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut phase = OverviewPhase::default();
    {
        let mut session = OverviewSession::default();
        assert!(!OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(!crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));

        // Opening / Open accepts Escape and Return in the event tap.
        session.activate(&mut phase, OverviewPhase::Open, Vec::new(), Motion::Settled);
        assert_eq!(phase, OverviewPhase::Open);
        assert!(OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));

        // Touch-down prebuild at progress 0 owns scroll (`OVERVIEW_OPEN`), but
        // must NOT hijack Escape / Return until swiped up.
        session.activate(
            &mut phase,
            OverviewPhase::Scrubbing,
            Vec::new(),
            Motion::Scrub(prebuilt()),
        );
        assert!(OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(!crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));

        // Active scrub past touch-down accepts Escape / Return.
        session.activate(
            &mut phase,
            OverviewPhase::Scrubbing,
            Vec::new(),
            Motion::Scrub(scrubbing(Some(Instant::now()))),
        );
        assert!(OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));

        // While closing, scroll stays captured (`OVERVIEW_OPEN`), while Escape
        // and Return pass straight through to the newly focused app.
        phase = OverviewPhase::Closing;
        sync_tap_flags(phase, session.active.as_ref());
        assert!(OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(!crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));

        // Reopening sets `OVERVIEW_ACCEPTS_KEYS` again, and dropping
        // `OverviewSession` without `close` clears both tap flags.
        session.activate(
            &mut phase,
            OverviewPhase::Opening,
            Vec::new(),
            Motion::Settled,
        );
        assert!(OVERVIEW_OPEN.load(Ordering::Relaxed));
        assert!(crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));
    }
    assert!(!OVERVIEW_OPEN.load(Ordering::Relaxed));
    assert!(!crate::overview::OVERVIEW_ACCEPTS_KEYS.load(Ordering::Relaxed));
}

#[test]
fn demux_keeps_overview_stream_silent_on_ordinary_desktop_events() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.world().init_resource::<OverviewPhase>();
    harness.advance(Duration::from_millis(100));

    // Ordinary input and space events while closed never populate `OverviewEvent`.
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint::new(50.0, 50.0),
        modifiers: crate::platform::Modifiers::empty(),
    });
    harness.world().write_message(Event::SpaceChanged);
    harness.app.update();
    assert!(
        harness
            .world()
            .resource::<Messages<OverviewEvent>>()
            .is_empty(),
        "OverviewEvent must stay empty while closed for non-overview events"
    );

    // Once active, environment changes (`SpaceChanged`, Mission Control, display changes)
    // are forwarded onto `OverviewEvent` so the overview tears down promptly.
    *harness.world().resource_mut::<OverviewPhase>() = OverviewPhase::Open;
    harness.world().write_message(Event::SpaceChanged);
    harness
        .world()
        .write_message(Event::MissionControlShowAllWindows);
    harness.app.update();
    assert_eq!(
        harness.world().resource::<Messages<OverviewEvent>>().len(),
        2
    );
}

#[test]
fn tabbed_display_stacks_only_expose_their_active_tab_to_the_overview() {
    let mut world = World::new();
    let [w1, w2, w3, w4] = std::array::from_fn(|_| world.spawn_empty().id());
    let mut strip = LayoutStrip::new(1, 0);
    strip.append(w1);
    strip.append_tabbed_stack(&[w2, w3, w4], w3);

    let shown: Vec<Entity> = visible_windows(&strip).collect();
    assert_eq!(shown, vec![w1, w3]);

    // Switching the active tab updates the overview's single card for that column.
    assert!(strip.set_active_tab(w2));
    let shown: Vec<Entity> = visible_windows(&strip).collect();
    assert_eq!(shown, vec![w1, w2]);

    // Toggling tabbed display off exposes all three stack members vertically.
    assert_eq!(strip.toggle_tabbed_display(w2), Some(false));
    let shown: Vec<Entity> = visible_windows(&strip).collect();
    assert_eq!(shown, vec![w1, w2, w3, w4]);
}

#[test]
fn layout_change_during_opening_triggers_follow_once_open() {
    #[derive(Resource, Default)]
    struct FollowRuns(usize);

    let mut app = App::new();
    app.init_resource::<OverviewPhase>()
        .init_resource::<FollowRuns>()
        .add_systems(
            Last,
            configure_overview_follow(|mut runs: ResMut<FollowRuns>| {
                runs.0 += 1;
            }),
        );

    let w1 = app
        .world_mut()
        .spawn((
            LayoutPosition(Origin::ZERO),
            Bounds(Size::new(800, 600)),
            FocusedMarker,
        ))
        .id();
    let w2 = app
        .world_mut()
        .spawn((
            LayoutPosition(Origin::new(800, 0)),
            Bounds(Size::new(800, 600)),
        ))
        .id();
    let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    strip.append(w1);
    strip.append(w2);
    app.world_mut().spawn((strip, ActiveWorkspaceMarker));

    // 1. Changes while `Closed` are drained and do not trigger a stale follow on open.
    app.update();
    assert_eq!(app.world().resource::<FollowRuns>().0, 0);

    *app.world_mut().resource_mut::<OverviewPhase>() = OverviewPhase::Opening;
    app.update();
    *app.world_mut().resource_mut::<OverviewPhase>() = OverviewPhase::Open;
    app.update();
    assert_eq!(
        app.world().resource::<FollowRuns>().0,
        0,
        "opening without layout edits must not spuriously run overview_follow_layout"
    );

    // 2. Pressing `focus east` (`cmd - l`) or `swap` while `Opening` is still
    //    in flight (~362ms) must NOT be lost: as soon as `OverviewPhase::Open`
    //    is entered, `overview_follow_layout` must run once to catch up.
    *app.world_mut().resource_mut::<OverviewPhase>() = OverviewPhase::Opening;
    app.update();

    app.world_mut().entity_mut(w1).remove::<FocusedMarker>();
    app.world_mut().entity_mut(w2).insert(FocusedMarker);
    app.update();
    assert_eq!(
        app.world().resource::<FollowRuns>().0,
        0,
        "must wait for opening spring to finish before morphing"
    );

    *app.world_mut().resource_mut::<OverviewPhase>() = OverviewPhase::Open;
    app.update();
    assert_eq!(
        app.world().resource::<FollowRuns>().0,
        1,
        "focus/layout change during Opening must trigger follow once Open"
    );

    // Subsequent idle frames stay silent.
    app.update();
    assert_eq!(app.world().resource::<FollowRuns>().0, 1);
}

fn assert_rejected_floating_persists_across_follow(scene: &Scene) {
    // Invisible popovers (or off-Space floaters) rejected by `WindowServerInfo`
    // on open must stay excluded across follow-up relayouts (`gather_following`
    // without `info`).
    let mut ws_info = WindowServerInfo::default();
    ws_info
        .frames
        .insert(302, Rect::new(200.0, 150.0, 400.0, 400.0));
    ws_info
        .frames
        .insert(301, Rect::new(900.0, 150.0, 400.0, 400.0));
    ws_info.invisible.insert(301);
    let opened = gather(scene, Some(&ws_info));
    let followed = gather_following(scene, &opened);
    let followed_ids: Vec<i32> = followed[0]
        .layout
        .floating
        .iter()
        .map(|w| w.window_id)
        .collect();
    assert_eq!(followed_ids, [302]);
}

#[test]
fn floating_windows_gather_sorted_left_to_right_and_click_keeps_scrolled_row() {
    let config = Config::try_from(
        r#"
default_workspaces = 2

[windows.floater]
title = "Floater.*"
floating = true
"#,
    )
    .expect("config parses");
    // Spawn right-side floater (301) BEFORE left-side floater (302) to verify
    // `gather` sorts shelf thumbnails left-to-right by screen centre X.
    let harness = TestHarness::new()
        .with_config(config)
        .with_workspace_window(100, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(301, TEST_WORKSPACE_ID, |data| {
            data.title = "Floater Right".to_string();
            data.frame = IRect::new(900, 150, 1300, 550);
        })
        .with_workspace_window(302, TEST_WORKSPACE_ID, |data| {
            data.title = "Floater Left".to_string();
            data.frame = IRect::new(200, 150, 600, 550);
        });

    let commands = vec![
        tick(),
        // Focus tiled window 100, then move it to virtual row 1 (staying on row 0).
        Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
        },
        tick(),
        tick(),
        tick(),
    ];

    harness
        .on_iteration(3, |world, _| {
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    assert_eq!(entries.len(), 1);
                    let floating_ids: Vec<i32> = entries[0]
                        .layout
                        .floating
                        .iter()
                        .map(|w| w.window_id)
                        .collect();
                    assert_eq!(
                        floating_ids,
                        [302, 301],
                        "floating shelf must sort left-to-right by screen centre"
                    );
                    for strip in &entries[0].layout.strips {
                        assert!(
                            strip.windows.iter().all(|w| w.window_id < 300),
                            "floating windows must not remain inside tiled strips"
                        );
                    }

                    assert_rejected_floating_persists_across_follow(&scene);

                    // Scroll to virtual row 1 and click the left floating thumbnail (302).
                    scroll_laptop_to_row(&mut entries, 1);
                    let thumb = entries[0].layout.floating[0].overview;
                    let hit = hit_test(&entries[0].layout, thumb.x + 2.0, thumb.y + 2.0);
                    let Hit::Floating { key } = hit else {
                        panic!("expected Hit::Floating on shelf thumbnail, got {hit:?}");
                    };
                    let pick = Pick {
                        display: 0,
                        virtual_index: None,
                        focus: Some(key),
                    };
                    write_back(
                        &entries,
                        &scene.strips,
                        &windows,
                        &mut commands,
                        Some(&pick),
                    );
                    commands.focus_entity(key, true);
                })
                .expect("gather + select runs");
        })
        .on_iteration(5, |world, _| {
            let rows = laptop_rows(world);
            let selected: Vec<u32> = rows.iter().filter(|r| r.2).map(|r| r.0).collect();
            assert_eq!(
                selected,
                [1],
                "scrolled virtual row 1 is activated: {rows:?}"
            );
            assert_eq!(
                focused_ids(world),
                [302],
                "clicked floating window has focus"
            );
        })
        .run(commands);
}

#[test]
fn overview_focus_commands_leave_a_lone_floating_window_focused() {
    use crate::commands::Direction;

    let mut harness = TestHarness::new()
        .with_workspace_window(100, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(200, TEST_WORKSPACE_ID, |data| {
            data.frame = IRect::new(400, 200, 900, 600);
        });
    harness.world().init_resource::<OverviewPhase>();

    let commands = vec![
        tick(),
        // Iteration 1: float & focus window 200, open overview phase.
        tick(),
        // Iteration 2: press `focus east` while lone floating window 200 is focused in overview:
        // the overview takes it for its selection, the real focus stays.
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        // Iteration 3: so is every other window command, `focus last` included.
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ];

    harness
        .on_iteration(1, |world, _| {
            let float_entity = world
                .query::<(Entity, &Window)>()
                .iter(world)
                .find(|(_, w)| w.id() == 200)
                .map(|(e, _)| e)
                .expect("window 200");
            for (_, mut strip) in world.query::<(Entity, &mut LayoutStrip)>().iter_mut(world) {
                strip.remove(float_entity);
            }
            let prev_focused: Vec<Entity> = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .collect();
            for entity in prev_focused {
                world.entity_mut(entity).remove::<FocusedMarker>();
            }
            world
                .entity_mut(float_entity)
                .insert((Unmanaged::Floating, FocusedMarker));
            *world.resource_mut::<OverviewPhase>() = OverviewPhase::Open;
        })
        .on_iteration(2, |world, _| {
            assert_eq!(
                focused_ids(world),
                [200],
                "focus east moves the overview's selection, not the real focus"
            );
        })
        .on_iteration(3, |world, _| {
            assert_eq!(
                focused_ids(world),
                [200],
                "window commands are dropped while the overview is open"
            );
        })
        .run(commands);
}

#[test]
fn a_picked_window_out_of_view_snaps_into_view() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use bevy::ecs::lifecycle::Add;
    use bevy::ecs::observer::On;

    let harness = TestHarness::new();
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    // Five 400pt columns on a 1024pt display: the last is out of view.
    for i in 0..5 {
        let origin = Origin::new(i * TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            100 + i,
            IRect::from_corners(origin, origin + size),
        );
    }
    let x_of = |world: &mut World, id: i32| window_origin(world, id).expect("the window").x;
    // Any window or strip starting an animation after the pick.
    let animated = Arc::new(AtomicBool::new(false));
    let spy = animated.clone();
    let commands = vec![tick(); 2];
    harness
        .on_iteration(0, move |world, _| {
            let x = x_of(world, 104);
            assert!(
                x + TEST_WINDOW_WIDTH > TEST_DISPLAY_WIDTH,
                "out of view: {x}"
            );
            let spy = spy.clone();
            world.add_observer(move |_: On<Add<RepositionMarker>>| {
                spy.store(true, Ordering::Relaxed);
            });
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let entries = gather(&scene, None);
                    let entry = &entries[0];
                    let row = entry
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("a shown row");
                    let key = entry.layout.strips[row]
                        .windows
                        .iter()
                        .find(|w| w.window_id == 104)
                        .map(|w| w.key)
                        .expect("window 104 has a card");
                    let pick = Pick {
                        display: 0,
                        virtual_index: Some(entry.layout.strips[row].virtual_index),
                        focus: Some(key),
                    };
                    // As `select_hit` does it.
                    write_back(
                        &entries,
                        &scene.strips,
                        &windows,
                        &mut commands,
                        Some(&pick),
                    );
                    commands.focus_entity(key, true);
                })
                .expect("commit runs");
        })
        .on_iteration(1, move |world, _| {
            let x = x_of(world, 104);
            assert!(
                (0..=TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH).contains(&x),
                "in view: {x}"
            );
            assert!(
                !animated.load(Ordering::Relaxed),
                "got there at once, not by an animation"
            );
        })
        .run(commands);
}

#[test]
fn window_commands_wait_for_the_overview_to_start_closing() {
    use std::sync::{Arc, Mutex};

    use crate::commands::{Direction as Compass, ResizeDirection};

    type Frames = Vec<(i32, bevy::math::IVec2, bevy::math::IVec2)>;
    let frames = |world: &mut World| -> Frames {
        let mut windows = world.query::<(&Window, &Position, &Bounds)>();
        let mut frames: Frames = windows
            .iter(world)
            .map(|(window, position, bounds)| (window.id(), position.0, bounds.0))
            .collect();
        frames.sort_unstable_by_key(|frame| frame.0);
        frames
    };
    let window = |op| Event::Command {
        command: Command::Window(op),
    };
    let commands = vec![
        tick(),
        window(Operation::Center),
        window(Operation::Resize(ResizeDirection::Grow)),
        window(Operation::Swap(Compass::West)),
        window(Operation::Focus(Compass::West)),
        tick(),
        window(Operation::Resize(ResizeDirection::Grow)),
    ];
    let before = Arc::new(Mutex::new(None));
    let (record, check) = (before.clone(), before);
    let closing = Arc::new(Mutex::new(Vec::new()));
    let (record_closing, check_closing) = (closing.clone(), closing);
    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, move |world, _| {
            *record.lock().unwrap() = Some((frames(world), focused_ids(world)));
            // Open as far as the command handlers can tell (the harness
            // has no overview panel to show).
            world.insert_resource(OverviewPhase::Open);
        })
        .on_iteration(4, move |world, _| {
            let before = check.lock().unwrap().clone().expect("recorded");
            assert_eq!(
                (frames(world), focused_ids(world)),
                before,
                "nothing behind the open overview moved"
            );
            world.insert_resource(OverviewPhase::Closing);
        })
        .on_iteration(5, move |world, _| {
            *record_closing.lock().unwrap() = frames(world);
        })
        .on_iteration(6, move |world, _| {
            let closing = check_closing.lock().unwrap().clone();
            assert_ne!(frames(world), closing, "resize works while closing");
        })
        .run(commands);
}

#[test]
fn mouse_display_commands_respect_overview_keyboard_ownership() {
    let move_mouse = || Event::Command {
        command: Command::Mouse(MouseMove::ToDisplay(EXT_DISPLAY_ID)),
    };
    dual_display_row_harness()
        .on_iteration(0, |world, _| {
            world.insert_resource(OverviewPhase::Open);
        })
        .on_iteration(1, |world, state| {
            assert!(!focused_ids(world).contains(&200));
            assert!(state.cursor_position().y >= 0);
            world.insert_resource(OverviewSession {
                active: Some(ActiveSession {
                    displays: Vec::new(),
                    motion: Motion::Scrub(prebuilt()),
                    fit_all: false,
                    committed: false,
                    search: None,
                    selection: None,
                    pending_reveal: PendingReveal::None,
                }),
                relinquished_input: false,
            });
            world.insert_resource(OverviewPhase::Scrubbing);
        })
        .on_iteration(2, |world, state| {
            assert_eq!(focused_ids(world), [200]);
            assert!(state.cursor_position().y < 0);
        })
        .run(vec![tick(), move_mouse(), move_mouse()]);
}

#[test]
fn a_picked_window_with_auto_center_centres_without_manual_offset() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use bevy::ecs::lifecycle::Add;
    use bevy::ecs::observer::On;

    let config = Config::try_from("[options]\nauto_center = true\n").expect("config");
    let harness = TestHarness::new().with_config(config);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    for i in 0..5 {
        let origin = Origin::new(i * TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            100 + i,
            IRect::from_corners(origin, origin + size),
        );
    }
    let x_of = |world: &mut World, id: i32| window_origin(world, id).expect("the window").x;
    let animated = Arc::new(AtomicBool::new(false));
    let spy = animated.clone();
    harness
        .on_iteration(0, move |world, _| {
            let spy = spy.clone();
            world.add_observer(move |_: On<Add<RepositionMarker>>| {
                spy.store(true, Ordering::Relaxed);
            });
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let entries = gather(&scene, None);
                    let entry = &entries[0];
                    let row = entry
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("a shown row");
                    let key = entry.layout.strips[row]
                        .windows
                        .iter()
                        .find(|w| w.window_id == 104)
                        .map(|w| w.key)
                        .expect("window 104 has a card");
                    let pick = Pick {
                        display: 0,
                        virtual_index: Some(entry.layout.strips[row].virtual_index),
                        focus: Some(key),
                    };
                    write_back(
                        &entries,
                        &scene.strips,
                        &windows,
                        &mut commands,
                        Some(&pick),
                    );
                    commands.focus_entity(key, true);
                })
                .expect("commit runs");
        })
        .on_iteration(1, move |world, _| {
            let expected_x = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;
            assert_eq!(x_of(world, 104), expected_x, "centred on display");
            assert!(
                !animated.load(Ordering::Relaxed),
                "snapped to centre without animation"
            );
            let mut manual = world.query::<&ManualStripOffset>();
            assert_eq!(
                manual.iter(world).count(),
                0,
                "unpanned pick must not leave ManualStripOffset suppressing auto_center"
            );
        })
        .run(vec![tick(); 2]);
}

#[test]
fn same_frame_close_suppresses_window_commands_until_next_frame() {
    use crate::commands::Direction as Compass;

    let commands = vec![
        tick(),
        // Iteration 1: overview relinquishes input in this frame while Focus(East)
        // is also queued; WindowCommands must stay suppressed for the rest of the frame.
        Event::Command {
            command: Command::Window(Operation::Focus(Compass::East)),
        },
        // Iteration 2: `Last` cleared `relinquished_input`, so Focus(East) runs
        // normally while `OverviewPhase::Closing`.
        Event::Command {
            command: Command::Window(Operation::Focus(Compass::East)),
        },
    ];
    let focused_at_0 = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (record, check) = (focused_at_0.clone(), focused_at_0);
    let mut harness = TestHarness::new().with_windows(3);
    register_overview(&mut harness.app);
    harness
        .on_iteration(0, move |world, _| {
            let initial = focused_ids(world);
            assert_eq!(initial, [0]);
            *record.lock().unwrap() = initial;
            // Simulate `overview_handler` transitioning Open -> Closing in `OverviewInput`.
            world.insert_resource(OverviewPhase::Closing);
            world.insert_resource(OverviewSession {
                active: None,
                relinquished_input: true,
            });
        })
        .on_iteration(1, move |world, _| {
            assert_eq!(
                focused_ids(world),
                *check.lock().unwrap(),
                "Focus(East) must not double-dispatch in the same frame overview closed"
            );
            assert!(
                !world.resource::<OverviewSession>().relinquished_input,
                "Last must clear relinquished_input after the closing frame"
            );
        })
        .on_iteration(2, move |world, _| {
            assert_eq!(
                focused_ids(world),
                [1],
                "focus command succeeds on the following closing frame"
            );
        })
        .run(commands);
}

#[test]
fn retain_live_search_labels_keeps_surviving_entries_and_drops_closed_ones() {
    let e1 = Entity::from_raw_u32(1).unwrap();
    let e2 = Entity::from_raw_u32(2).unwrap();
    let layout = layout_display(
        (1600.0, 1000.0),
        &[StripInput {
            virtual_index: 0,
            active: true,
            windows: vec![WindowInput {
                key: e1,
                window_id: 10,
                layout_frame: Rect::new(0.0, 0.0, 800.0, 900.0),
                real_frame: None,
                focused: true,
            }],
        }],
        &[FloatingInput {
            key: e2,
            window_id: 20,
            frame: Rect::new(100.0, 100.0, 400.0, 300.0),
            focused: false,
        }],
        1.0,
        &Metrics::default(),
    );
    let displays = vec![DisplayEntry {
        display_id: 1,
        cg_bounds: Rect::new(0.0, 0.0, 1600.0, 1000.0),
        layout,
        other_layout: None,
        strips: Vec::new(),
        origins: Vec::new(),
        parked: bevy::math::IVec2::ZERO,
        rejected_floating: Arc::default(),
    }];
    let mut search = Search::default();
    search.labels.insert(
        10,
        SearchLabel {
            title: "".into(),
            app: "HungApp".into(),
        },
    );
    search.labels.insert(
        20,
        SearchLabel {
            title: "Float".into(),
            app: "FloatApp".into(),
        },
    );
    search.labels.insert(
        99,
        SearchLabel {
            title: "Closed".into(),
            app: "Gone".into(),
        },
    );
    retain_live_search_labels(&mut search, &displays);
    assert!(search.labels.contains_key(&10));
    assert!(search.labels.contains_key(&20));
    assert!(!search.labels.contains_key(&99));
}

#[test]
fn floating_fallback_prefers_floating_displays_active_row() {
    let e = |n| Entity::from_raw_u32(n).unwrap();
    let win = |n: u32, x: f64| WindowInput {
        key: e(n),
        window_id: n.cast_signed(),
        layout_frame: Rect::new(x, 0.0, 600.0, 800.0),
        real_frame: None,
        focused: false,
    };
    let entry = |display_id: u32, x_off: f64, strips: Vec<StripInput<Entity>>| DisplayEntry {
        display_id,
        cg_bounds: Rect::new(x_off, 0.0, 1600.0, 1000.0),
        layout: layout_display((1600.0, 1000.0), &strips, &[], 1.0, &Metrics::default()),
        other_layout: None,
        strips: Vec::new(),
        origins: Vec::new(),
        parked: bevy::math::IVec2::ZERO,
        rejected_floating: Arc::default(),
    };
    let displays = vec![
        entry(
            1,
            0.0,
            vec![StripInput {
                virtual_index: 0,
                active: true,
                windows: vec![win(1, 0.0)],
            }],
        ),
        entry(
            2,
            1600.0,
            vec![
                StripInput {
                    virtual_index: 0,
                    active: false,
                    windows: vec![win(2, 0.0)],
                },
                StripInput {
                    virtual_index: 1,
                    active: true,
                    windows: vec![win(3, 0.0)],
                },
            ],
        ),
    ];
    let picked = fallback_tiled_selection(
        &displays,
        Some(1),
        OverviewMove::Step(Direction::Right),
        |_| true,
    )
    .expect("a tiled window");
    assert_eq!(picked.display, 1);
    assert_eq!(picked.window_id, 3);
    assert_eq!(picked.virtual_index, Some(1));

    // Virtual First / Last from a floating window land on the first / last row of that display.
    let top_row = fallback_tiled_selection(&displays, Some(1), OverviewMove::StripFirst, |_| true)
        .expect("first row");
    assert_eq!(top_row.display, 1);
    assert_eq!(top_row.window_id, 2);
    assert_eq!(top_row.virtual_index, Some(0));

    let bottom_row =
        fallback_tiled_selection(&displays, Some(1), OverviewMove::StripLast, |_| true)
            .expect("last row");
    assert_eq!(bottom_row.display, 1);
    assert_eq!(bottom_row.window_id, 3);
    assert_eq!(bottom_row.virtual_index, Some(1));
}

#[test]
fn keyboard_centering_is_preview_only_on_toggle_close_and_clean_on_return() {
    let harness = TestHarness::new();
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    // Five 400pt columns on a 1024pt display: column 0 is at x=0, column 4 is off-screen right.
    for i in 0..5 {
        let origin = Origin::new(i * TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            100 + i,
            IRect::from_corners(origin, origin + size),
        );
    }
    let x_of = |world: &mut World, id: i32| window_origin(world, id).expect("the window").x;
    harness
        .on_iteration(0, move |world, _| {
            let initial_x = x_of(world, 100);
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    let row = entries[0]
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("shown row");
                    let key_last = entries[0].layout.strips[row]
                        .windows
                        .iter()
                        .find(|w| w.window_id == 104)
                        .map(|w| w.key)
                        .expect("window 104");
                    // Keyboard selection visually centres window 104, leaving committed pan 0.
                    assert!(entries[0].layout.center_window(&key_last));
                    assert_eq!(entries[0].layout.strips[row].pan, 0.0);
                    assert!(entries[0].layout.strips[row].view_pan.is_some());

                    // Toggle-close (`pick: None`) must NOT write back keyboard preview pan.
                    let result = write_back(&entries, &scene.strips, &windows, &mut commands, None);
                    assert!(!result.wrote, "toggle-close ignores keyboard preview pan");
                    assert!(!result.focused);
                })
                .expect("toggle-close check runs");
            assert_eq!(x_of(world, 100), initial_x);
        })
        .on_iteration(1, move |world, _| {
            assert_eq!(
                focused_ids(world),
                [100],
                "toggle-close kept original focus"
            );
            // Now simulate pressing Return on keyboard-centred window 104.
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    let row = entries[0]
                        .layout
                        .strips
                        .iter()
                        .position(|strip| strip.active)
                        .expect("shown row");
                    let key_last = entries[0].layout.strips[row]
                        .windows
                        .iter()
                        .find(|w| w.window_id == 104)
                        .map(|w| w.key)
                        .expect("window 104");
                    assert!(entries[0].layout.center_window(&key_last));
                    let pick = Pick {
                        display: 0,
                        virtual_index: Some(entries[0].layout.strips[row].virtual_index),
                        focus: Some(key_last),
                    };
                    write_back(
                        &entries,
                        &scene.strips,
                        &windows,
                        &mut commands,
                        Some(&pick),
                    );
                    commands.focus_entity(key_last, true);
                })
                .expect("accept check runs");
        })
        .on_iteration(2, move |world, _| {
            assert_eq!(focused_ids(world), [104], "Return focused window 104");
            // With auto_center off, window 104 lands flush against the right edge of the display,
            // and no spurious ManualStripOffset is attached.
            assert_eq!(x_of(world, 104), TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH);
            let mut manual = world.query::<&ManualStripOffset>();
            assert_eq!(
                manual.iter(world).count(),
                0,
                "keyboard centering + Return must not attach ManualStripOffset"
            );
        })
        .run(vec![tick(); 3]);
}

#[test]
fn keyboard_row_jump_is_preview_only_on_toggle_close() {
    use crate::commands::Direction as Compass;

    let commands = vec![
        tick(),
        // Put window 100 onto row 1 while keeping focus on row 0 (window 101).
        Event::Command {
            command: Command::Window(Operation::VirtualMove(Compass::South, MoveFocus::Stay)),
        },
        tick(),
        tick(),
    ];
    dual_display_row_harness()
        .on_iteration(2, |world, _| {
            world
                .run_system_once(|scene: Scene, windows: Windows, mut commands: Commands| {
                    let mut entries = gather(&scene, None);
                    let laptop = entries
                        .iter_mut()
                        .find(|entry| entry.cg_bounds.y >= 0.0)
                        .expect("laptop display");
                    assert_eq!(middle_row(&laptop.layout), Some(0));
                    let row1_key = laptop.layout.strips[1].windows[0].key;
                    assert!(laptop.layout.center_window(&row1_key));
                    assert_eq!(shown_middle_row(&laptop.layout), Some(1));
                    assert_eq!(
                        middle_row(&laptop.layout),
                        Some(0),
                        "committed scroll stays on row 0"
                    );

                    let result = write_back(&entries, &scene.strips, &windows, &mut commands, None);
                    assert!(
                        !result.wrote && !result.focused,
                        "toggle-close ignores keyboard preview row scroll"
                    );
                })
                .expect("row jump toggle-close runs");
        })
        .on_iteration(3, |world, _| {
            let rows = laptop_rows(world);
            let selected: Vec<u32> = rows.iter().filter(|r| r.2).map(|r| r.0).collect();
            assert_eq!(selected, [0], "laptop stays on virtual row 0: {rows:?}");
        })
        .run(commands);
}

#[test]
fn first_and_last_commands_route_as_overview_selection_moves() {
    use crate::commands::Direction as Compass;

    for op in [
        Operation::Focus(Compass::First),
        Operation::Focus(Compass::Last),
        Operation::Virtual(Compass::First),
        Operation::Virtual(Compass::Last),
        Operation::VirtualMove(Compass::South, MoveFocus::Follow),
        Operation::VirtualMoveNumber(1, MoveFocus::Stay),
        Operation::Swap(Compass::East),
        Operation::ToNextDisplay(MoveFocus::Follow),
        Operation::ToDisplay(2, MoveFocus::Stay),
    ] {
        assert!(
            Event::Command {
                command: Command::Window(op.clone()),
            }
            .is_overview_command(),
            "{op:?} must route to overview"
        );
    }
    for op in [
        Operation::Focus(Compass::Nth(0)),
        Operation::Virtual(Compass::Nth(0)),
        Operation::VirtualNumber(0),
        Operation::Center,
    ] {
        assert!(
            !Event::Command {
                command: Command::Window(op.clone()),
            }
            .is_overview_command(),
            "{op:?} must not route to overview"
        );
    }
}

#[test]
fn zoom_swipe_routing_follows_two_stage_detent_rules() {
    // From Normal: swiping up enters ZoomScrub (0 -> 1) only when zoom-out is available.
    assert_eq!(zoom_swipe_start(false, true, 0.05), Some(0.0));
    assert_eq!(zoom_swipe_start(false, false, 0.05), None);
    // From Normal: swiping down closes instead of zooming.
    assert_eq!(zoom_swipe_start(false, true, -0.05), None);
    // From Fit-All: swiping down returns to Normal (1 -> 0); swiping up rubber-bands at 1.0.
    assert_eq!(zoom_swipe_start(true, true, -0.05), Some(1.0));
    assert_eq!(zoom_swipe_start(true, true, 0.05), Some(1.0));
}

#[test]
fn display_entry_stage_swap_preserves_committed_pan_in_display_points() {
    let e = |n| Entity::from_raw_u32(n).unwrap();
    let strips = vec![StripInput {
        virtual_index: 0,
        active: true,
        windows: (0..6)
            .map(|i| WindowInput {
                key: e(i + 1),
                window_id: (i + 1).cast_signed(),
                layout_frame: Rect::new(f64::from(i) * 800.0, 0.0, 800.0, 900.0),
                real_frame: None,
                focused: i == 0,
            })
            .collect(),
    }];
    let metrics = Metrics::default();
    let normal = layout_display((1600.0, 1000.0), &strips, &[], 1.0, &metrics);
    let fit = layout_display_fit((1600.0, 1000.0), &strips, &[], &normal, &metrics)
        .expect("wide strip needs fit-all");
    let mut entry = DisplayEntry {
        display_id: 1,
        cg_bounds: Rect::new(0.0, 0.0, 1600.0, 1000.0),
        layout: normal,
        other_layout: Some(fit),
        strips: Vec::new(),
        origins: Vec::new(),
        parked: bevy::math::IVec2::ZERO,
        rejected_floating: Arc::default(),
    };

    // Pan in Normal by 250 display points, swap to Fit-All, then swap back.
    assert!(entry.layout.pan_by(0, -250.0 * entry.layout.scale));
    let expected_pan_points = entry.layout.pan_points(0);
    assert!((expected_pan_points + 250.0).abs() < 1e-6);

    entry.swap_stage();
    assert!(entry.layout.fit_all);
    assert!((entry.layout.pan_points(0) - expected_pan_points).abs() < 1e-6);

    // Stage layouts always expose (normal, fit) in the same order regardless of active stage.
    let (norm_ref, fit_ref) = entry.stage_layouts(true);
    assert!(!norm_ref.fit_all && fit_ref.fit_all);

    entry.swap_stage();
    assert!(!entry.layout.fit_all);
    assert!((entry.layout.pan_points(0) - expected_pan_points).abs() < 1e-6);
}

#[test]
fn zoom_scrub_timeout_matches_scrub_timeout_budget() {
    let fresh = Motion::ZoomScrub(ZoomScrub {
        state: ScrubState::new(0.5, Some(Instant::now())),
        open_from: 1.0,
    });
    assert!(!fresh.is_timed_out(Instant::now()));

    let stale = Motion::ZoomScrub(ZoomScrub {
        state: ScrubState::new(
            0.5,
            Instant::now().checked_sub(SCRUB_TIMEOUT + Duration::from_millis(10)),
        ),
        open_from: 1.0,
    });
    assert!(stale.is_timed_out(Instant::now()));
}

#[test]
fn gather_builds_fit_all_alternate_only_when_display_overflows_normal() {
    let mut harness = TestHarness::new().with_windows(8);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    let mut entries = harness
        .world()
        .run_system_once(|scene: Scene| gather(&scene, None))
        .expect("gather runs");
    assert_eq!(entries.len(), 1);
    let fit = entries[0]
        .other_layout
        .as_ref()
        .expect("8-window strip must have a fit-all layout");
    assert!(fit.fit_all);
    assert!(fit.scale < entries[0].layout.scale);
    assert!(crate::overview::fits_in_view(fit));

    // A 1-window display already fits in Normal, so no fit-all alternate is built.
    let mut small = TestHarness::new().with_windows(1);
    small.run(vec![Event::MenuOpened { window_id: 0 }]);
    let small_entries = small
        .world()
        .run_system_once(|scene: Scene| gather(&scene, None))
        .expect("gather runs");
    assert!(
        small_entries[0].other_layout.is_none(),
        "single-window strip already fits in normal overview"
    );
    // Keep clippy happy on `mut entries` by exercising `swap_stage`.
    entries[0].swap_stage();
    assert!(entries[0].layout.fit_all);
}

#[test]
fn overview_command_action_cycles_closed_normal_fit_all_closed() {
    use OverviewCommandAction as Action;

    // Closed always opens into Normal.
    assert_eq!(
        overview_command_action(OverviewPhase::Closed, false, false, false),
        Action::Open
    );

    // Open in Normal advances to Fit-All when zoom-out is available, else closes.
    assert_eq!(
        overview_command_action(OverviewPhase::Open, false, true, false),
        Action::ZoomFitAll
    );
    assert_eq!(
        overview_command_action(OverviewPhase::Open, false, false, false),
        Action::Close
    );

    // Open in Fit-All closes straight to desktop (3rd press).
    assert_eq!(
        overview_command_action(OverviewPhase::Open, true, true, false),
        Action::Close
    );

    // Fast double-tap while Opening into Normal advances straight to Fit-All
    // when zoom-out is available, and closes when everything already fits.
    assert_eq!(
        overview_command_action(OverviewPhase::Opening, false, true, false),
        Action::ZoomFitAll
    );
    assert_eq!(
        overview_command_action(OverviewPhase::Opening, false, false, false),
        Action::Close
    );
    // Pressing a 3rd time mid-zoom into Fit-All closes straight to desktop.
    assert_eq!(
        overview_command_action(OverviewPhase::Opening, true, true, false),
        Action::Close
    );

    // Closing reverses back to open unless already committed to a pick/pan.
    assert_eq!(
        overview_command_action(OverviewPhase::Closing, false, true, false),
        Action::Reopen
    );
    assert_eq!(
        overview_command_action(OverviewPhase::Closing, true, true, false),
        Action::Reopen
    );
    assert_eq!(
        overview_command_action(OverviewPhase::Closing, false, true, true),
        Action::Ignore
    );

    // Scrubbing closes regardless of stage.
    assert_eq!(
        overview_command_action(OverviewPhase::Scrubbing, false, true, false),
        Action::Close
    );
    assert_eq!(
        overview_command_action(OverviewPhase::Scrubbing, true, true, false),
        Action::Close
    );
}

#[test]
fn current_zoom_progress_preserves_open_from_for_mid_open_double_tap() {
    let make_session = |motion| ActiveSession {
        displays: Vec::new(),
        motion,
        fit_all: true,
        committed: false,
        search: None,
        selection: None,
        pending_reveal: PendingReveal::None,
    };

    // Settled and regular open springs report no zoom progress.
    assert_eq!(make_session(Motion::Settled).current_zoom_progress(), None);
    assert_eq!(
        make_session(Motion::Spring {
            spring: Spring::new(0.0, 1.0, 0.0, SPRING_RESPONSE),
            started_at: Instant::now(),
            generation: 1,
        })
        .current_zoom_progress(),
        None
    );

    // ZoomScrub preserves the open_from it inherited (1.0 from Settled, or
    // < 1.0 when grabbing an in-flight mid-open ZoomSpring).
    let scrub = make_session(Motion::ZoomScrub(ZoomScrub {
        state: ScrubState::new(0.35, None),
        open_from: 0.6,
    }));
    assert_eq!(scrub.current_zoom_progress(), Some((0.35, 0.6)));

    // Mid-open double-tap ZoomSpring keeps its open_from so snapshot_zoom
    // captures the exact pixel frame if interrupted to close.
    let double_tap = make_session(Motion::ZoomSpring {
        spring: Spring::new(0.0, 1.0, 0.0, SPRING_RESPONSE),
        started_at: Instant::now(),
        generation: 2,
        open_from: 0.4,
    });
    let (zoom_t, open_from) = double_tap
        .current_zoom_progress()
        .expect("ZoomSpring reports progress");
    assert!((0.0..=1.05).contains(&zoom_t));
    assert!((open_from - 0.4).abs() < 1e-9);
}

#[test]
fn overview_command_zoom_routes_overflowing_vs_fitting_sessions_and_keeps_search() {
    let mut big = TestHarness::new().with_windows(8);
    big.run(vec![Event::MenuOpened { window_id: 0 }]);
    let big_entries = big
        .world()
        .run_system_once(|scene: Scene| gather(&scene, None))
        .expect("gather runs");
    let mut big_session = ActiveSession {
        displays: big_entries,
        motion: Motion::Settled,
        fit_all: false,
        committed: false,
        search: Some(Search {
            query: "term".to_owned(),
            ..Search::default()
        }),
        selection: None,
        pending_reveal: PendingReveal::None,
    };
    assert!(big_session.can_zoom_out());
    assert_eq!(
        overview_command_action(
            OverviewPhase::Open,
            big_session.fit_all,
            big_session.can_zoom_out(),
            big_session.committed,
        ),
        OverviewCommandAction::ZoomFitAll
    );

    // Entering Fit-All swaps layouts while keeping the active search intact,
    // and the next press closes straight to desktop.
    for entry in &mut big_session.displays {
        entry.swap_stage();
    }
    big_session.fit_all = true;
    assert_eq!(
        big_session.search.as_ref().map(|s| s.query.as_str()),
        Some("term")
    );
    assert_eq!(
        overview_command_action(
            OverviewPhase::Open,
            big_session.fit_all,
            big_session.can_zoom_out(),
            big_session.committed,
        ),
        OverviewCommandAction::Close
    );

    // A 1-window session already fits in Normal, so the 2nd press closes.
    let mut small = TestHarness::new().with_windows(1);
    small.run(vec![Event::MenuOpened { window_id: 0 }]);
    let small_entries = small
        .world()
        .run_system_once(|scene: Scene| gather(&scene, None))
        .expect("gather runs");
    let small_session = ActiveSession {
        displays: small_entries,
        motion: Motion::Settled,
        fit_all: false,
        committed: false,
        search: None,
        selection: None,
        pending_reveal: PendingReveal::None,
    };
    assert!(!small_session.can_zoom_out());
    assert_eq!(
        overview_command_action(
            OverviewPhase::Open,
            small_session.fit_all,
            small_session.can_zoom_out(),
            small_session.committed,
        ),
        OverviewCommandAction::Close
    );
}

#[test]
fn prepare_other_stage_clears_stale_preview_offsets_and_closing_fit_all_keeps_active_row() {
    use crate::overview::{
        Metrics, Rect, StripInput, WindowInput, layout_display, layout_display_fit,
    };

    let strips: Vec<_> = (0..5)
        .map(|row| StripInput {
            virtual_index: row,
            active: row == 0,
            windows: vec![WindowInput {
                key: Entity::from_raw_u32(row + 1).unwrap(),
                window_id: (row + 1).cast_signed(),
                layout_frame: Rect::new(0.0, 0.0, 800.0, 900.0),
                real_frame: None,
                focused: row == 0,
            }],
        })
        .collect();
    let metrics = Metrics::default();
    let normal = layout_display((1600.0, 1000.0), &strips, &[], 1.0, &metrics);
    let mut fit = layout_display_fit((1600.0, 1000.0), &strips, &[], &normal, &metrics)
        .expect("5 rows produce fit-all");
    // Closing Fit-All without a pick must close into the active row (0), not geometric middle (2).
    assert_eq!(close_rows(&fit, None), (Some(0), Some(0)));

    // Stale preview offsets on `other_layout` must be cleared by `prepare_other_stage`
    // before a ZoomScrub begins, not deferred until `swap_stage`.
    fit.view_scroll = Some(120.0);
    fit.strips[0].view_pan = Some(-80.0);
    let mut entry = DisplayEntry {
        display_id: 1,
        cg_bounds: Rect::new(0.0, 0.0, 1600.0, 1000.0),
        layout: normal,
        other_layout: Some(fit),
        strips: Vec::new(),
        origins: Vec::new(),
        parked: bevy::math::IVec2::ZERO,
        rejected_floating: Arc::default(),
    };
    entry.prepare_other_stage();
    let other = entry.other_layout.as_ref().unwrap();
    assert_eq!(other.view_scroll, None);
    assert_eq!(other.strips[0].view_pan, None);
}

#[test]
fn layout_changes_while_overview_open_snap_immediately_without_reverting_resizes() {
    use crate::ecs::ResizeMarker;
    use std::time::Duration;

    let config = crate::config::Config::try_from(
        "[options]\nanimation_speed = 8.0\nvirtual_workspace_animations = true\n",
    )
    .expect("valid test config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    // Let initial startup layout settle completely.
    harness.advance(Duration::from_secs(2));

    let window_state = |world: &mut World, id: i32| {
        let mut query = world.query::<(
            &Window,
            &Position,
            &Bounds,
            Has<RepositionMarker>,
            Has<ResizeMarker>,
        )>();
        let (window, pos, bounds, moving, resizing) = query
            .iter(world)
            .find(|(w, ..)| w.id() == id)
            .expect("window exists");
        (window.frame(), pos.0, bounds.0, moving, resizing)
    };

    let (frame0_before, ..) = window_state(harness.world(), 0);
    let (frame1_before, ..) = window_state(harness.world(), 1);
    assert!(frame0_before.min.x < frame1_before.min.x);

    // With the overview open, swapping and resizing must snap directly to the
    // final real frame instead of easing over dozens of AX writes, and the
    // resize verifier on the next frame must confirm (not revert) the resize.
    harness.world().insert_resource(OverviewPhase::Open);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Swap(0, 1),
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.7,
            },
        ]),
    });
    // Two single frames: enough for layout -> snap -> commit -> resize verify,
    // far too short for animation_speed = 8.0 easing to finish.
    harness.app.update();
    harness.app.update();

    let (frame0_after, pos0, bounds0, moving0, resizing0) = window_state(harness.world(), 0);
    let (frame1_after, pos1, bounds1, moving1, resizing1) = window_state(harness.world(), 1);
    let expected_width = crate::util::round_px(f64::from(TEST_DISPLAY_WIDTH) * 0.7);
    assert!(!moving0 && !resizing0, "window 0 must finish in one step");
    assert!(!moving1 && !resizing1, "window 1 must finish in one step");
    assert_eq!(frame0_after.min, pos0);
    assert_eq!(frame1_after.min, pos1);
    assert_eq!(frame0_after.size(), bounds0);
    assert_eq!(frame1_after.size(), bounds1);
    assert_eq!(bounds0.x, expected_width);
    assert!(
        frame1_after.min.x < frame0_after.min.x,
        "swapped windows must already be at their swapped origins"
    );

    // Closing the overview restores normal easing on subsequent layout changes.
    harness.world().insert_resource(OverviewPhase::Closed);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetWidth {
            window: 0,
            ratio: 0.3,
        }]),
    });
    harness.app.update();

    let (_, _, bounds0_mid, _, resizing0_mid) = window_state(harness.world(), 0);
    let target_small = crate::util::round_px(f64::from(TEST_DISPLAY_WIDTH) * 0.3);
    assert!(
        resizing0_mid && bounds0_mid.x > target_small && bounds0_mid.x < expected_width,
        "once closed, resizes must ease smoothly again (got width {}, target {target_small})",
        bounds0_mid.x
    );
}

fn plan_rearrange_in(
    world: &mut World,
    command: OverviewCommand,
    target_window_id: i32,
) -> Option<RearrangePlan> {
    world
        .run_system_once(move |scene: Scene, windows: Windows| {
            let entries = gather(&scene, None);
            let (_, target_entity) = windows.find(target_window_id)?;
            plan_overview_rearrange(
                &command,
                target_entity,
                &entries,
                &scene.strips,
                &windows,
                &scene.config,
            )
        })
        .expect("rearrange planner system ran")
}

fn strip_window_ids(world: &mut World, space: u64, virtual_index: u32) -> Vec<i32> {
    let mut strips = world.query::<&LayoutStrip>();
    let Some(strip) = strips
        .iter(world)
        .find(|strip| strip.id() == space && strip.virtual_index == virtual_index)
    else {
        return Vec::new();
    };
    let entities: Vec<Entity> = strip.window_iter().collect();
    entities
        .into_iter()
        .filter_map(|entity| world.get::<Window>(entity).map(|window| window.id()))
        .collect()
}

fn entity_for_window(world: &mut World, window_id: i32) -> Entity {
    let mut windows = world.query::<(Entity, &Window)>();
    windows
        .iter(world)
        .find_map(|(entity, window)| (window.id() == window_id).then_some(entity))
        .expect("window entity exists")
}

#[test]
fn overview_rearrange_virtual_moves_follow_and_stay_without_switching_active_row() {
    use crate::commands::Direction as Compass;
    use crate::overview::VirtualMoveTarget;
    use std::time::Duration;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_secs(1));
    harness.world().insert_resource(OverviewPhase::Open);

    let entity0 = entity_for_window(harness.world(), 0);
    let entity1 = entity_for_window(harness.world(), 1);

    // Follow: moving window 1 south creates row 1, keeps active workspace on
    // row 0, and follows window 1 with selection + centering.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Direction(Compass::South),
            follow: true,
        },
        1,
    )
    .expect("moving window 1 south from 2-window row creates row 1");
    assert_eq!(plan.next_selection, entity1);
    assert!(plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0), [0]);
    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 1), [1]);
    assert_eq!(
        laptop_rows(harness.world()),
        vec![(0, 1, true), (1, 1, false)],
        "active workspace must stay on row 0 while rearranging in overview"
    );

    // Lone window on the last row cannot spawn another empty row past it.
    assert_eq!(
        plan_rearrange_in(
            harness.world(),
            OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Direction(Compass::South),
                follow: true,
            },
            1,
        ),
        None
    );

    // Stay from a lone row falls back to following the moved window (and centering).
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Direction(Compass::North),
            follow: false,
        },
        1,
    )
    .expect("moving window 1 north back to row 0");
    assert_eq!(plan.next_selection, entity1);
    assert!(plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [0, 1]
    );

    // Stay from a multi-window row leaves selection on the remaining neighbor.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Direction(Compass::South),
            follow: false,
        },
        0,
    )
    .expect("sending window 0 south");
    assert_eq!(plan.next_selection, entity1);
    assert!(!plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0), [1]);
    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 1), [0]);

    // Numbered move creates workspace 3 (0-based index 2) and moves window 0 there.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Number(2),
            follow: true,
        },
        0,
    )
    .expect("moving window 0 to workspace 3");
    assert_eq!(plan.next_selection, entity0);
    assert!(plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 2), [0]);
}

#[test]
fn overview_rearrange_swaps_columns_and_stacks_and_unstacks_on_virtual_move() {
    use crate::commands::Direction as Compass;
    use crate::overview::VirtualMoveTarget;
    use std::time::Duration;

    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_secs(1));
    harness.world().insert_resource(OverviewPhase::Open);

    let entity0 = entity_for_window(harness.world(), 0);
    let entity2 = entity_for_window(harness.world(), 2);

    // Swap(First) moves column 2 to slot 0 (preserving relative order of 0, 1).
    let plan = plan_rearrange_in(harness.world(), OverviewCommand::Swap(Compass::First), 2)
        .expect("swapping window 2 to first");
    assert_eq!(plan.next_selection, entity2);
    assert!(plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [2, 0, 1]
    );

    // Stack window 1 onto window 0, then Swap(South) on window 0 inside the stack.
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    let plan = plan_rearrange_in(harness.world(), OverviewCommand::Swap(Compass::South), 0)
        .expect("swapping window 0 south inside its split stack");
    assert_eq!(plan.ops, vec![LayoutOp::Swap(0, 1)]);
    assert_eq!(plan.next_selection, entity0);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [2, 1, 0]
    );

    // Sending window 1 south from inside the split stack [1, 0] unstacks just
    // window 1, leaves window 0 on row 0, and hands Stay selection to window 0.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Direction(Compass::South),
            follow: false,
        },
        1,
    )
    .expect("unstacking and sending window 1 south");
    assert_eq!(
        plan.ops,
        vec![
            LayoutOp::Unstack(1),
            LayoutOp::Place {
                window: 1,
                space: TEST_WORKSPACE_ID,
                workspace: 2,
                index: None,
                onto: None,
            },
        ]
    );
    assert_eq!(plan.next_selection, entity0);
    assert!(!plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [2, 0]
    );
    assert_eq!(strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 1), [1]);

    // Floating windows are no-ops for overview rearrange commands.
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetFloating {
            window: 2,
            floating: true,
        }]),
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        plan_rearrange_in(harness.world(), OverviewCommand::Swap(Compass::East), 2),
        None
    );
    assert_eq!(
        plan_rearrange_in(
            harness.world(),
            OverviewCommand::VirtualMove {
                target: VirtualMoveTarget::Direction(Compass::South),
                follow: true,
            },
            2,
        ),
        None
    );
}

#[test]
fn overview_rearrange_moves_selected_window_across_displays() {
    use crate::tests::TEST_DISPLAY_ID;
    use std::time::Duration;

    let mut harness = dual_display_row_harness();
    harness.advance(Duration::from_secs(1));
    harness.world().insert_resource(OverviewPhase::Open);

    let entity101 = entity_for_window(harness.world(), 101);
    let entity200 = entity_for_window(harness.world(), 200);

    // ToNextDisplay(Follow) moves window 101 onto the external display's active row.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::ToNextDisplay { follow: true },
        101,
    )
    .expect("moving window 101 to external display");
    assert_eq!(plan.next_selection, entity101);
    assert!(plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [100]
    );
    assert_eq!(
        strip_window_ids(harness.world(), EXT_WORKSPACE_ID, 0),
        [200, 101]
    );

    // ToDisplay targeting the same display is a no-op.
    assert_eq!(
        plan_rearrange_in(
            harness.world(),
            OverviewCommand::ToDisplay {
                display_id: EXT_DISPLAY_ID,
                follow: true,
            },
            101,
        ),
        None
    );

    // ToDisplay(TEST_DISPLAY_ID, Stay) sends window 101 back to the laptop and
    // leaves overview selection on window 200 on the external display.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::ToDisplay {
            display_id: TEST_DISPLAY_ID,
            follow: false,
        },
        101,
    )
    .expect("sending window 101 back to laptop");
    assert_eq!(plan.next_selection, entity200);
    assert!(!plan.center);
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(
        strip_window_ids(harness.world(), TEST_WORKSPACE_ID, 0),
        [100, 101]
    );
    assert_eq!(
        strip_window_ids(harness.world(), EXT_WORKSPACE_ID, 0),
        [200]
    );
}

#[test]
fn overview_rearrange_moving_focused_window_preserves_overview_key_focus_and_cursor() {
    use crate::commands::Direction as Compass;
    use crate::ecs::SpawnCommandsExt as _;
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::overview::VirtualMoveTarget;
    use crate::tests::MockFocusOp;
    use bevy::math::IVec2;
    use std::time::Duration;

    let config = Config::try_from("[options]\nmouse_follows_focus = true\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(1));
    assert_eq!(focused_ids(harness.world()), [0]);

    // Move the cursor to a known spot and clear startup focus ops before opening.
    let sentinel_cursor = IVec2::new(12, 34);
    harness
        .world()
        .resource::<WindowManager>()
        .warp_mouse(sentinel_cursor);
    let _ = harness.mock_state.take_focus_ops();
    harness.world().insert_resource(OverviewPhase::Open);

    // Moving the currently focused window (0) to another workspace hands ECS
    // `FocusedMarker` to the remaining window (1) on row 0 without invoking
    // OS focus calls (which would steal key focus from the overview panel) or
    // warping the cursor behind the overview.
    let plan = plan_rearrange_in(
        harness.world(),
        OverviewCommand::VirtualMove {
            target: VirtualMoveTarget::Direction(Compass::South),
            follow: true,
        },
        0,
    )
    .expect("moving focused window 0 south");
    harness.world().write_message(Event::Command {
        command: Command::Layout(plan.ops),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(focused_ids(harness.world()), [1]);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        Vec::<MockFocusOp>::new(),
        "rearranging while overview holds key focus must not send OS focus calls"
    );
    assert!(
        harness
            .world()
            .get_resource::<PendingSameAppFocus>()
            .is_none(),
        "no delayed same-app activation should be armed while overview holds key focus"
    );
    assert_eq!(
        harness.mock_state.cursor_position(),
        sentinel_cursor,
        "mouse_follows_focus must not warp the cursor while overview covers the screen"
    );

    // Once the overview transitions to `Closing`, restoring focus hits the OS normally.
    let entity1 = entity_for_window(harness.world(), 1);
    harness.world().insert_resource(OverviewPhase::Closing);
    harness.world().commands().focus_entity(entity1, true);
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithRaise(1)]
    );
}

#[test]
fn a_window_returning_to_a_row_in_the_overview_goes_back_to_its_place() {
    let shift = |workspace| LayoutOp::MoveToWorkspace {
        window: 1,
        workspace,
        follow: true,
    };
    let place = |workspace| LayoutOp::Place {
        window: 1,
        space: TEST_WORKSPACE_ID,
        workspace,
        index: None,
        onto: None,
    };
    let moves = [[shift(2), shift(1)], [place(2), place(1)]];

    // With the overview closed, the window goes to the end as before.
    for (phase, expected) in [
        (OverviewPhase::Open, [0, 1, 2]),
        (OverviewPhase::Closed, [0, 2, 1]),
    ] {
        for [away, back] in moves {
            let layout = |op| Event::Command {
                command: Command::Layout(vec![op]),
            };
            let commands = vec![
                Event::MenuOpened { window_id: 0 },
                tick(),       // 1: with the overview in `phase`
                layout(away), // 2
                layout(back), // 3
            ];
            let mut harness = TestHarness::new().with_windows(3);
            register_overview(&mut harness.app);
            harness
                .on_iteration(0, move |world, _state| {
                    assert_eq!(strip_window_ids(world, TEST_WORKSPACE_ID, 0), [0, 1, 2]);
                    world.insert_resource(phase);
                })
                .on_iteration(2, |world, _state| {
                    assert_eq!(strip_window_ids(world, TEST_WORKSPACE_ID, 0), [0, 2]);
                    assert_eq!(strip_window_ids(world, TEST_WORKSPACE_ID, 1), [1]);
                })
                .on_iteration(3, move |world, _state| {
                    assert_eq!(strip_window_ids(world, TEST_WORKSPACE_ID, 0), expected);
                })
                .run(commands);
        }
    }
}
#[test]
fn return_to_place_ignores_stack_swaps_handles_batches_and_keeps_unfocused_scroll() {
    let place = |window, workspace, index| LayoutOp::Place {
        window,
        space: TEST_WORKSPACE_ID,
        workspace,
        index,
        onto: None,
    };
    let layout = |ops| Event::Command {
        command: Command::Layout(ops),
    };

    // 1. Swapping members inside a vertical split stack and then unstacking the
    //    former top must not misidentify it as having left and returned.
    {
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            layout(vec![LayoutOp::Stack {
                window: 1,
                onto: 0,
                tabs: false,
            }]), // 1: [Stack([0, 1])]
            tick(),                             // 2: snapshot with overview open
            layout(vec![LayoutOp::Swap(0, 1)]), // 3: [Stack([1, 0])]
            layout(vec![LayoutOp::Unstack(0)]), // 4: [1, 0]
        ];
        let mut harness = TestHarness::new().with_windows(2);
        register_overview(&mut harness.app);
        harness
            .on_iteration(1, |world, _| {
                assert_eq!(strip_window_ids(world, TEST_WORKSPACE_ID, 0), [0, 1]);
                world.insert_resource(OverviewPhase::Open);
            })
            .on_iteration(4, |world, _| {
                assert_eq!(
                    strip_window_ids(world, TEST_WORKSPACE_ID, 0),
                    [1, 0],
                    "unstacking a window swapped down in its stack must stay after its stackmate"
                );
            })
            .run(commands);
    }

    // 2. Multi-window batch return restores both columns in original order, and
    //    returning an unfocused window does not scroll the active strip off the
    //    focused window.
    {
        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            tick(), // 1: snapshot [0, 1, 2, 3, 4] (wide enough to overflow)
            layout(vec![place(1, 2, None), place(2, 2, None)]), // 2: move 1 & 2 to row 2
            layout(vec![place(1, 1, None), place(2, 1, None)]), // 3: return both in one batch
            layout(vec![place(3, 2, None)]), // 4: move unfocused 3 off-screen
            layout(vec![place(3, 1, None)]), // 5: return unfocused 3
        ];
        let mut harness = TestHarness::new().with_windows(5);
        register_overview(&mut harness.app);
        let initial_strip_x = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let record_x = initial_strip_x.clone();
        let check_x = initial_strip_x;
        harness
            .on_iteration(0, |world, _| {
                assert_eq!(focused_ids(world), [0]);
                world.insert_resource(OverviewPhase::Open);
            })
            .on_iteration(1, move |world, _| {
                let x = world
                    .query_filtered::<&Position, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                    .single(world)
                    .expect("active strip")
                    .0
                    .x;
                record_x.store(x, std::sync::atomic::Ordering::SeqCst);
            })
            .on_iteration(3, |world, _| {
                assert_eq!(
                    strip_window_ids(world, TEST_WORKSPACE_ID, 0),
                    [0, 1, 2, 3, 4],
                    "batch return of two windows must restore both slots in order"
                );
            })
            .on_iteration(5, move |world, _| {
                assert_eq!(
                    strip_window_ids(world, TEST_WORKSPACE_ID, 0),
                    [0, 1, 2, 3, 4]
                );
                let x = world
                    .query_filtered::<&Position, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                    .single(world)
                    .expect("active strip")
                    .0
                    .x;
                assert_eq!(
                    x,
                    check_x.load(std::sync::atomic::Ordering::SeqCst),
                    "returning an unfocused off-screen window must not scroll the active strip"
                );
            })
            .run(commands);
    }
}

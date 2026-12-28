use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, TaskPoolBuilder};
use bevy::time::TimeUpdateStrategy;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::commands::register_commands;
use crate::config::Config;
use crate::ecs::desktop::DesktopEventsPlugin;
use crate::ecs::display::DisplayEventsPlugin;
use crate::ecs::focus::FocusEventsPlugin;
use crate::ecs::layout::LayoutEventsPlugin;
use crate::ecs::mouse::MouseEventsPlugin;
use crate::ecs::scroll::ScrollEventsPlugin;
use crate::ecs::setups::DisplaySetupsPlugin;
use crate::ecs::state::PaneruState;
use crate::ecs::workspace::WorkspaceEventsPlugin;
use crate::ecs::{
    BProcess, ExistingMarker, FocusFollowsMouse, Initializing, MissionControlActive, SkipReshuffle,
    SpawnWindowTrigger, register_systems, register_triggers,
};
use crate::events::Event;
use crate::manager::position_writer::InlineWriter;
use crate::manager::{PositionWriter, Window, WindowManager};
use crate::platform::{Pid, WinID, WorkspaceId};

use super::*;

/// Simulated frame length, chosen to sit just under
/// `LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS` — the interval `pump_events` actually
/// paces to once a frame is active, which is when the scroll integrator runs.
/// A coarser tick would land above that integrator's step cap and exercise
/// clamped physics production never sees.
const FRAME: Duration = Duration::from_millis(20);

/// How much simulated time each command in [`TestHarness::run`] is given to
/// play out.
const COMMAND_WINDOW: Duration = Duration::from_millis(500);

/// Derived rather than written out, so that retuning [`FRAME`] keeps the
/// simulated time per command fixed instead of silently rescaling every
/// timing-sensitive expectation in the suite.
const UPDATES_PER_COMMAND: usize = (COMMAND_WINDOW.as_millis() / FRAME.as_millis()) as usize;

type VerifierFunc = Box<dyn FnMut(&mut World, MockState)>;
pub(crate) struct TestHarness {
    pub(crate) app: App,
    pub(crate) mock_state: MockState,
    pub(crate) verifiers: HashMap<usize, VerifierFunc>,
}

impl TestHarness {
    pub(crate) fn new() -> Self {
        let pid = TEST_PROCESS_ID;
        let mut app = setup_world();
        let mut mock_state = MockState::new();

        // Setup default display
        mock_state.add_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID],
        );

        // Initialize Bevy with the mocked process and WM
        let world = app.world_mut();

        mock_state.spawn_app(pid, "test", "TestApp");

        let mock_process = mock_state.create_process(pid);
        let process_entity = world.spawn(BProcess(Box::new(mock_process))).id();

        let application = mock_state.create_application(pid);
        world.spawn((ExistingMarker, ChildOf(process_entity), application));

        let wm = mock_state.create_window_manager();
        world.insert_resource(WindowManager(Box::new(wm)));
        world.insert_resource(PositionWriter(Box::new(InlineWriter)));
        world.insert_non_send(crate::manager::spaces::DesktopBridge(Box::new(
            mock_state.create_desktop_bridge(),
        )));

        Self {
            app,
            mock_state,
            verifiers: HashMap::new(),
        }
    }

    pub(crate) fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    pub(crate) fn with_windows(mut self, count: i32) -> Self {
        let pid = TEST_PROCESS_ID;

        let windows = (0..count)
            .map(|i| {
                let win_id = i as WinID;
                let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
                self.mock_state
                    .spawn_window(pid, TEST_WORKSPACE_ID, win_id, frame)
            })
            .collect::<Vec<_>>();
        self.app.world_mut().trigger(SpawnWindowTrigger(windows));

        self
    }

    pub(crate) fn with_window<F>(mut self, id: WinID, f: F) -> Self
    where
        F: FnOnce(&mut MockWindowData),
    {
        let pid = TEST_PROCESS_ID;
        let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = self
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        self.mock_state.update_window(id, f);
        self.app
            .world_mut()
            .trigger(SpawnWindowTrigger(vec![window]));
        self
    }

    pub(crate) fn with_workspace_window<F>(
        mut self,
        id: WinID,
        workspace_id: WorkspaceId,
        f: F,
    ) -> Self
    where
        F: FnOnce(&mut MockWindowData),
    {
        let pid = TEST_PROCESS_ID;
        // On the display its workspace is on, as a window of it would be.
        let size = IVec2::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let frame = self
            .mock_state
            .display_bounds_of(workspace_id)
            .map_or(IRect::from_corners(IVec2::ZERO, size), |display| {
                IRect::from_corners(display.min, display.min + size.min(display.size()))
            });
        let window = self.mock_state.spawn_window(pid, workspace_id, id, frame);
        self.mock_state.update_window(id, f);
        self.app
            .world_mut()
            .trigger(SpawnWindowTrigger(vec![window]));
        self
    }

    #[allow(unused)]
    pub(crate) fn with_focused_window(self, id: WinID) -> Self {
        self.mock_state.focus_window(id);
        self
    }

    pub(crate) fn with_display(
        mut self,
        id: u32,
        bounds: IRect,
        workspaces: Vec<WorkspaceId>,
    ) -> Self {
        self.mock_state.add_display(id, bounds, workspaces);
        self
    }

    #[allow(unused)]
    pub(crate) fn with_app<F>(mut self, pid: Pid, bundle_id: &str, name: &str, f: F) -> Self
    where
        F: FnOnce(&mut MockAppData),
    {
        self.mock_state.spawn_app(pid, bundle_id, name);
        self.mock_state.update_app(pid, f);

        let world = self.app.world_mut();
        let mock_process = self.mock_state.create_process(pid);
        let process_entity = world.spawn(BProcess(Box::new(mock_process))).id();

        let application = self.mock_state.create_application(pid);
        world.spawn((ExistingMarker, ChildOf(process_entity), application));

        self
    }

    pub(crate) fn with_config(mut self, config: Config) -> Self {
        self.app.world_mut().insert_resource(config);
        self
    }

    pub(crate) fn with_state(mut self, state: PaneruState) -> Self {
        self.app.world_mut().insert_resource(state);
        self
    }

    pub(crate) fn on_iteration<F>(mut self, iteration: usize, verifier: F) -> Self
    where
        F: FnMut(&mut World, MockState) + 'static,
    {
        self.verifiers.insert(iteration, Box::new(verifier));
        self
    }

    /// Runs the app for `duration` of simulated time, draining the mock
    /// platform's events each frame just as [`Self::run`] does.
    ///
    /// Waits on a deadline — a grace timer expiring, an animation reaching its
    /// target — have to be expressed in time, not in a frame count: a frame is
    /// [`FRAME`] long, so a bare `for _ in 0..10 { app.update() }` silently
    /// changes how long it waits whenever that constant is retuned.
    pub(crate) fn advance(&mut self, duration: Duration) {
        let frames = duration.as_millis().div_ceil(FRAME.as_millis());
        for _ in 0..frames {
            self.app.update();

            for event in self.mock_state.drain_events() {
                self.app.world_mut().write_message::<Event>(event);
            }
        }
    }

    pub(crate) fn run(&mut self, commands: Vec<Event>) {
        let unreached: Vec<usize> = self
            .verifiers
            .keys()
            .copied()
            .filter(|iteration| *iteration >= commands.len())
            .collect();
        assert!(
            unreached.is_empty(),
            "verifiers for iterations {unreached:?} never run: only {} commands",
            commands.len()
        );
        for (iteration, command) in commands.into_iter().enumerate() {
            self.app.world_mut().write_message::<Event>(command);

            for _ in 0..UPDATES_PER_COMMAND {
                self.app.update();

                // Drain and process events from our virtual OS
                for event in self.mock_state.drain_events() {
                    self.app.world_mut().write_message::<Event>(event);
                }
            }

            if let Some(verifier) = self.verifiers.get_mut(&iteration) {
                verifier(self.app.world_mut(), self.mock_state.clone());
            }
        }
    }
}

fn setup_world() -> App {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        _ = tracing_subscriber::registry()
            .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
            .with(
                fmt::layer()
                    .with_level(true)
                    .with_line_number(true)
                    .with_file(true)
                    .with_target(true)
                    .with_thread_ids(false)
                    .with_writer(std::io::stderr)
                    .compact(),
            )
            .try_init();

        let _pool = AsyncComputeTaskPool::get_or_init(|| {
            TaskPoolBuilder::new()
                .num_threads(1) // Keep it light for tests
                .build()
        });
        assert!(AsyncComputeTaskPool::try_get().is_some());
    });
    let mut bevy_app = App::new();
    bevy_app
        .add_plugins(MinimalPlugins)
        .add_message::<Event>()
        .insert_resource(SkipReshuffle(false))
        .insert_resource(MissionControlActive(false))
        .insert_resource(FocusFollowsMouse(None))
        .insert_resource(Config::default())
        .insert_resource(Initializing)
        .add_plugins(MouseEventsPlugin)
        .add_plugins(ScrollEventsPlugin)
        .add_plugins(DesktopEventsPlugin)
        .add_plugins(WorkspaceEventsPlugin)
        .add_plugins(LayoutEventsPlugin)
        .add_plugins(FocusEventsPlugin)
        .add_plugins(DisplayEventsPlugin)
        .add_plugins(DisplaySetupsPlugin)
        .add_plugins((register_triggers, register_systems, register_commands));

    crate::ecs::strip_unused_schedules(&mut bevy_app);
    crate::ecs::run_schedules_inline(&mut bevy_app);
    bevy_app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME));

    bevy_app
}

pub(crate) fn find_window_entity(window_id: WinID, world: &mut World) -> Entity {
    let mut query = world.query::<(&Window, Entity)>();
    query
        .iter(world)
        .find(|(w, _)| w.id() == window_id)
        .map_or_else(|| panic!("window {window_id} not found"), |(_, e)| e)
}

/// The share of its display that `window_id` was given.
pub(crate) fn width_share(window_id: WinID, world: &mut World) -> f64 {
    let entity = find_window_entity(window_id, world);
    world
        .get::<crate::ecs::WidthRatio>(entity)
        .expect("a share")
        .0
}

pub(crate) fn extract_query_state(
    world: &mut World,
) -> crate::errors::Result<crate::ecs::state::PaneruQueryState> {
    use crate::ecs::state::QueryStateParams;
    use bevy::ecs::system::SystemState;

    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);
    let params = system_state.get(world)?;
    Ok(params.extract())
}

/// Builds the `WindowSet` a Lua handler would be given, from the live world.
pub(crate) fn extract_window_set(
    world: &mut World,
) -> crate::errors::Result<crate::types::windowset::WindowSet> {
    use crate::ecs::state::QueryStateParams;
    use bevy::ecs::system::SystemState;

    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);
    let params = system_state.get(world)?;
    Ok(params.extract_window_set())
}

pub(crate) fn workspace_numbers(world: &mut World) -> Vec<u32> {
    use crate::ecs::layout::LayoutStrip;

    let mut numbers: Vec<u32> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .map(|strip| strip.virtual_index + 1)
        .collect();
    numbers.sort_unstable();
    numbers
}

pub(crate) fn reaping(on: bool) -> Config {
    (
        crate::config::MainOptions {
            reap_empty_workspaces: Some(on),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

pub(crate) fn renumbering() -> Config {
    (
        crate::config::MainOptions {
            reap_empty_workspaces: Some(true),
            renumber_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// The test config with windows animating at a real one's speed, so that a
/// resize that never arrives shows: the default is instant.
pub(crate) fn animated() -> Config {
    (
        crate::config::MainOptions {
            animation_speed: Some(15.0),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Updates the app until `rx` holds an answer, at most `limit` times.
pub(crate) fn answer_within(
    harness: &mut TestHarness,
    rx: &async_channel::Receiver<crate::types::wire::Response>,
    limit: usize,
) -> Option<crate::types::wire::Response> {
    for _ in 0..limit {
        harness.app.update();
        if let Ok(response) = rx.try_recv() {
            return Some(response);
        }
    }
    None
}

/// Each display's workspaces, by number: whether shown, and their columns'
/// windows. Displays are sorted by display ID.
pub(crate) type Board = (u32, Vec<(u32, bool, Vec<Vec<WinID>>)>);
pub(crate) type Boards = Vec<Board>;

pub(crate) fn boards(harness: &mut TestHarness) -> Boards {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::workspace::PreviousStripPosition;

    let shown: Vec<(u64, u32)> = harness
        .world()
        .query_filtered::<&LayoutStrip, Without<PreviousStripPosition>>()
        .iter(harness.world())
        .map(|strip| (strip.id(), strip.virtual_index + 1))
        .collect();
    let mut result: Boards = extract_window_set(harness.world())
        .expect("window set extraction")
        .displays()
        .iter()
        .map(|display| {
            let mut workspaces: Vec<_> = display
                .workspaces
                .iter()
                .map(|workspace| {
                    let columns = workspace
                        .columns
                        .iter()
                        .map(|column| column.windows.iter().map(|window| window.id).collect())
                        .collect();
                    let number = workspace.number;
                    let shown = shown.contains(&(workspace.native_id, number));
                    (number, shown, columns)
                })
                .collect();
            workspaces.sort_by_key(|workspace| workspace.0);
            (display.id, workspaces)
        })
        .collect();
    result.sort_by_key(|board| board.0);
    result
}

pub(crate) fn apply_layout(harness: &mut TestHarness, ops: Vec<crate::types::windowset::LayoutOp>) {
    use crate::commands::Command;

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(ops),
    });
    harness.advance(Duration::from_millis(500));
}

pub(crate) fn apply_answered(
    harness: &mut TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) -> Vec<crate::types::wire::OpOutcome> {
    use crate::types::wire::Response;

    let (tx, rx) = async_channel::bounded(1);
    harness.app.world_mut().write_message(Event::Apply {
        ops,
        respond_to: tx,
    });
    let Some(Response::Applied(outcomes)) = answer_within(harness, &rx, 60) else {
        panic!("an apply is answered");
    };
    harness.advance(Duration::from_millis(500));
    outcomes
}

/// macOS moves a window to the space shown on the display it lands on.
pub(crate) fn land_on(harness: &mut TestHarness, windows: &[WinID], space: u64) {
    for &window in windows {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = space);
    }
    harness.advance(Duration::from_secs(3));
}

/// Asserts that `columns`' windows have stopped resizing, and each column is
/// as tall as `display`'s viewport, a stack's windows between them.
pub(crate) fn assert_columns_fill(harness: &mut TestHarness, display: u32, columns: &[&[WinID]]) {
    use crate::ecs::{Bounds, DockPosition, ResizeMarker};
    use crate::manager::Display;

    let world = harness.world();
    let config = world.resource::<Config>().clone();
    let height = world
        .query::<(&Display, Option<&DockPosition>)>()
        .iter(world)
        .find(|(found, _)| found.id() == display)
        .map(|(found, dock)| found.actual_display_bounds(dock, &config).height())
        .expect("the display");
    for column in columns {
        let mut total = 0;
        for &id in *column {
            let entity = find_window_entity(id, world);
            assert!(
                world.get::<ResizeMarker>(entity).is_none(),
                "window {id} is still resizing"
            );
            total += world.get::<Bounds>(entity).expect("window bounds").0.y;
        }
        assert_eq!(total, height, "column {column:?} on display {display}");
    }
}

/// The test display with three windows, and a second display `width` wide.
pub(crate) fn two_displays(width: i32) -> TestHarness {
    let mut harness = TestHarness::new().with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, width, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(1));
    harness
}

/// Windows 0 and 1 on the test display. On the other, a first workspace left
/// empty, shown, then 2 and 3 stacked on the second, and 4 on the third.
pub(crate) fn monitor_with_workspaces() -> TestHarness {
    monitor_with_workspaces_and(animated())
}

pub(crate) fn monitor_with_workspaces_and(config: Config) -> TestHarness {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(5);
    harness.advance(Duration::from_secs(1));
    let to_monitor = |window, workspace, onto| LayoutOp::Place {
        window,
        space: EXT_WORKSPACE_ID,
        workspace,
        index: None,
        onto,
    };
    apply_layout(&mut harness, vec![to_monitor(2, 2, None)]);
    apply_layout(
        &mut harness,
        vec![to_monitor(3, 2, Some(2)), to_monitor(4, 3, None)],
    );
    land_on(&mut harness, &[2, 3, 4], EXT_WORKSPACE_ID);
    let before = boards(&mut harness);
    assert_eq!(
        before,
        vec![
            (TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])]),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, true, vec![]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
        ],
        "set up"
    );
    harness
}

pub(crate) fn monitor_boards() -> Board {
    (
        EXT_DISPLAY_ID,
        vec![
            (1, false, vec![]),
            (2, false, vec![vec![2, 3]]),
            (3, true, vec![vec![4]]),
        ],
    )
}

/// Focus crosses from the monitor to a window on the test display, and
/// Paneru marks that window's workspace active before macOS says the active
/// display changed: for that moment the active workspace and the active
/// display are on different displays.
pub(crate) fn focus_crossing_to_the_test_display(config: Config) -> TestHarness {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};
    use crate::manager::Display;

    let mut harness = monitor_with_workspaces_and(config);
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_millis(100));

    let world = harness.world();
    let active_display = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .map(Display::id)
        .ok();
    let active_row = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|strip| (strip.id(), strip.virtual_index))
        .ok();
    assert_eq!(
        (active_display, active_row),
        (Some(EXT_DISPLAY_ID), Some((TEST_WORKSPACE_ID, 0))),
        "set up: the markers disagree"
    );
    harness
}

pub(crate) fn focus_on_the_monitor() -> TestHarness {
    let mut harness = monitor_with_workspaces();
    apply_layout(&mut harness, vec![place(1, 2, None, None)]);
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(Duration::from_secs(1));

    let before = boards(&mut harness);
    assert_eq!(
        (before, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((EXT_WORKSPACE_ID, 3))
        ),
        "set up"
    );
    harness
}

pub(crate) fn active_row(harness: &mut TestHarness) -> Option<(u64, u32)> {
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::ecs::layout::LayoutStrip;

    let world = harness.world();
    world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|strip| (strip.id(), strip.virtual_index + 1))
        .ok()
}

pub(crate) fn view(space: Option<u64>, workspace: u32) -> crate::types::windowset::LayoutOp {
    crate::types::windowset::LayoutOp::View {
        workspace,
        snap: false,
        space,
    }
}

/// macOS makes the test display the active one again, with no window focused
/// on it yet: Paneru shows the workspace its space had shown.
pub(crate) fn back_to_the_test_display(harness: &mut TestHarness) -> Boards {
    harness.mock_state.set_active_display(TEST_DISPLAY_ID);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(Duration::from_secs(1));
    boards(harness)
}

pub(crate) fn place(
    window: WinID,
    workspace: u32,
    index: Option<usize>,
    onto: Option<WinID>,
) -> crate::types::windowset::LayoutOp {
    crate::types::windowset::LayoutOp::Place {
        window,
        space: TEST_WORKSPACE_ID,
        workspace,
        index,
        onto,
    }
}

#[macro_export]
macro_rules! assert_window_at {
    ($world:expr, $id:expr, $x:expr, $y:expr) => {{
        let mut query = $world.query::<&$crate::manager::Window>();
        let window = query
            .iter($world)
            .find(|w| w.id() == $id)
            .expect("window not found");
        assert_eq!(
            window.frame().min.x,
            $x,
            "window {} x position mismatch",
            $id
        );
        assert_eq!(
            window.frame().min.y,
            $y,
            "window {} y position mismatch",
            $id
        );
    }};
}

#[macro_export]
macro_rules! assert_window_size {
    ($world:expr, $id:expr, $w:expr, $h:expr) => {{
        let mut query = $world.query::<&$crate::manager::Window>();
        let window = query
            .iter($world)
            .find(|w| w.id() == $id)
            .expect("window not found");
        let frame = window.frame();
        assert_eq!(frame.width(), $w, "window {} width mismatch", $id);
        assert_eq!(frame.height(), $h, "window {} height mismatch", $id);
    }};
}

#[macro_export]
macro_rules! assert_focused {
    ($world:expr, $id:expr) => {{
        let mut query = $world.query::<(
            &$crate::manager::Window,
            bevy::ecs::query::Has<$crate::ecs::FocusedMarker>,
        )>();
        let (_, focused) = query
            .iter($world)
            .find(|(w, _)| w.id() == $id)
            .expect("window not found");
        assert!(focused, "window {} should be focused", $id);
    }};
}

#[macro_export]
macro_rules! assert_on_workspace {
    ($world:expr, $window_id:expr, $workspace_id:expr) => {{
        let entity = $crate::tests::find_window_entity($window_id, $world);
        let mut query = $world.query::<&$crate::ecs::layout::LayoutStrip>();
        let found = query
            .iter($world)
            .any(|strip| strip.id() == $workspace_id && strip.index_of(entity).is_ok());
        assert!(
            found,
            "window {} should be on workspace {}",
            $window_id, $workspace_id
        );
    }};
}

#[macro_export]
macro_rules! assert_not_on_workspace {
    ($world:expr, $window_id:expr, $workspace_id:expr) => {{
        let entity = $crate::tests::find_window_entity($window_id, $world);
        let mut query = $world.query::<&$crate::ecs::layout::LayoutStrip>();
        let found = query
            .iter($world)
            .any(|strip| strip.id() == $workspace_id && strip.index_of(entity).is_ok());
        assert!(
            !found,
            "window {} should NOT be on workspace {}",
            $window_id, $workspace_id
        );
    }};
}

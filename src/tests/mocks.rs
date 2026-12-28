use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use bevy::prelude::*;
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::CGDirectDisplayID;
use stdext::prelude::RwLockExt;

use crate::errors::Error;
use crate::events::{DestroySource, Event};
use crate::manager::app::MockApplicationApi;
use crate::manager::position_writer::{PositionWrite, WriteOutcome};
use crate::manager::{
    Application, Display, MockProcessApi, MockWindowApi, MockWindowManagerApi, Origin, Size,
    Window, WindowPadding, origin_from, origin_to,
};
use crate::platform::{Modifiers, Pid, ProcessSerialNumber, WinID, WorkspaceId};

use super::*;

/// Data for a mocked application.
pub(crate) struct MockAppData {
    pub(crate) psn: ProcessSerialNumber,
    pub(crate) bundle_id: String,
    pub(crate) name: String,
    pub(crate) focused_window_id: Option<WinID>,
    pub(crate) is_frontmost: bool,
    pub(crate) connection: Option<crate::platform::ConnID>,
    /// The app's main thread is stuck, so accessibility calls to it time out.
    pub(crate) unresponsive: bool,
    /// Overrides the worker-thread probe answer when set (e.g. `Some(true)` to
    /// model an app that answers `kAXRoleAttribute` while `observe()` still times out).
    pub(crate) probe_answers: Option<bool>,
    /// Optional wall-clock delay inside `observe()` to simulate a real AX timeout stall.
    pub(crate) observe_delay: Duration,
}

/// Data for a mocked window.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct MockWindowData {
    pub(crate) id: WinID,
    pub(crate) pid: Pid,
    pub(crate) frame: IRect,
    pub(crate) title: String,
    pub(crate) minimized: bool,
    pub(crate) workspace_id: WorkspaceId,
    pub(crate) visible: bool,
    pub(crate) role: String,
    pub(crate) subrole: String,
    pub(crate) identifier: String,
    pub(crate) is_full_screen: bool,
    /// The app does not let the window's size change, as macOS reports for a
    /// fixed-size dialog.
    pub(crate) fixed_size: bool,
    pub(crate) border_radius: Option<f64>,
    pub(crate) horizontal_padding: i32,
    pub(crate) vertical_padding: i32,
    /// The last horizontal and vertical padding the engine set, which the
    /// mock does not apply to its frames.
    pub(crate) padding_set: (Option<i32>, Option<i32>),
    /// The narrowest width the app accepts, like an `NSWindow.minSize`.
    pub(crate) min_width: i32,
    /// The widest width the app accepts, or no limit when zero.
    pub(crate) max_width: i32,
    /// When true, `resize()` clamps the window's bottom edge to the active
    /// display's bottom edge and rejects height growth while parked off-screen,
    /// modelling macOS WindowServer/AppKit frame constraints.
    pub(crate) clamp_height_to_display: bool,
    /// When true, `resize()` partially clamps vertical shrinks (+50 px) if the
    /// window currently overhangs below the active display's bottom edge,
    /// modelling `AppKit` cross-display shrink clamping on vertical monitors.
    pub(crate) clamp_shrink_past_display: bool,
    /// Moves still to be lost, as an app that misses a write would.
    pub(crate) drops_moves: u32,
    /// Number of `reposition()` calls that reached the OS layer (past the
    /// `cached_origin` short-circuit).
    pub(crate) reposition_calls: u32,
    /// Models `WindowOS`'s cached `self.frame.min` when `Some`: `reposition(origin)`
    /// short-circuits as a no-op if `cached_origin == Some(origin)`, and
    /// `update_frame()` refreshes it from the live `frame.min`.
    pub(crate) cached_origin: Option<Origin>,
    pub(crate) extra_workspaces: HashSet<WorkspaceId>,
    pub(crate) sticky: bool,
}

impl Default for MockWindowData {
    fn default() -> Self {
        Self {
            id: 0,
            pid: 0,
            frame: IRect::default(),
            title: String::new(),
            minimized: false,
            workspace_id: 0,
            visible: true,
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            identifier: "testid".to_string(),
            is_full_screen: false,
            fixed_size: false,
            border_radius: None,
            horizontal_padding: 0,
            vertical_padding: 0,
            padding_set: (None, None),
            min_width: 0,
            max_width: 0,
            clamp_height_to_display: false,
            clamp_shrink_past_display: false,
            drops_moves: 0,
            reposition_calls: 0,
            cached_origin: None,
            extra_workspaces: HashSet::new(),
            sticky: false,
        }
    }
}

/// Data for a mocked display.
pub(super) struct MockDisplayData {
    pub(super) id: u32,
    pub(super) bounds: IRect,
    pub(super) workspaces: Vec<WorkspaceId>,
    pub(super) current_workspace: WorkspaceId,
}

pub(super) type DeferredDesktopMockOp = Box<dyn FnOnce(&MockState) + Send + Sync>;

/// Simulates macOS `WindowManager` `WMBridge` acceptance or rejection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MockWmBridgeMode {
    #[default]
    Normal,
    /// `WindowManager` rejects both the synchronous read-only probe and all
    /// mutating `SLSBridged*Operation` calls (matches macOS 27.3+ with SIP on).
    RejectAll,
    /// Probe succeeds, but all mutating `SLSBridged*Operation` calls are
    /// silently dropped (fire-and-forget) and `create_desktop` returns nil.
    RejectMutationsOnly,
}

/// Chronological trace entry of OS focus calls made on mocked windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MockFocusOp {
    Deactivate(WinID),
    FocusWithoutRaise { id: WinID, activate: bool },
    FocusWithRaise(WinID),
}

/// The internal state of our "Virtual macOS".
pub(super) struct MockStateInner {
    pub(super) apps: HashMap<Pid, MockAppData>,
    pub(super) windows: HashMap<WinID, MockWindowData>,
    pub(super) displays: HashMap<u32, MockDisplayData>,
    pub(super) fullscreen_spaces: HashSet<WorkspaceId>,
    pub(super) fullscreen_owners: HashMap<WorkspaceId, WinID>,
    pub(super) associated_windows: HashMap<WinID, Vec<WinID>>,
    pub(super) active_display_id: u32,
    pub(super) cursor_position: Origin,
    pub(super) current_modifiers: Modifiers,
    pub(super) event_queue: VecDeque<Event>,
    /// Windows that are gone but which the app's AX window list still reports,
    /// modelling the lag real apps show right after a window closes.
    pub(super) stale_window_ids: HashMap<WinID, Pid>,
    pub(super) unordered_windows: HashSet<WinID>,
    /// AX answers no read, as while the Mac goes to sleep with no display:
    /// every window's liveness check fails though none has closed.
    ax_asleep: bool,
    /// Windows the app keeps out of its accessibility window list while the
    /// window server still reports them on screen: a background native tab.
    pub(super) background_tabs: HashSet<WinID>,
    /// Windows raised without focus, in order, so a test can check what ends
    /// up in front of what.
    pub(super) raised: Vec<WinID>,
    /// Chronological trace of OS focus calls (`deactivate_window`,
    /// `focus_without_raise`, `focus_with_raise`).
    pub(super) focus_ops: Vec<MockFocusOp>,
    /// Chronological `(window_id, op, resulting_frame)` trace of OS `resize`
    /// and `reposition` calls.
    pub(super) geometry_ops: Vec<(WinID, &'static str, IRect)>,
    /// How many times each app has been asked for its focused window or its
    /// window list, so a test can check who a lookup bothers.
    pub(super) app_reads: HashMap<Pid, usize>,
    /// How many worker-thread accessibility probes were dispatched for each app.
    pub(super) app_probes: HashMap<Pid, usize>,
    /// How many main-thread `observe()` calls were made for each app.
    pub(super) app_observes: HashMap<Pid, usize>,
    pub(super) next_space_id: WorkspaceId,
    pub(super) screen_locked: bool,
    pub(super) defer_desktop_ops: bool,
    pub(super) deferred_desktop_ops: Vec<DeferredDesktopMockOp>,
    pub(super) wm_bridge_mode: MockWmBridgeMode,
    pub(super) wm_bridge_probe_calls: usize,
    pub(super) wm_bridge_mutation_calls: usize,
}

#[derive(Clone)]
pub struct MockState {
    pub(super) inner: Arc<RwLock<MockStateInner>>,
}

impl MockState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(MockStateInner {
                apps: HashMap::new(),
                windows: HashMap::new(),
                displays: HashMap::new(),
                fullscreen_spaces: HashSet::new(),
                fullscreen_owners: HashMap::new(),
                associated_windows: HashMap::new(),
                active_display_id: 0,
                cursor_position: Origin::ZERO,
                current_modifiers: Modifiers::empty(),
                event_queue: VecDeque::new(),
                stale_window_ids: HashMap::new(),
                unordered_windows: HashSet::new(),
                ax_asleep: false,
                background_tabs: HashSet::new(),
                raised: Vec::new(),
                focus_ops: Vec::new(),
                geometry_ops: Vec::new(),
                app_reads: HashMap::new(),
                app_probes: HashMap::new(),
                app_observes: HashMap::new(),
                next_space_id: 500,
                screen_locked: false,
                defer_desktop_ops: false,
                deferred_desktop_ops: Vec::new(),
                wm_bridge_mode: MockWmBridgeMode::Normal,
                wm_bridge_probe_calls: 0,
                wm_bridge_mutation_calls: 0,
            })),
        }
    }

    /// The windows raised since this was last called, in the order they were.
    pub fn take_raised(&self) -> Vec<WinID> {
        std::mem::take(&mut self.inner.force_write().raised)
    }

    /// Chronological trace of OS focus calls since this was last called.
    pub fn take_focus_ops(&self) -> Vec<MockFocusOp> {
        std::mem::take(&mut self.inner.force_write().focus_ops)
    }

    /// Chronological `(window_id, op, resulting_frame)` trace of OS `resize`
    /// and `reposition` calls since this was last called.
    pub fn take_geometry_ops(&self) -> Vec<(WinID, &'static str, IRect)> {
        std::mem::take(&mut self.inner.force_write().geometry_ops)
    }

    #[allow(dead_code)]
    pub fn set_window_unordered(&self, window_id: WinID, unordered: bool) {
        let mut inner = self.inner.force_write();
        if unordered {
            inner.unordered_windows.insert(window_id);
        } else {
            inner.unordered_windows.remove(&window_id);
        }
    }

    /// How many times `pid` has been asked for its focused window or window
    /// list since this was last called.
    pub fn take_app_reads(&self, pid: Pid) -> usize {
        self.inner.force_write().app_reads.remove(&pid).unwrap_or(0)
    }

    /// How many worker-thread accessibility probes ran for `pid` since this was
    /// last called.
    pub fn take_app_probes(&self, pid: Pid) -> usize {
        self.inner
            .force_write()
            .app_probes
            .remove(&pid)
            .unwrap_or(0)
    }

    /// How many main-thread `observe()` calls ran for `pid` since this was last
    /// called.
    pub fn take_app_observes(&self, pid: Pid) -> usize {
        self.inner
            .force_write()
            .app_observes
            .remove(&pid)
            .unwrap_or(0)
    }

    /// How many `reposition()` calls reached the OS layer for `window_id` since
    /// this was last called.
    pub fn take_reposition_calls(&self, window_id: WinID) -> u32 {
        self.inner
            .force_write()
            .windows
            .get_mut(&window_id)
            .map_or(0, |window| std::mem::take(&mut window.reposition_calls))
    }

    /// Puts AX to sleep, or wakes it: asleep, no window answers a read.
    pub fn set_ax_asleep(&self, asleep: bool) {
        self.inner.force_write().ax_asleep = asleep;
    }

    /// Makes `window_id` a background native tab: on screen as far as the
    /// window server is concerned, absent from the app's accessibility window
    /// list. This is what Ghostty does with every tab but the selected one.
    #[allow(unused)]
    pub fn set_background_tab(&self, window_id: WinID, background: bool) {
        let mut inner = self.inner.force_write();
        if background {
            inner.background_tabs.insert(window_id);
        } else {
            inner.background_tabs.remove(&window_id);
        }
    }

    pub(crate) fn window_visible(&self, window_id: WinID, visible: bool) {
        let mut state = self.inner.force_write();
        let window = state.windows.get_mut(&window_id).expect("finding window");
        window.visible = visible;
    }

    // --- OS Behavior Methods ---

    pub fn spawn_app(&self, pid: Pid, bundle_id: &str, name: &str) {
        let mut inner = self.inner.force_write();
        inner.apps.insert(
            pid,
            MockAppData {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
                bundle_id: bundle_id.to_string(),
                name: name.to_string(),
                focused_window_id: None,
                is_frontmost: true,
                connection: Some(0),
                unresponsive: false,
                probe_answers: None,
                observe_delay: Duration::ZERO,
            },
        );
    }

    pub fn spawn_window(
        &self,
        pid: Pid,
        workspace_id: WorkspaceId,
        id: WinID,
        frame: IRect,
    ) -> Window {
        let mut inner = self.inner.force_write();
        inner.windows.insert(
            id,
            MockWindowData {
                id,
                pid,
                frame,
                title: format!("Window {id}"),
                workspace_id,
                ..default()
            },
        );
        self.create_window(id)
    }

    /// Moves the app's focused window without emitting the notifications a
    /// real focus change would produce.
    pub fn set_focused_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let Some(pid) = inner.windows.get(&id).map(|window| window.pid) else {
            return;
        };
        if let Some(app) = inner.apps.get_mut(&pid) {
            app.focused_window_id = Some(id);
        }
    }

    pub fn focus_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        if let Some(win) = inner.windows.get(&id) {
            let pid = win.pid;
            if let Some(app) = inner.apps.get_mut(&pid) {
                app.focused_window_id = Some(id);
                let psn = app.psn;
                inner
                    .event_queue
                    .push_back(Event::ApplicationFrontSwitched { psn });
                inner
                    .event_queue
                    .push_back(Event::WindowFocused { window_id: id });
            }
        }
    }

    pub fn add_display(&mut self, id: u32, bounds: IRect, workspaces: Vec<WorkspaceId>) {
        let mut inner = self.inner.force_write();
        if inner.displays.is_empty() {
            inner.active_display_id = id;
        }
        let current_workspace = workspaces.first().copied().unwrap_or(0);
        inner.displays.insert(
            id,
            MockDisplayData {
                id,
                bounds,
                workspaces,
                current_workspace,
            },
        );
    }

    /// The bounds of the display that has `workspace_id`, if one does: where a
    /// window of that workspace is.
    pub fn display_bounds_of(&self, workspace_id: WorkspaceId) -> Option<IRect> {
        let inner = self.inner.force_read();
        inner
            .displays
            .values()
            .find(|display| display.workspaces.contains(&workspace_id))
            .map(|display| display.bounds)
    }

    pub fn set_display_bounds(&self, id: u32, bounds: IRect) {
        let mut inner = self.inner.force_write();
        inner.displays.get_mut(&id).expect("finding display").bounds = bounds;
    }

    #[allow(unused)]
    pub fn remove_display(&self, id: u32) {
        let mut inner = self.inner.force_write();
        inner.displays.remove(&id);
        if inner.active_display_id == id {
            inner.active_display_id = inner.displays.keys().copied().next().unwrap_or(0);
        }
    }

    pub fn active_display(&self) -> CGDirectDisplayID {
        self.inner.force_read().active_display_id
    }

    /// The display with the menu bar, as a click or a focused window on it
    /// makes it.
    pub fn set_active_display(&self, id: CGDirectDisplayID) {
        self.inner.force_write().active_display_id = id;
    }

    pub(crate) fn activate_display(&self, id: CGDirectDisplayID) {
        let mut inner = self.inner.force_write();
        assert!(inner.displays.contains_key(&id), "finding display");
        inner.active_display_id = id;
        inner.event_queue.push_back(Event::DisplayChanged);
    }

    pub(crate) fn activate_workspace(
        &self,
        display_id: u32,
        workspace_id: WorkspaceId,
        fullscreen: bool,
    ) {
        let mut inner = self.inner.force_write();
        {
            let display = inner
                .displays
                .get_mut(&display_id)
                .expect("finding display");
            if !display.workspaces.contains(&workspace_id) {
                display.workspaces.push(workspace_id);
            }
            display.current_workspace = workspace_id;
        }
        if fullscreen {
            inner.fullscreen_spaces.insert(workspace_id);
        } else {
            inner.fullscreen_spaces.remove(&workspace_id);
        }
    }

    pub fn drain_events(&self) -> Vec<Event> {
        let mut inner = self.inner.force_write();
        inner.event_queue.drain(..).collect()
    }

    // --- State Mutation Methods ---

    pub fn update_window<F>(&self, id: WinID, f: F)
    where
        F: FnOnce(&mut MockWindowData),
    {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            f(w);
        }
    }

    #[allow(unused)]
    pub fn update_app(&self, pid: Pid, f: impl FnOnce(&mut MockAppData)) {
        let mut inner = self.inner.force_write();
        if let Some(a) = inner.apps.get_mut(&pid) {
            f(a);
        }
    }

    // --- OS Behavior Methods ---

    #[allow(unused)]
    pub fn os_move_window(&self, id: WinID, origin: Origin) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            let size = w.frame.size();
            w.frame.min = origin;
            w.frame.max = origin + size;
            inner
                .event_queue
                .push_back(Event::WindowMoved { window_id: id });
        }
    }

    #[allow(unused)]
    pub fn os_resize_window(&self, id: WinID, size: Size) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            w.frame.max = w.frame.min + size;
            inner
                .event_queue
                .push_back(Event::WindowResized { window_id: id });
        }
    }

    #[allow(unused)]
    pub fn os_minimize_window(&self, id: WinID, minimized: bool) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            w.minimized = minimized;
            if minimized {
                inner
                    .event_queue
                    .push_back(Event::WindowMinimized { window_id: id });
            } else {
                inner
                    .event_queue
                    .push_back(Event::WindowDeminimized { window_id: id });
            }
        }
    }

    /// Closes a window while its application keeps running, the way macOS
    /// actually reports it: the SLS space notification first, then the AX
    /// element teardown, with the AX element and the app's window list still
    /// reporting the window for a while after, as they do on real apps.
    #[allow(unused)]
    pub fn os_close_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let Some(window) = inner.windows.remove(&id) else {
            return;
        };
        inner.stale_window_ids.insert(id, window.pid);
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::SpaceNotification,
        });
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::Accessibility,
        });
    }

    /// Makes a window disappear with no notification at all, modelling a
    /// destroy event that never arrived — a lost notification, or a window
    /// closed while paneru was not running.
    #[allow(unused)]
    pub fn os_vanish_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        inner.windows.remove(&id);
        inner.unordered_windows.insert(id);
    }

    /// Lets the app's window list catch up with reality after a close.
    #[allow(unused)]
    pub fn os_settle_window_list(&self) {
        self.inner.force_write().stale_window_ids.clear();
    }

    // --- Interaction Helpers ---

    #[allow(unused)]
    pub fn simulate_click(&self, point: Origin) {
        let mut inner = self.inner.force_write();
        let point = CGPoint::new(point.x.into(), point.y.into());
        inner.event_queue.push_back(Event::MouseDown {
            point,
            button: crate::events::MouseButton::Left,
            modifiers: Modifiers::empty(),
        });
        inner.event_queue.push_back(Event::MouseUp {
            point,
            button: crate::events::MouseButton::Left,
            modifiers: Modifiers::empty(),
        });
    }

    #[allow(unused)]
    pub fn simulate_window_click(&self, id: WinID) {
        let inner = self.inner.force_read();
        if let Some(w) = inner.windows.get(&id) {
            let center = w.frame.center();
            drop(inner);
            self.simulate_click(center);
        }
    }

    #[allow(unused)]
    pub fn simulate_drag(&self, start: Origin, end: Origin) {
        let mut inner = self.inner.force_write();
        let start_p = CGPoint::new(start.x.into(), start.y.into());
        let end_p = CGPoint::new(end.x.into(), end.y.into());
        inner.event_queue.push_back(Event::MouseDown {
            point: start_p,
            button: crate::events::MouseButton::Left,
            modifiers: Modifiers::empty(),
        });
        inner.event_queue.push_back(Event::MouseDragged {
            point: end_p,
            button: crate::events::MouseButton::Left,
            modifiers: Modifiers::empty(),
        });
        inner.event_queue.push_back(Event::MouseUp {
            point: end_p,
            button: crate::events::MouseButton::Left,
            modifiers: Modifiers::empty(),
        });
    }

    pub fn cursor_position(&self) -> IVec2 {
        self.inner.force_read().cursor_position
    }

    pub fn set_cursor_position(&self, point: IVec2) {
        self.inner.force_write().cursor_position = point;
    }

    /// The app applies a position write.
    fn move_window(&self, id: WinID, origin: Origin) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            if w.cached_origin == Some(origin) {
                return;
            }
            w.reposition_calls += 1;
            if w.drops_moves > 0 {
                w.drops_moves -= 1;
                return;
            }
            let size = w.frame.size();
            w.frame.min = origin;
            w.frame.max = origin + size;
            if w.cached_origin.is_some() {
                w.cached_origin = Some(origin);
            }
            let frame = w.frame;
            inner.geometry_ops.push((id, "reposition", frame));
        }
    }

    // --- Mock Factory Methods ---

    #[allow(clippy::too_many_lines)]
    pub fn create_window(&self, id: WinID) -> Window {
        let mut mw = MockWindowApi::new();

        mw.expect_id().return_const(id);

        let s = self.clone();
        mw.expect_pid().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.pid)
                .ok_or(Error::InvalidWindow)
        });

        let s = self.clone();
        mw.expect_frame().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.frame)
                .unwrap_or_default()
        });

        let s = self.clone();
        mw.expect_resize().returning(move |size| {
            let mut inner = s.inner.force_write();
            let display_bounds = inner
                .displays
                .get(&inner.active_display_id)
                .map(|d| d.bounds);
            if let Some(w) = inner.windows.get_mut(&id) {
                if w.frame.size() == size {
                    return;
                }
                let max_width = if w.max_width > 0 {
                    w.max_width
                } else {
                    i32::MAX
                };
                let width = size.x.max(w.min_width).min(max_width);
                let mut height = if w.clamp_height_to_display
                    && let Some(bounds) = display_bounds
                {
                    let on_screen_horizontally =
                        w.frame.max.x > bounds.min.x + 20 && w.frame.min.x < bounds.max.x - 20;
                    if !on_screen_horizontally && size.y > w.frame.height() {
                        w.frame.height()
                    } else {
                        size.y.min((bounds.max.y - w.frame.min.y).max(1))
                    }
                } else {
                    size.y
                };
                if w.clamp_shrink_past_display
                    && let Some(bounds) = display_bounds
                    && size.y < w.frame.height()
                    && w.frame.max.y > bounds.max.y
                {
                    height = (size.y + 50).min(w.frame.height());
                }
                w.frame.max = w.frame.min + Size::new(width, height);
                let frame = w.frame;
                inner.geometry_ops.push((id, "resize", frame));
            }
        });

        let s = self.clone();
        mw.expect_reposition()
            .returning(move |origin| s.move_window(id, origin));

        let s = self.clone();
        mw.expect_queue_position().returning(move |origin| {
            let s = s.clone();
            Some(PositionWrite::new(move || {
                s.move_window(id, origin);
                WriteOutcome::Answered
            }))
        });

        let s = self.clone();
        mw.expect_focus_with_raise().returning(move |_psn| {
            s.inner
                .force_write()
                .focus_ops
                .push(MockFocusOp::FocusWithRaise(id));
            s.focus_window(id);
        });

        let s = self.clone();
        mw.expect_title().returning(move || {
            Ok(s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.title.clone())
                .unwrap_or_default())
        });
        // The mock reads its title from shared state every time, so there's
        // nothing to invalidate — but the call still needs an expectation.
        mw.expect_invalidate_title().return_const(());

        let s = self.clone();
        mw.expect_is_minimized().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .is_some_and(|w| w.minimized)
        });

        let s = self.clone();
        mw.expect_update_frame().returning(move || {
            let mut inner = s.inner.force_write();
            let Some(w) = inner.windows.get_mut(&id) else {
                return Err(Error::InvalidWindow);
            };
            if w.cached_origin.is_some() {
                w.cached_origin = Some(w.frame.min);
            }
            Ok(w.frame)
        });

        let s = self.clone();
        mw.expect_identifier().returning(move || {
            Ok(s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.identifier.clone())
                .unwrap_or_default())
        });

        let s = self.clone();
        // Cached after the first successful read, like `WindowOS::role`, so a
        // closed window keeps reporting its role here too.
        let cached_role = Arc::new(OnceLock::<String>::new());
        mw.expect_role().returning(move || {
            if let Some(role) = cached_role.get() {
                return Ok(role.clone());
            }
            let role = s
                .inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.role.clone())
                .ok_or_else(|| crate::errors::Error::Generic(format!("window {id} not found")))?;
            if role != accessibility_sys::kAXUnknownRole {
                let _ = cached_role.set(role.clone());
            }
            Ok(role)
        });

        let s = self.clone();
        mw.expect_is_alive().returning(move || {
            let inner = s.inner.force_read();
            !inner.ax_asleep && inner.windows.contains_key(&id)
        });

        let s = self.clone();
        // An empty subrole models a window without an `AXSubrole` attribute,
        // which AX reports as an error rather than an empty string.
        let cached_subrole = Arc::new(OnceLock::<String>::new());
        mw.expect_subrole().returning(move || {
            if let Some(subrole) = cached_subrole.get() {
                return Ok(subrole.clone());
            }
            let subrole = s
                .inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.subrole.clone())
                .filter(|subrole| !subrole.is_empty())
                .ok_or_else(|| {
                    crate::errors::Error::Generic(format!("window {id} has no subrole"))
                })?;
            if subrole != accessibility_sys::kAXUnknownSubrole {
                let _ = cached_subrole.set(subrole.clone());
            }
            Ok(subrole)
        });

        let s = self.clone();
        mw.expect_horizontal_padding().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.horizontal_padding)
                .unwrap_or_default()
        });

        let s = self.clone();
        mw.expect_vertical_padding().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .map(|w| w.vertical_padding)
                .unwrap_or_default()
        });

        let s = self.clone();
        mw.expect_is_full_screen().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .is_some_and(|w| w.is_full_screen)
        });

        let s = self.clone();
        mw.expect_is_resizable().returning(move || {
            !s.inner
                .force_read()
                .windows
                .get(&id)
                .is_some_and(|w| w.fixed_size && !w.is_full_screen)
        });

        let s = self.clone();
        mw.expect_border_radius().returning(move || {
            s.inner
                .force_read()
                .windows
                .get(&id)
                .and_then(|w| w.border_radius)
        });

        // Fill in remaining defaults
        mw.expect_element().return_const(None);
        let s = self.clone();
        mw.expect_raise_without_focus()
            .returning(move || s.inner.force_write().raised.push(id));

        // Focusing without raising still moves the OS focus, it just leaves the
        // window order alone. Only the app's idea of its focused window changes
        // here: the notification that follows in the real thing is what
        // `focus_window` models, and callers of this already act on their own
        // request. Dropping even this much left the app reporting the previous
        // window, which made `window_focused_trigger` discard events for the
        // window that had actually been focused.
        let s = self.clone();
        mw.expect_deactivate_window().returning(move |_psn| {
            s.inner
                .force_write()
                .focus_ops
                .push(MockFocusOp::Deactivate(id));
        });

        let s = self.clone();
        mw.expect_focus_without_raise()
            .returning(move |_psn, activate| {
                s.inner
                    .force_write()
                    .focus_ops
                    .push(MockFocusOp::FocusWithoutRaise { id, activate });
                s.set_focused_window(id);
            });
        let s = self.clone();
        mw.expect_set_padding().returning(move |padding| {
            if let Some(window) = s.inner.force_write().windows.get_mut(&id) {
                match padding {
                    WindowPadding::Horizontal(padding) => window.padding_set.0 = Some(padding),
                    WindowPadding::Vertical(padding) => window.padding_set.1 = Some(padding),
                }
            }
        });

        Window::new(Box::new(mw))
    }

    pub fn create_application(&self, pid: Pid) -> Application {
        let s = self.clone();
        self.create_application_with_observer(pid, move || {
            *s.inner.force_write().app_observes.entry(pid).or_default() += 1;
            let delay = s
                .inner
                .force_read()
                .apps
                .get(&pid)
                .map_or(Duration::ZERO, |app| app.observe_delay);
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            Ok(!s.is_unresponsive(pid))
        })
    }

    pub fn is_unresponsive(&self, pid: Pid) -> bool {
        let inner = self.inner.force_read();
        inner.apps.get(&pid).is_some_and(|app| app.unresponsive)
    }

    fn probe_answer(&self, pid: Pid) -> bool {
        let inner = self.inner.force_read();
        inner
            .apps
            .get(&pid)
            .is_none_or(|app| app.probe_answers.unwrap_or(!app.unresponsive))
    }

    pub fn create_application_with_observer(
        &self,
        pid: Pid,
        observe: impl FnMut() -> crate::errors::Result<bool> + Send + 'static,
    ) -> Application {
        let mut ma = MockApplicationApi::new();
        let s = self.clone();

        ma.expect_pid().return_const(pid);
        ma.expect_psn()
            .returning(move || s.inner.force_read().apps.get(&pid).map(|a| a.psn).unwrap());

        let s = self.clone();
        ma.expect_focused_window_id().returning(move || {
            s.inner
                .force_read()
                .apps
                .get(&pid)
                .and_then(|a| a.focused_window_id)
                .ok_or(Error::InvalidWindow)
        });

        let s = self.clone();
        ma.expect_focused_window().returning(move |_config| {
            *s.inner.force_write().app_reads.entry(pid).or_default() += 1;
            let inner = s.inner.force_read();
            let focused_id = inner.apps.get(&pid).and_then(|a| a.focused_window_id)?;
            if inner.windows.contains_key(&focused_id) {
                Some(s.create_window(focused_id))
            } else {
                None
            }
        });

        let s = self.clone();
        ma.expect_bundle_id().returning(move || {
            s.inner
                .force_read()
                .apps
                .get(&pid)
                .map(|a| a.bundle_id.clone())
        });

        let name = self
            .inner
            .force_read()
            .apps
            .get(&pid)
            .map(|a| a.name.clone())
            .unwrap();
        ma.expect_name().return_const(name);

        let s = self.clone();
        ma.expect_is_frontmost().returning(move || {
            s.inner
                .force_read()
                .apps
                .get(&pid)
                .is_some_and(|a| a.is_frontmost)
        });

        let s = self.clone();
        ma.expect_connection().returning(move || {
            s.inner
                .force_read()
                .apps
                .get(&pid)
                .and_then(|a| a.connection)
        });

        ma.expect_observe().returning(observe);
        ma.expect_observe_window().returning(|_| Ok(true));
        ma.expect_unobserve_window().return_const(());
        let s = self.clone();
        let window_ids = move || {
            let inner = s.inner.force_read();
            inner
                .windows
                .values()
                .filter(|w| w.pid == pid)
                .map(|w| w.id)
                .chain(
                    inner
                        .stale_window_ids
                        .iter()
                        .filter(|&(_, &owner)| owner == pid)
                        .map(|(&id, _)| id),
                )
                .collect::<Vec<_>>()
        };

        let (s, ids) = (self.clone(), window_ids.clone());
        ma.expect_window_list().returning(move |_| {
            *s.inner.force_write().app_reads.entry(pid).or_default() += 1;
            if s.is_unresponsive(pid) {
                return Vec::new();
            }
            ids().into_iter().map(|id| s.create_window(id)).collect()
        });

        let (s, ids) = (self.clone(), window_ids.clone());
        ma.expect_ax_window_ids().returning(move || {
            let background = s.inner.force_read().background_tabs.clone();
            ids()
                .into_iter()
                .filter(|id| !background.contains(id))
                .collect()
        });

        Application::new(Box::new(ma))
    }

    #[allow(clippy::too_many_lines)]
    pub fn create_window_manager(&self) -> MockWindowManagerApi {
        let mut wm = MockWindowManagerApi::new();

        wm.expect_dim_windows().returning(|_, _| ());

        let s = self.clone();
        wm.expect_window_is_unordered().returning(move |window_id| {
            let inner = s.inner.force_read();
            inner.unordered_windows.contains(&window_id) || !inner.windows.contains_key(&window_id)
        });

        let s = self.clone();
        wm.expect_screen_locked()
            .returning(move || s.inner.force_read().screen_locked);

        let s = self.clone();
        wm.expect_displays_unsettled().returning(move || {
            let inner = s.inner.force_read();
            inner.displays.is_empty() || inner.displays.values().any(|d| d.workspaces.is_empty())
        });

        let s = self.clone();
        wm.expect_active_display_id()
            .returning(move || Ok(s.inner.force_read().active_display_id));

        let s = self.clone();
        wm.expect_active_display_space().returning(move |id| {
            s.inner
                .force_read()
                .displays
                .get(&id)
                .map(|d| d.current_workspace)
                .filter(|&ws| ws != 0)
                .ok_or(Error::InvalidWindow)
        });

        let s = self.clone();
        wm.expect_is_fullscreen_space()
            .returning(move |display_id| {
                let inner = s.inner.force_read();
                inner.displays.get(&display_id).is_some_and(|display| {
                    inner.fullscreen_spaces.contains(&display.current_workspace)
                })
            });

        let s = self.clone();
        wm.expect_display_uuid()
            .returning(|display_id| Some(format!("display-{display_id}")));
        wm.expect_present_displays().returning(move || {
            s.inner
                .force_read()
                .displays
                .values()
                .map(|d| {
                    (
                        Display::new(d.id, d.bounds, TEST_MENUBAR_HEIGHT),
                        d.workspaces.clone(),
                    )
                })
                .collect()
        });

        let s = self.clone();
        wm.expect_find_existing_application_windows()
            .returning(move |app, spaces, _config| {
                let pid = app.pid();
                let mut windows = s
                    .inner
                    .force_read()
                    .windows
                    .values()
                    .filter_map(|w| {
                        (w.pid == pid
                            && (spaces.contains(&w.workspace_id)
                                || w.extra_workspaces.iter().any(|ws| spaces.contains(ws))))
                        .then_some(s.create_window(w.id))
                    })
                    .collect::<Vec<_>>();
                windows.sort_unstable_by_key(|window| window.id());
                Ok((windows, vec![]))
            });

        let s = self.clone();
        wm.expect_windows_in_workspace()
            .returning(move |workspace_id| {
                let mut windows = s
                    .inner
                    .force_read()
                    .windows
                    .values()
                    .filter_map(|w| {
                        (w.workspace_id == workspace_id
                            || w.extra_workspaces.contains(&workspace_id))
                        .then_some(w.id)
                    })
                    .collect::<Vec<_>>();
                // Sort the windows to keep the tests consistent
                windows.sort_unstable();
                Ok(windows)
            });

        let s = self.clone();
        wm.expect_windows_on_screen().returning(move || {
            let windows = s
                .inner
                .force_read()
                .windows
                .iter()
                .filter_map(|(id, window)| window.visible.then_some(id))
                .copied()
                .collect::<Vec<_>>();
            Some(windows)
        });

        let s = self.clone();
        wm.expect_probe_accessibility().returning(move |pid| {
            let s = s.clone();
            *s.inner.force_write().app_probes.entry(pid).or_default() += 1;
            bevy::tasks::AsyncComputeTaskPool::get().spawn(async move { s.probe_answer(pid) })
        });

        let s = self.clone();
        wm.expect_window_owner().returning(move |window_id| {
            let inner = s.inner.force_read();
            inner
                .windows
                .get(&window_id)
                .map(|w| w.pid)
                .or_else(|| inner.stale_window_ids.get(&window_id).copied())
        });

        let s = self.clone();
        wm.expect_warp_mouse()
            .returning(move |origin| s.inner.force_write().cursor_position = origin);

        let s = self.clone();
        wm.expect_cursor_position()
            .returning(move || Some(origin_to(s.inner.force_read().cursor_position)));

        let s = self.clone();
        wm.expect_current_modifiers()
            .returning(move || s.inner.force_read().current_modifiers);

        wm.expect_dim_windows().return_const(());

        let s = self.clone();
        wm.expect_find_window_at_point().returning(move |at_point| {
            let point = origin_from(*at_point);
            s.inner
                .force_read()
                .windows
                .iter()
                .find_map(|(id, window)| window.frame.contains(point).then_some(id))
                .ok_or(Error::NotFound(format!("no window found at point {point}")))
                .copied()
        });

        wm
    }

    pub fn create_process(&self, pid: Pid) -> MockProcessApi {
        let mut mp = MockProcessApi::new();
        let s = self.clone();

        let (name, bundle_id) = {
            let inner = self.inner.force_read();
            let app = inner.apps.get(&pid).unwrap();
            (app.name.clone(), app.bundle_id.clone())
        };
        mp.expect_name().return_const(name);

        mp.expect_pid().return_const(pid);
        mp.expect_psn()
            .returning(move || s.inner.force_read().apps.get(&pid).map(|a| a.psn).unwrap());
        mp.expect_is_observable().returning(|| true);
        mp.expect_bundle_id().return_const(Some(bundle_id));
        mp.expect_ready().return_const(true);
        mp.expect_force_manage().return_const(());

        mp
    }
}

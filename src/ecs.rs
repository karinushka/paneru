use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use bevy::MinimalPlugins;
use bevy::app::App as BevyApp;
use bevy::app::{AppExit, First, Last, PostUpdate, PreUpdate, Startup};
use bevy::ecs::change_detection::DetectChanges;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::{Message, MessageReader, Messages};
use bevy::ecs::query::{Added, Changed, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::SystemCondition;
use bevy::ecs::schedule::common_conditions::{not, on_message, resource_changed, resource_exists};
use bevy::ecs::schedule::{ScheduleLabel as _, SingleThreadedExecutor, SystemSet};
use bevy::ecs::system::{Commands, EntityCommands, Local, Query, Res, SystemId};
use bevy::prelude::Event as BevyEvent;
use bevy::tasks::Task;
use bevy::time::Timer;
use bevy::time::common_conditions::on_timer;
use bevy::time::{Time, Virtual};
use bevy::{
    app::Update,
    ecs::{component::Component, entity::Entity, schedule::IntoScheduleConfigs},
};
use derive_more::{Deref, DerefMut};
use tracing::{Level, error, instrument, warn};

use crate::commands::register_commands;
use crate::config::snippet::SnippetDialect;
use crate::config::{CONFIGURATION_FILE, Config, InitialWindowWidth, WindowParams};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::PaneruState;
use crate::errors::Result;
use crate::events::{Event, EventSender, InputEvent, OverviewEvent};
#[cfg(feature = "lua")]
use crate::lua;
use crate::manager::position_writer::ThreadedWriter;
use crate::manager::{
    Application, Origin, PositionWriter, ProcessApi, Size, Window, WindowManager, WindowManagerApi,
    WindowManagerOS,
};
use crate::overlay::{FlashMessageManager, OverlayManager, TabIndicatorManager};
use crate::platform::{Modifiers, PlatformCallbacks, WinID, WorkspaceId};

pub mod desktop;
pub mod display;
pub(crate) mod drag;
pub mod focus;
pub mod layout;
pub mod layout_ops;
pub mod mouse;
pub mod overview;
pub mod params;
pub(crate) mod restore;
pub mod script_state;
pub mod scroll;
pub(crate) mod setups;
pub mod state;
pub(crate) mod systems;
mod triggers;
pub mod workspace;

// Shared by the Lua reload system so a `paneru.setup{...}` reload applies the
// same menubar/passthrough side effects as a TOML reload.
#[cfg(feature = "lua")]
pub(crate) use triggers::apply_config_side_effects;

/// Drains `reader` in full and returns whether any unread message satisfied `predicate`.
///
/// Use this inside `run_if` conditions instead of bare `reader.read().any(...)`:
/// `.any(...)` stops advancing the reader's cursor at the first match, leaving
/// trailing messages from the same batch unread until the next tick.
pub(crate) fn drain_any_message<M: Message>(
    reader: &mut MessageReader<M>,
    predicate: impl FnMut(&M) -> bool,
) -> bool {
    let matched = reader.read().any(predicate);
    reader.clear();
    matched
}

/// Work that must precede Bevy's clock update in [`First`].
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum FirstSet {
    /// Answer pending Lua queries and pump OS events before sampling time.
    Pump,
}

/// Deterministic execution phases for the [`PreUpdate`] schedule.
///
/// Bevy's topological sort breaks ties between unconstrained systems using its
/// internal node-insertion order, and `DagGroups::flatten` uses `swap_remove`
/// whenever a system tuple carries a `.run_if(...)` condition (creating an
/// anonymous set). Codifying explicit phase sets guarantees that adding or
/// modifying a `.run_if(...)` anywhere in the schedule can never permute
/// unrelated systems.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PreUpdateSet {
    /// Split high-rate pointer/gesture events out of `Messages<Event>` before
    /// command and trigger readers iterate the main queue.
    Demux,
    /// Process commands, display changes, and window creation events pumped this
    /// frame.
    Dispatch,
}

/// Deterministic execution phases for the [`Update`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpdateSet {
    /// Pointer and touchpad gesture handling (`MouseEventsPlugin`,
    /// `ScrollEventsPlugin`).
    Input,
    /// OS event triggers, external window move/resize frame sync, and workspace
    /// switching / cleanup handlers.
    Events,
    /// Startup and runtime process/application/window spawning, default sizing,
    /// floating-rule classification, and initial workspace strip population.
    Spawn,
    /// Focus event handling and focus-driven window size verification.
    Focus,
    /// Workspace visibility restoration (`show_active_workspace`). Runs after
    /// `Events`, `Spawn`, and `Focus` have flushed any `ActiveWorkspaceMarker`
    /// additions, and before `Layout` so newly unparked strips have their
    /// on-screen `Position` before window layout positions are computed.
    Workspace,
    /// Tiling layout calculation (`LayoutEventsPlugin`).
    Layout,
    /// Timers, marker cleanup, state persistence, and Lua event forwarding.
    Housekeeping,
}

/// Deterministic execution phases for the [`PostUpdate`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PostUpdateSet {
    /// Interpolate and commit window positions and sizes to the OS.
    Animate,
    /// Update dim overlays, flash messages, mouse-follows-focus, and menu bar.
    Ui,
    /// Clean up destroyed workspaces, save preferences, and broadcast state.
    Bookkeeping,
}

type OverlayStripChanged<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<ActiveWorkspaceMarker>,
        Or<(Changed<LayoutStrip>, Added<Scrolling>)>,
    ),
>;

type OverlayFocusedMoved<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<FocusedMarker>,
        Or<(Changed<Position>, Changed<Bounds>)>,
    ),
>;

type TabIndicatorWindowMoved<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<Window>,
        Without<Unmanaged>,
        Or<(Changed<Position>, Changed<Bounds>)>,
    ),
>;

/// Registers the Bevy systems for the `WindowManager`.
/// This function adds various systems to the `Update` schedule, including event dispatchers,
/// process/application/window lifecycle management, animation, and periodic watchers.
///
/// # Arguments
///
/// * `app` - The Bevy application to register the systems with.
#[allow(clippy::too_many_lines)]
pub fn register_systems(app: &mut bevy::app::App) {
    const CLOSED_WINDOW_CHECK_FREQ: Duration = Duration::from_secs(1);
    const UNORDERED_WINDOW_SWEEP_FREQ: Duration = Duration::from_secs(5);
    const LOW_POWER_MODE_CHECK: Duration = Duration::from_mins(1);
    const APP_OBSERVABILITY_CHECK_FREQ: Duration = Duration::from_millis(200);

    let not_swiping = |scrolling: Query<&Scrolling, With<ActiveWorkspaceMarker>>| {
        scrolling
            .iter()
            .next()
            .is_none_or(|marker| !marker.is_user_swiping)
    };
    #[allow(clippy::too_many_arguments)]
    let overlays_dirty = |config: Option<Res<Config>>,
                          theme: Option<Res<SystemTheme>>,
                          mission_control: Option<Res<MissionControlActive>>,
                          drag: Option<Res<drag::WindowDrag>>,
                          mut was_dragging: Local<bool>,
                          strip_changed: OverlayStripChanged,
                          mut scrolling_removed: RemovedComponents<Scrolling>,
                          focus_gained: Query<(), Added<FocusedMarker>>,
                          mut focus_removed: RemovedComponents<FocusedMarker>,
                          workspace_changed: Query<(), Added<ActiveWorkspaceMarker>>,
                          focused_moved: OverlayFocusedMoved| {
        let scrolling_ended = scrolling_removed.read().count() > 0;
        let focus_lost = focus_removed.read().count() > 0;
        let dragging = drag.is_some_and(|drag| drag.dragging());
        let drag_toggled = dragging != *was_dragging;
        *was_dragging = dragging;
        let Some(config) = config else {
            return false;
        };
        let enabled = config.has_dim_inactive_color() || config.border_active_window();
        config.is_changed()
            || (enabled
                && (drag_toggled
                    || (!dragging
                        && (theme.is_some_and(|theme| theme.is_changed())
                            || mission_control.is_some_and(|mc| mc.is_changed())
                            || scrolling_ended
                            || !strip_changed.is_empty()
                            || !focus_gained.is_empty()
                            || focus_lost
                            || !workspace_changed.is_empty()
                            || !focused_moved.is_empty()))))
    };
    // Not gated on dimming/borders being enabled, unlike the dim overlay.
    let tab_indicators_dirty =
        |config: Option<Res<Config>>,
         menubar: Option<Res<crate::menubar::MenuBarVisibility>>,
         mission_control: Option<Res<MissionControlActive>>,
         active_strips: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
         strip_changed: OverlayStripChanged,
         mut scrolling_removed: RemovedComponents<Scrolling>,
         focus_gained: Query<(), Added<FocusedMarker>>,
         workspace_changed: Query<(), Added<ActiveWorkspaceMarker>>,
         window_moved: TabIndicatorWindowMoved| {
            let scrolling_ended = scrolling_removed.read().count() > 0;
            let Some(config) = config else {
                return false;
            };
            config.is_changed()
                || (config.tab_indicator_enabled()
                    && (menubar.is_some_and(|mb| mb.is_changed())
                        || mission_control.is_some_and(|mc| mc.is_changed())
                        || scrolling_ended
                        || !strip_changed.is_empty()
                        || !workspace_changed.is_empty()
                        || (active_strips.iter().any(LayoutStrip::has_tabbed_stacks)
                            && (!focus_gained.is_empty() || !window_moved.is_empty()))))
        };
    let native_tabs_enabled =
        |config: Option<Res<Config>>| config.is_none_or(|config| config.native_tabs_enabled());
    let not_exiting =
        |exit: Option<Res<Messages<AppExit>>>| exit.is_none_or(|exit| exit.is_empty());

    app.configure_sets(
        First,
        FirstSet::Pump
            .after(bevy::ecs::message::MessageUpdateSystems)
            .before(bevy::time::TimeSystems),
    );
    app.configure_sets(
        PreUpdate,
        (PreUpdateSet::Demux, PreUpdateSet::Dispatch).chain(),
    );
    app.configure_sets(
        Update,
        (
            UpdateSet::Input,
            UpdateSet::Events,
            UpdateSet::Spawn,
            UpdateSet::Focus,
            UpdateSet::Workspace,
            UpdateSet::Layout,
            UpdateSet::Housekeeping,
        )
            .chain(),
    );
    app.configure_sets(
        PostUpdate,
        (
            PostUpdateSet::Animate,
            PostUpdateSet::Ui,
            PostUpdateSet::Bookkeeping,
        )
            .chain(),
    );

    app.add_systems(
        Startup,
        (
            systems::gather_displays,
            systems::gather_initial_processes,
            systems::initialise_workspaces,
        )
            .chain(),
    );
    // Registered with `add_message`, not `init_resource`, so the buffer is
    // double-buffered and dropped after a frame like any other message stream.
    app.add_message::<InputEvent>();
    app.add_message::<OverviewEvent>();
    app.add_message::<RecheckFrameEvent>();
    // Sample Bevy time after the blocking OS wait, so this frame uses its own
    // elapsed interval rather than the previous frame's sleep.
    app.add_systems(
        First,
        systems::pump_events
            .in_set(FirstSet::Pump)
            .run_if(not_exiting),
    );
    app.add_systems(
        PreUpdate,
        (
            systems::demux_input_events
                .in_set(PreUpdateSet::Demux)
                .run_if(on_message::<Event>),
            (
                systems::settle_position_writes::<Without<CommitAfterWrite>>,
                systems::recheck_settled_frames,
            )
                .chain()
                .in_set(PreUpdateSet::Demux),
            // Read creation notifications in the same frame that pumps them.
            // Otherwise an idle pump can wait up to its next timeout before
            // the first resize of a newly visible window.
            systems::window_creation_event
                .in_set(PreUpdateSet::Dispatch)
                .run_if(on_message::<Event>),
            systems::take_instant_moves
                .in_set(PreUpdateSet::Dispatch)
                .run_if(systems::has_instant_moves_event),
        ),
    );
    app.init_resource::<systems::InstantMoves>();
    app.add_systems(
        Update,
        (
            (
                systems::window_resized_update_frame,
                systems::window_moved_update_frame,
            )
                .chain()
                .run_if(on_message::<Event>.or_eager(on_message::<RecheckFrameEvent>))
                .run_if(not_swiping),
            workspace::verify_pending_destroys
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            workspace::cleanup_unordered_windows
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(UNORDERED_WINDOW_SWEEP_FREQ)),
            systems::regroup_stray_native_tabs
                .run_if(native_tabs_enabled)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(not(resource_exists::<restore::SessionRestore>))
                .run_if(|reconcile: Res<display::DisplayReconcileState>| reconcile.is_idle())
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::auto_discover_unmanaged_focused_windows.run_if(on_message::<Event>),
            systems::retry_front_switch,
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        (
            systems::retry_application_observers.run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::await_accessibility.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::recover_windowless_applications
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::add_launched_process.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::add_launched_application.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            (
                systems::add_existing_process,
                systems::add_existing_application,
            )
                .chain()
                .run_if(resource_exists::<Initializing>),
            (
                triggers::apply_window_defaults,
                systems::detect_tabbed_windows.run_if(native_tabs_enabled),
                triggers::apply_window_positions,
            )
                .chain()
                .after(systems::add_launched_application)
                .after(systems::add_existing_application)
                .after(systems::await_accessibility),
            systems::finish_setup
                .after(triggers::apply_window_positions)
                .run_if(resource_exists::<Initializing>)
                .run_if(not_exiting),
        )
            .in_set(UpdateSet::Spawn),
    );
    app.init_resource::<state::StateSaveDirty>();
    app.add_systems(
        Update,
        (
            systems::fresh_marker_cleanup,
            systems::timeout_ticker,
            systems::update_low_power_state
                .run_if(resource_exists::<LowPowerMode>)
                .run_if(on_timer(LOW_POWER_MODE_CHECK)),
            restore::tick_restore_grace.run_if(resource_exists::<restore::SessionRestore>),
            state::mark_state_dirty.run_if(not(resource_exists::<Initializing>)),
            state::periodic_state_save
                .run_if(resource_exists::<state::LayoutStateFile>)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(|dirty: Res<state::StateSaveDirty>| dirty.0)
                .run_if(on_timer(Duration::from_mins(5))),
            state::cleanup_on_exit
                .run_if(resource_exists::<state::LayoutStateFile>)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_message::<AppExit>),
            script_state::periodic_script_state_save.run_if(on_timer(Duration::from_mins(5))),
            script_state::script_state_cleanup_on_exit.run_if(on_message::<AppExit>),
        )
            .in_set(UpdateSet::Housekeeping),
    );
    app.add_systems(
        PostUpdate,
        (
            systems::animate_entities,
            systems::animate_resize_entities,
            systems::settle_position_writes::<With<CommitAfterWrite>>,
            systems::commit_window_shrink.run_if(not(resource_exists::<Initializing>)),
            systems::commit_window_position.run_if(not(resource_exists::<Initializing>)),
            systems::verify_window_position.run_if(not(resource_exists::<Initializing>)),
            systems::commit_window_size.run_if(not(resource_exists::<Initializing>)),
            systems::finish_deferred_commits,
            systems::restore_enhanced_ui.run_if(crate::manager::enhanced_ui_restore_pending),
        )
            .chain()
            .in_set(PostUpdateSet::Animate),
    );
    app.add_systems(
        PostUpdate,
        (
            (
                systems::update_overlays.run_if(overlays_dirty),
                systems::update_flash_messages,
            )
                .chain(),
            crate::menubar::update_menu_bar.run_if(
                crate::menubar::menu_bar_dirty
                    .or_eager(crate::menubar::menu_viewport_dirty)
                    .or_eager(resource_changed::<Config>)
                    .or_eager(resource_changed::<desktop::DesktopCensus>)
                    .or_eager(resource_changed::<desktop::DesktopBridgeState>)
                    .or_eager(resource_changed::<crate::menubar::MenuBarVisibility>),
            ),
            systems::update_tab_indicators.run_if(tab_indicators_dirty),
        )
            .in_set(PostUpdateSet::Ui),
    );
    // The runner exits only once the whole frame has run, so cleanup has to
    // come after every system that writes window frames, or a running
    // animation overwrites the frames it restores.
    app.add_systems(
        Last,
        (systems::stop_position_writes, systems::cleanup_on_exit)
            .chain()
            .run_if(on_message::<AppExit>),
    );
}

/// Registers all the event triggers for the window manager.
pub fn register_triggers(app: &mut bevy::app::App) {
    app.init_resource::<triggers::ConfirmedAppFocus>();
    app.add_systems(
        PreUpdate,
        triggers::invalidate_window_title
            .in_set(PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>),
    );
    let resize_verify_needed = |mut removed: RemovedComponents<ResizeMarker>,
                                deferred: Query<
        (),
        (With<PendingResizeVerify>, Without<PendingPositionWrite>),
    >| { removed.read().count() > 0 || !deferred.is_empty() };
    let focus_trigger_needed =
        on_message::<Event>.or_eager(|confirmed: Option<Res<triggers::ConfirmedAppFocus>>| {
            confirmed.is_some_and(|confirmed| !confirmed.is_empty())
        });
    app.add_systems(
        Update,
        (
            (
                triggers::front_switched_trigger,
                triggers::mission_control_trigger,
                triggers::application_event_trigger,
                triggers::dispatch_application_messages,
                triggers::window_destroyed_trigger,
                triggers::refresh_configuration_trigger,
                triggers::theme_change_trigger,
            )
                .run_if(on_message::<Event>),
            triggers::refresh_window_padding
                .after(triggers::refresh_configuration_trigger)
                .run_if(resource_changed::<Config>)
                .run_if(not(resource_exists::<Initializing>)),
            triggers::window_resize_verifier.run_if(resize_verify_needed),
            triggers::settle_refused_resize.after(triggers::window_resize_verifier),
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        triggers::window_focused_trigger
            .in_set(UpdateSet::Focus)
            .before(focus::fix_window_size_on_focus)
            .run_if(focus_trigger_needed),
    );
    app.add_observer(triggers::window_unmanaged_trigger)
        .add_observer(triggers::window_managed_trigger)
        .add_observer(triggers::window_minimized_trigger)
        .add_observer(triggers::spawn_window_trigger)
        .add_observer(triggers::send_message_trigger)
        .add_observer(triggers::window_removal_trigger)
        .add_observer(triggers::cleanup_timeout_trigger)
        .add_observer(triggers::record_resize_anchor)
        .add_observer(restore::restore_window_state);
}

/// Marker component for the currently focused window.
#[derive(Component)]
pub struct FocusedMarker;

#[derive(Component)]
pub struct ActiveWorkspaceMarker;

#[derive(Component)]
pub struct SelectedVirtualMarker;

#[derive(Component)]
pub struct FlashMessage(pub String);

/// Marker component for the currently active display.
#[derive(Component)]
pub struct ActiveDisplayMarker;

/// Marker component signifying a freshly created process, application, or window.
#[derive(Component)]
pub struct FreshMarker;

/// Marker component used to gather existing processes and windows during initialization.
#[derive(Component)]
pub struct ExistingMarker;

/// Component representing a request to reposition a window.
#[derive(Component, Debug, Deref, DerefMut)]
pub struct RepositionMarker(pub Origin);

/// Component representing a request to resize a window.
#[derive(Component, Debug, Deref, DerefMut)]
pub struct ResizeMarker(pub Size);

/// A window whose app had not applied the requested size when its resize
/// animation ended. A slow app may still apply it, so the window counts as
/// having refused it only once the timer runs out.
#[derive(Component, Debug)]
pub struct AwaitResize {
    pub timer: Timer,
    pub requested: Size,
    /// Where the refused resize placed the window's left edge. Once anything
    /// else moves the window, the wait no longer applies.
    pub x: i32,
    /// The window's `ResizeAnchor`, relative to `x`.
    pub anchor_offset: i32,
}

/// The horizontal center a window had before its current run of resizes. The
/// layout keeps a resizing window centered on it, so a size the app refuses
/// puts the window back where it was.
#[derive(Component, Debug)]
pub struct ResizeAnchor(pub i32);

/// A window whose last move is still with the [`PositionWriter`]. Its real
/// frame trails [`Position`], so systems neither read that frame nor resize
/// the window until the move has landed.
///
/// [`PositionWriter`]: crate::manager::PositionWriter
#[derive(Component)]
pub struct PendingPositionWrite;

/// A window that also needs a resize, found while a move was still pending.
/// Position and size are committed together once the move has landed.
#[derive(Component)]
pub struct CommitAfterWrite;

/// The app reported a move that was not read, because the window or its strip
/// was still moving. The frame is read once everything has settled.
#[derive(Component)]
pub struct RecheckPosition;

/// Like [`RecheckPosition`], for a reported resize.
#[derive(Component)]
pub struct RecheckSize;

/// Deferred [`VerifyWindowSize`] check queued when a window gained focus while
/// a position write was still pending. Kept separate from [`RecheckSize`] so it
/// never fabricates a `WindowResized` event or triggers edge-resize strip shifts.
#[derive(Component)]
pub struct PendingSizeVerify;

/// Deferred resize verification queued when `ResizeMarker` finished while a
/// position write was still pending.
#[derive(Component)]
pub struct PendingResizeVerify;

/// Internal recheck requests emitted by [`systems::recheck_settled_frames`]
/// once a window and the layout have come to rest. Kept off the global
/// [`Event`] stream so Lua hooks and query subscribers do not receive
/// duplicate `WindowMoved` / `WindowResized` notifications.
#[derive(Message)]
pub(crate) enum RecheckFrameEvent {
    Moved(WinID),
    Resized(WinID),
}

/// Marker component indicating that windows around the marked entity need to be reshuffled.
#[derive(Component)]
pub struct ReshuffleAroundMarker;

/// Marker component requesting that the strip scroll *minimally* to keep the
/// entity's NEW layout position inside the viewport. Unlike
/// [`ReshuffleAroundMarker`], this does not anchor the entity to its old visual
/// position — if the new layout slot is already on-screen, the strip is left
/// alone and the entity is free to slide there. Only when the new slot would
/// fall off the edge does the strip scroll just enough to expose it.
#[derive(Component)]
pub struct EnsureVisibleMarker {
    /// Assign the corrected scroll directly instead of animating toward it.
    /// Needed for the one-tick-delayed correction issued after a virtual
    /// workspace restore (`show_active_workspace`): its own `ensure_visible`
    /// call is skipped on the activation tick by
    /// `ensure_visible_in_strip`'s `is_added(ActiveWorkspaceMarker)` guard,
    /// so by the time it actually runs (the next tick), it has no way to
    /// tell this apart from an ordinary reshuffle-driven correction — which
    /// must keep animating regardless of `virtual_workspace_animations`.
    /// `false` for every other caller, which should keep animating.
    pub snap: bool,
}

/// Marks a [`LayoutStrip`](crate::ecs::layout::LayoutStrip) whose offset was
/// placed deliberately by the user (`Operation::Center`, `Operation::Snap`)
/// rather than derived from a window frame. While it is present and still
/// current, `reshuffle_layout_strip` leaves the offset alone — edge invariant
/// included — for any window that is already fully visible.
///
/// Currency is a value comparison, not change detection: the animator writes
/// `Position` every frame and `layout_sizes_changed` turns that into a
/// `LayoutStrip` change, so a tick would go stale immediately. `signature`
/// holds the ordered column tops with their target widths, which survives
/// scrolling and tab reordering but not an add, remove, reorder or resize.
#[derive(Component, Debug)]
pub struct ManualStripOffset {
    pub signature: Vec<(Entity, i32)>,
}

#[derive(Component, Debug)]
pub struct Scrolling {
    pub velocity: f64,
    pub position: f64,
    /// When true, the user's fingers are on the trackpad.
    pub is_user_swiping: bool,
    /// Last time a physical swipe event was received.
    pub last_event: Duration,
    /// Raw trackpad swipes can pull the strip past a bound and spring back.
    pub(super) rubber_band: bool,
    pub(super) ends: Option<(f64, f64)>,
}

#[derive(Component, Clone, Debug, Default, Deref, DerefMut)]
pub struct LayoutPosition(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Position(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Bounds(pub Size);

/// The width a tiled window was given, as a share of its display's padded
/// viewport. A command, a rule or a resize by hand sets it. A size read back
/// from the app doesn't, so an app's least width on a narrow display isn't
/// carried to the next one.
#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct WidthRatio(pub f64);

/// A window whose in-flight resize a change of display dropped, setting its
/// width at once. The removal is no refusal to check: the app hasn't been
/// asked for the new width yet, so its frame would read as the old one.
#[derive(Component, Debug)]
pub struct DroppedResize;

/// Marks a window entity that is currently on a native macOS fullscreen space.
/// The window has been removed from its tiled position in the strip.
/// `order` gives the sequence in which windows went fullscreen (0, 1, 2, …)
/// so they can be navigated left-to-right in that order after the tiled strip.
#[derive(Clone, Component, Debug)]
pub struct NativeFullscreenMarker {
    pub layout_strip: Entity,
    pub workspace_id: WorkspaceId,
    pub index: usize,
}

#[derive(Component)]
pub struct FullWidthMarker {
    pub width_ratio: f64,
}

/// Marks a window that is currently parked off-screen as an inactive member of
/// a tabbed-display stack (or transitioning into tabbed display). When the
/// window next returns to an on-screen slot, `position_layout_windows` snaps it
/// directly into place instead of animating it in from the display edge, and
/// removes the marker so subsequent strip movements animate normally.
#[derive(Component)]
pub struct ParkedTabMarker;

/// Enum component indicating the unmanaged state of a window.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unmanaged {
    /// The window is floating and not part of the tiling layout.
    Floating,
    /// The window is minimized.
    Minimized,
    /// The window is hidden.
    Hidden,
}

/// Marks a minimized or hidden window that floated before it left the screen,
/// because `Unmanaged::Minimized` or `Unmanaged::Hidden` replaced its
/// `Unmanaged::Floating`. Restoring the window floats it again instead of
/// tiling it.
#[derive(Component, Debug)]
pub struct FloatsWhenRestored;

/// Attached to a window whose `Event::WindowDestroyed` was deferred while the
/// screen was locked or displays were unsettled. Once unlocked and settled,
/// `cleanup_unordered_windows` verifies liveness with a bounded attempt budget
/// so floating, minimized/hidden, and native-tabbed windows that genuinely
/// closed during the transition are still reaped without continuous AX polling.
#[derive(Component, Debug)]
pub struct PendingDestroyCheck {
    remaining_checks: u8,
}

impl PendingDestroyCheck {
    const MAX_CHECKS: u8 = 3;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            remaining_checks: Self::MAX_CHECKS,
        }
    }

    /// Consumes one post-settle liveness check and returns `true` when the
    /// budget is exhausted and the marker should be removed.
    pub fn consume_attempt(&mut self) -> bool {
        self.remaining_checks = self.remaining_checks.saturating_sub(1);
        self.remaining_checks == 0
    }
}

/// The window a window was opened from, as the column to its right. Closing
/// it before focus moves to another column hands focus back there.
#[derive(Clone, Component, Copy, Debug)]
pub struct OpenedFrom(pub Entity);

/// The strip slot a window left when it stopped being managed, so managing it
/// again returns it there.
#[derive(Clone, Component, Copy, Debug)]
pub struct PreviousManagedStrip {
    pub workspace_id: WorkspaceId,
    pub virtual_index: u32,
    pub index: usize,
    pub rejoin: Rejoin,
}

impl PreviousManagedStrip {
    pub fn came_from(&self, strip: &LayoutStrip) -> bool {
        strip.id() == self.workspace_id && strip.virtual_index == self.virtual_index
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejoin {
    /// A restored minimized window returns to its row, even off screen.
    AnyRow,
    /// A floating window is tiled where the user is looking, so it returns to
    /// its slot only while its row is on screen.
    VisibleRow,
}

/// Wrapper component for a `ProcessApi` trait object, enabling dynamic dispatch for process-related operations within Bevy.
#[derive(Component, Deref, DerefMut)]
pub struct BProcess(pub Box<dyn ProcessApi>);

/// Component to manage a timeout, often used for delaying actions or retries.
#[derive(Component)]
pub struct Timeout {
    /// The Bevy timer instance.
    pub timer: Timer,
    /// An optional system to execute on timeout.
    pub system_id: Option<SystemId>,
    /// Optional custom expiry action. When `None`, the owning entity is
    /// despawned on timeout; when `Some`, the callback runs on the entity
    /// (e.g. removing temporary marker components without despawning the entity).
    pub on_expire: Option<fn(&mut EntityCommands)>,
}

impl Timeout {
    /// Creates a new `Timeout` with a specified duration and an optional message.
    /// The timer is set to run once.
    ///
    /// # Arguments
    ///
    /// * `duration` - The `Duration` for the timeout.
    /// * `message` - An `Option<String>` containing a message to associate with the timeout.
    ///
    /// # Returns
    ///
    /// A new `Timeout` instance.
    pub fn new(duration: Duration, message: Option<String>, commands: &mut Commands) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        let system_id = message.map(|message| {
            commands.register_system(move || {
                tracing::debug!("{message}");
            })
        });
        Self {
            timer,
            system_id,
            on_expire: None,
        }
    }

    /// Creates a timeout attached to an existing entity that removes `Timeout`
    /// and `C` when the timer expires instead of despawning the entity.
    #[must_use]
    pub fn for_component<C: Component>(duration: Duration) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        Self {
            timer,
            system_id: None,
            on_expire: Some(|entity_commands| {
                entity_commands.try_remove::<(Self, C)>();
            }),
        }
    }

    /// Creates an action timeout, which oneshots a provided system id.
    pub fn callback(duration: Duration, system_id: SystemId, commands: &mut Commands) {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        commands.spawn(Self {
            timer,
            system_id: Some(system_id),
            on_expire: None,
        });
    }
}

/// Component used as a retry mechanism for stray focus events that arrive before the target window is fully created.
#[derive(Component)]
pub struct StrayFocusEvent(pub WinID);

/// Component used as a retry mechanism when `focused_window_id()` fails during
/// an `ApplicationFrontSwitched` event (e.g. transient `kAXErrorCannotComplete`).
#[derive(Component)]
pub struct RetryFrontSwitch(pub Entity);

/// Attached to a window after a keyboard focus request to verify whether the
/// application accepted or rejected focus once the settle [`Timeout`] completes.
/// `asked_again` is set once the request has been repeated for an application
/// that had not answered the first one.
#[derive(Component, Default)]
pub struct VerifyFocus {
    pub asked_again: bool,
}

#[derive(Component)]
pub struct BruteforceWindows(Task<Vec<Window>>);

#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockPosition {
    Bottom(i32),
    Left(i32),
    Right(i32),
    Hidden,
}

#[derive(Component)]
pub struct VerifyWindowPosition {
    remaining: u8,
    /// Frames to let pass before the first check.
    wait: u8,
}

impl Default for VerifyWindowPosition {
    fn default() -> Self {
        Self {
            remaining: 3,
            wait: 0,
        }
    }
}

impl VerifyWindowPosition {
    /// For a window its strip has just finished carrying: the layout writes
    /// the window's last position on the next frame, so that is checked.
    pub fn after_slide() -> Self {
        Self {
            wait: 1,
            ..Self::default()
        }
    }

    /// Whether it is still to wait, counting the frame.
    pub fn waiting(&mut self) -> bool {
        let waiting = self.wait > 0;
        self.wait = self.wait.saturating_sub(1);
        waiting
    }

    pub fn tick(&mut self) -> bool {
        self.remaining = self.remaining.saturating_sub(1);
        self.remaining == 0
    }
}

/// Remembers an escaped origin where bounded re-park verification gave up
/// without moving the window back (e.g. an app refusing AX position writes),
/// so repeated `WindowMoved` echoes at that same coordinate do not restart
/// verification in a loop. Cleared on convergence, display refresh, un-parking,
/// or when the window becomes unmanaged, and automatically cleaned up when the
/// entity is despawned.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReparkSuppressed(pub Origin);

/// Marker attached to windows after a display change so [`focus::fix_window_size_on_focus`]
/// re-reads their OS frame once when focused instead of polling AX on every focus change.
#[derive(Component)]
pub struct VerifyWindowSize;

#[derive(Deref, DerefMut, Resource)]
pub struct LowPowerMode(pub bool);

#[derive(Resource)]
pub struct SystemTheme {
    pub is_dark: bool,
}

/// Resource to control whether window reshuffling should be skipped.
#[derive(Resource)]
pub struct SkipReshuffle(pub bool);

/// Component marking a deferred reshuffle while the mouse button is held down.
/// Spawned with a `Timeout` so it auto-despawns if the mouse-up event is lost.
#[derive(Component)]
pub struct MouseHeldMarker(pub Entity);

/// A focus change that this click causes does not move the pointer.
#[derive(Component)]
pub struct ClickFocusMarker(pub Entity);

/// Resource indicating whether Mission Control is currently active.
#[derive(Resource)]
pub struct MissionControlActive(pub bool);

/// Resource holding the `WinID` of a window that should gain focus when focus-follows-mouse is enabled.
#[derive(Resource)]
pub struct FocusFollowsMouse(pub Option<WinID>);

#[derive(Resource)]
pub struct Initializing;

/// Bevy event trigger for spawning new windows.
#[derive(BevyEvent)]
pub struct SpawnWindowTrigger(pub Vec<Window>);

#[derive(BevyEvent)]
pub struct ReadDisplayProperties(pub Entity);

#[derive(BevyEvent)]
pub struct SendMessageTrigger(pub Event);

#[derive(BevyEvent)]
pub struct RestoreWindowState;

#[derive(BevyEvent)]
pub struct RaiseWindow {
    pub entity: Entity,
    pub with_strip: bool,
}

pub trait SpawnCommandsExt {
    fn reposition_entity(&mut self, entity: Entity, origin: Origin);

    fn resize_entity(&mut self, entity: Entity, size: Size);

    /// Records the width `entity` was given. See [`WidthRatio`].
    fn set_width_share(&mut self, entity: Entity, share: f64);

    /// Removes [`FullWidthMarker`] from `entity` if present.
    fn clear_full_width(&mut self, entity: Entity);

    fn reshuffle_around(&mut self, entity: Entity);

    fn ensure_visible(&mut self, entity: Entity);

    /// Like [`SpawnCommandsExt::ensure_visible`], but `snap` controls whether
    /// `ensure_visible_in_strip`'s correction is animated or assigned
    /// directly. Only `show_active_workspace` needs this — everyone else
    /// wants the correction to keep animating.
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool);

    fn focus_entity(&mut self, entity: Entity, raise: bool);

    fn flash_message(&mut self, message: String, duration: f32);

    // Spawns a layout strip in a single place, to properly insert all components.
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_>;

    /// Spawns a layout strip out of sight without selecting it as its space's
    /// shown row; `parked` records where `show_active_workspace` restores it.
    fn spawn_parked_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        parked: workspace::PreviousStripPosition,
    ) -> EntityCommands<'_>;
}

impl SpawnCommandsExt for Commands<'_, '_> {
    #[instrument(level = Level::TRACE, skip(self))]
    fn reposition_entity(&mut self, entity: Entity, origin: Origin) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(RepositionMarker(origin));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn resize_entity(&mut self, entity: Entity, size: Size) {
        if size.x <= 0 || size.y <= 0 {
            return;
        }
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(ResizeMarker(size));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn set_width_share(&mut self, entity: Entity, share: f64) {
        if !share.is_finite() || share <= 0.0 {
            return;
        }
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(WidthRatio(share));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn clear_full_width(&mut self, entity: Entity) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_remove::<FullWidthMarker>();
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn reshuffle_around(&mut self, entity: Entity) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(ReshuffleAroundMarker);
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible(&mut self, entity: Entity) {
        self.ensure_visible_snap(entity, false);
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(EnsureVisibleMarker { snap });
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn focus_entity(&mut self, entity: Entity, raise: bool) {
        if self.get_entity(entity).is_ok() {
            // Trigger `FocusWindow` before inserting `FocusedMarker` so
            // `focus_window_trigger` still sees the previously focused window
            // via `windows.focused()` when calling `focus_without_raise`.
            self.trigger(focus::FocusWindow { entity, raise });
            if let Ok(mut entity_commands) = self.get_entity(entity) {
                entity_commands.try_insert(FocusedMarker);
            }
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn flash_message(&mut self, message: String, duration: f32) {
        let timeout = Timeout::new(Duration::from_secs_f32(duration), None, self);
        self.spawn((timeout, FlashMessage(message)));
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_> {
        let is_default_virtual = layout_strip.virtual_index == 0;
        let mut spawned = self.spawn((layout_strip, Position(origin), ChildOf(display_entity)));
        if active {
            spawned.insert(ActiveWorkspaceMarker);
        } else if is_default_virtual {
            spawned.insert(SelectedVirtualMarker);
        }
        spawned
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn spawn_parked_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        parked: workspace::PreviousStripPosition,
    ) -> EntityCommands<'_> {
        self.spawn((
            layout_strip,
            Position(origin),
            ChildOf(display_entity),
            parked,
        ))
    }
}

/// Rebuilds the config watcher around `changed`, then re-registers every other
/// config file. Editors that save atomically (write-new-then-rename) break the
/// original watch, and since the TOML and Lua script share one watcher,
/// rebuilding it for just the changed file would otherwise silently stop the
/// other one from hot-reloading.
pub(crate) fn rewatch_configs(
    window_manager: &WindowManager,
    changed: &std::path::Path,
) -> Option<Box<dyn notify::Watcher>> {
    let mut watcher = window_manager
        .setup_config_watcher(changed)
        .inspect_err(|err| error!("watching the config '{}': {err}", changed.display()))
        .ok()?;

    let others = [
        CONFIGURATION_FILE.clone(),
        #[cfg(feature = "lua")]
        crate::config::discover_lua_file(),
    ];
    for other in others.into_iter().flatten() {
        if other == changed {
            continue;
        }
        if let Err(err) = watcher.watch(&other, notify::RecursiveMode::NonRecursive) {
            warn!("re-watching config '{}': {err}", other.display());
        }
    }
    Some(watcher)
}

/// Runs the Bevy schedule loop with each tick wrapped in an Objective-C
/// `NSAutoreleasePool`.
///
/// `MinimalPlugins`'s default `ScheduleRunnerPlugin` runs `app.update()` in a
/// bare Rust loop with no pool. While `pump_cocoa_event_loop` wraps
/// `nextEventMatchingMask` in its own pool, every Bevy system in `Startup`,
/// `PreUpdate` (after the pump), `Update`, and `PostUpdate` (`OverlayManager`,
/// `FlashMessageManager`, `MenuBarManager`, `NSScreen`, `NSWorkspace`,
/// `CoreAnimation` `CATransaction`s) runs outside that pool and would otherwise
/// push autoreleased objects into the root pool for the lifetime of the daemon.
fn autorelease_runner(mut app: BevyApp) -> bevy::app::AppExit {
    if app.plugins_state() != bevy::app::PluginsState::Cleaned {
        while app.plugins_state() == bevy::app::PluginsState::Adding {
            bevy::tasks::tick_global_task_pools_on_main_thread();
        }
        objc2::rc::autoreleasepool(|_| {
            app.finish();
            app.cleanup();
        });
    }

    loop {
        objc2::rc::autoreleasepool(|_| {
            app.update();
        });
        if let Some(exit) = app.should_exit() {
            return exit;
        }
    }
}

/// Runs every schedule inline rather than fanning systems out across the task
/// pool: the task-pool handoff measured ~45% of main-thread time against
/// ~16% actually spent on accessibility calls, dropping to ~10% once
/// inlined. The expensive systems here all take `&mut Window` or `NonSend`
/// `AppKit` state and are already mutually exclusive, so the fan-out bought
/// little; genuine parallelism (`par_iter_mut`) still goes through
/// `ComputeTaskPool` directly.
///
/// The test harness calls this too, so tests run systems as the daemon does.
pub(crate) fn run_schedules_inline(app: &mut BevyApp) {
    for label in [
        Startup.intern(),
        First.intern(),
        PreUpdate.intern(),
        Update.intern(),
        PostUpdate.intern(),
        Last.intern(),
    ] {
        app.edit_schedule(label, |schedule| {
            schedule.set_executor(SingleThreadedExecutor::new());
        });
    }
}

/// Strips unused Bevy schedules (`RunFixedMainLoop`, `SpawnScene`) from
/// `MainScheduleOrder` and restores per-frame `MessageRegistry` flushing.
///
/// `TimePlugin` registers `signal_message_update_system` in `FixedPostUpdate`
/// and sets `MessageRegistry::should_update = Waiting`, causing Bevy to run
/// `FixedMain` -> `FixedPostUpdate` (on its default multi-threaded executor) at
/// 64 Hz — catching up in bursts after slow frames even though Paneru registers
/// no `FixedUpdate` systems. Setting `ShouldUpdateMessages::Always` keeps
/// 2-frame message lifetimes without the empty fixed-timestep loop.
pub(crate) fn strip_unused_schedules(app: &mut BevyApp) {
    let run_fixed = bevy::app::RunFixedMainLoop.intern();
    let spawn_scene = bevy::app::SpawnScene.intern();
    app.world_mut()
        .resource_mut::<bevy::app::MainScheduleOrder>()
        .labels
        .retain(|label| *label != run_fixed && *label != spawn_scene);
    app.world_mut()
        .resource_mut::<bevy::ecs::message::MessageRegistry>()
        .should_update = bevy::ecs::message::ShouldUpdateMessages::Always;
}

#[allow(clippy::too_many_lines)]
pub fn setup_bevy_app(sender: EventSender, receiver: Receiver<Event>) -> Result<BevyApp> {
    crate::manager::app::bound_ax_messaging_timeout()?;

    let window_manager: Box<dyn WindowManagerApi> = Box::new(WindowManagerOS::new(sender.clone()));

    // Discover (or create) the Lua init script first: whether it exists decides
    // whether the TOML path runs at all, so it has to be settled before
    // `CONFIGURATION_FILE` is first read.
    #[cfg(feature = "lua")]
    let lua_path = crate::config::ensure_lua_file()
        .inspect_err(|err| warn!("preparing Lua script: {err}"))
        .ok()
        .flatten();

    // With an init.lua there is no TOML at all, so watch whichever config files
    // actually exist. Both feed the same `ConfigRefresh` event.
    let toml_path = CONFIGURATION_FILE.as_deref();
    #[cfg(feature = "lua")]
    let primary = toml_path.or(lua_path.as_deref());
    #[cfg(not(feature = "lua"))]
    let primary = toml_path;
    let primary = primary.ok_or_else(|| {
        crate::errors::Error::InvalidConfig("no configuration file to watch".to_string())
    })?;

    #[cfg_attr(not(feature = "lua"), allow(unused_mut))]
    let mut watcher = window_manager.setup_config_watcher(primary)?;

    #[cfg(feature = "lua")]
    if let Some(path) = &lua_path
        && path.as_path() != primary
        && let Err(err) = watcher.watch(path, notify::RecursiveMode::NonRecursive)
    {
        warn!("watching Lua script '{}': {err}", path.display());
    }

    let mut app = BevyApp::new();

    app.add_plugins(MinimalPlugins)
        // `add_message`, not `init_resource`: the latter never registers the
        // buffer with bevy's `MessageRegistry`, so it's never double-buffered
        // and grows unbounded instead — every event lived for the process's
        // lifetime. Messages now live two frames, which every reader here
        // tolerates: readers gated on `not_swiping` or IPC subscribers would
        // rather drop a missed frame than act on a backlog.
        .add_message::<Event>()
        .insert_resource(Time::<Virtual>::from_max_delta(Duration::from_secs(10)))
        .insert_resource(WindowManager(window_manager))
        .insert_resource(PositionWriter(Box::new(ThreadedWriter::with_waker(
            Arc::clone(sender.waker()),
        ))))
        .insert_resource(SkipReshuffle(false))
        .insert_resource(SystemTheme {
            is_dark: crate::util::is_dark_mode(),
        })
        .insert_resource(MissionControlActive(false))
        .insert_resource(FocusFollowsMouse(None))
        .insert_resource(Initializing)
        .insert_non_send(watcher)
        .add_plugins(mouse::MouseEventsPlugin)
        .add_plugins(scroll::ScrollEventsPlugin)
        .add_plugins(desktop::DesktopEventsPlugin)
        .add_plugins(workspace::WorkspaceEventsPlugin)
        .add_plugins(layout::LayoutEventsPlugin)
        .add_plugins(focus::FocusEventsPlugin)
        .add_plugins(display::DisplayEventsPlugin)
        .add_plugins(setups::DisplaySetupsPlugin)
        .add_plugins((
            register_triggers,
            register_systems,
            register_commands,
            overview::register_overview,
        ));

    strip_unused_schedules(&mut app);

    run_schedules_inline(&mut app);

    app.set_runner(autorelease_runner);

    crate::menubar::load_menu_bar_preference(&mut app);
    let menu_events = sender.clone();
    let tab_indicator_events = sender.clone();
    let overview_events = sender.clone();
    let dragging = app.world().resource::<drag::WindowDrag>().tap_flag();
    let mut platform_callbacks = PlatformCallbacks::new(sender);
    let initial_config = platform_callbacks.setup_handlers(dragging)?;
    let mtm = platform_callbacks.main_thread_marker;
    let overlay_manager = OverlayManager::new(mtm);
    let flash_message_manager = FlashMessageManager::new(mtm);
    let tab_indicator_manager = TabIndicatorManager::new(mtm, tab_indicator_events);
    app.insert_non_send(platform_callbacks)
        .insert_non_send(overlay_manager)
        .insert_non_send(flash_message_manager)
        .insert_non_send(tab_indicator_manager)
        .insert_non_send(crate::overview::view::OverviewManager::new(
            mtm,
            overview_events,
        ))
        .insert_non_send(receiver);
    if let Ok(desktop_bridge) = crate::manager::spaces::bridge::DesktopBridgeOS::new(mtm)
        .inspect_err(|err| warn!("native desktop bridge unavailable: {err}"))
    {
        app.insert_non_send(crate::manager::spaces::DesktopBridge(Box::new(
            desktop_bridge,
        )));
    }

    // `CONFIGURATION_FILE` is `None` exactly when an `init.lua` took the TOML
    // file out of play, so copied rules have to be written in Lua instead.
    app.insert_resource(if CONFIGURATION_FILE.is_none() {
        SnippetDialect::Lua
    } else {
        SnippetDialect::Toml
    });

    let state_file = PaneruState::default_state_file_path();
    if let Some(previous_state) = PaneruState::load_from_file(&state_file) {
        app.insert_resource(previous_state);
    }
    app.insert_resource(state::LayoutStateFile(state_file));

    // Overwrites the empty store `register_commands` put there, which is what
    // the mock harness keeps: only the real app reads the user's file.
    app.insert_resource(script_state::ScriptStateStore::load());
    app.insert_resource(setups::DisplaySetups::load());

    // Do not insert this in mocks.
    app.insert_resource(LowPowerMode(false));

    // Start the Lua worker and install its hot-reload plugin (kept out of the
    // mock harness). A missing/broken script falls back to an empty runtime so
    // the watcher can still pick up a later fix. `spawn` blocks until the
    // script finishes loading, so its keybinds are published before the event
    // tap can see a keypress.
    #[cfg(feature = "lua")]
    if let Some(path) = lua_path {
        // `paneru.bind` resolves chords on the worker, and the layout-aware
        // keymap behind that goes through Carbon/TIS — must capture it here,
        // on the main thread, before the worker can ask for it.
        crate::config::prime_virtual_keymap();
        // The worker caches the script state store and watches this stamp to
        // know when its copy is stale — including when the writer was a client
        // rather than the script itself.
        let revision = app
            .world()
            .resource::<script_state::ScriptStateStore>()
            .revision_handle();
        let worker = lua::LuaWorker::spawn(lua::LuaSource::Path(path.clone()), revision);
        // A script that called `paneru.setup{...}` is authoritative: insert its
        // config now, before `app.run()`, so it exists ahead of the Startup
        // schedule and wins over the TOML `InitialConfig` (see
        // `gather_initial_processes`). Without `setup`, the TOML config is used.
        if let Some(config) = worker.built_config() {
            app.insert_resource(config);
        }
        app.insert_resource(worker);
        app.insert_resource(lua::LuaScriptPath(path));
        app.add_plugins(lua::LuaPlugin {});
    }

    crate::menubar::setup_menu_bar(&mut app, mtm, menu_events, &initial_config);

    Ok(app)
}

struct WindowProperties {
    params: Vec<WindowParams>,
}

impl WindowProperties {
    pub fn new(app: &Application, window: &Window, config: &Config) -> Self {
        let bundle_id = app.bundle_id().unwrap_or_default();
        let title = window.title().unwrap_or_default();
        // ponytail: a transient AX failure here yields None, so rules keyed on
        // role/subrole silently miss this window and are never re-matched.
        // Retry the match once the role becomes readable if this bites.
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let params =
            config.find_window_properties(&title, &bundle_id, role.as_deref(), subrole.as_deref());
        Self { params }
    }

    /// Whether the window floats by rule or because its size cannot be set.
    pub fn floating(&self, window: &Window) -> bool {
        if matches!(self.desktop(), Some(crate::config::DesktopRuleTarget::All)) {
            return true;
        }
        self.params
            .iter()
            .find_map(|props| props.floating)
            .unwrap_or_else(|| !window.is_resizable())
    }

    pub fn desktop(&self) -> Option<crate::config::DesktopRuleTarget> {
        self.params.iter().find_map(|props| props.desktop)
    }

    pub fn insertion(&self) -> Option<usize> {
        self.params.iter().find_map(|props| props.index)
    }

    pub fn dont_focus(&self) -> bool {
        self.params
            .iter()
            .find_map(|props| props.dont_focus)
            .unwrap_or(false)
    }

    pub fn border_radius(&self) -> Option<f64> {
        self.params.iter().find_map(|p| p.border_radius)
    }

    pub fn grid_ratios(&self) -> Option<(f64, f64, f64, f64)> {
        self.params.iter().find_map(WindowParams::grid_ratios)
    }

    pub fn passthrough_keys(&self) -> Vec<(u8, Modifiers)> {
        self.params
            .iter()
            .flat_map(|p| p.passthrough_keys().iter().copied())
            .collect::<Vec<_>>()
    }

    pub fn width_ratio(&self, focused_ratio: Option<f64>) -> Option<f64> {
        self.params
            .iter()
            .find_map(|props| props.width)
            .map(|width| width.ratio(focused_ratio))
    }

    pub fn fixed_width_ratio(&self) -> Option<f64> {
        match self.params.iter().find_map(|props| props.width) {
            Some(InitialWindowWidth::Ratio(ratio)) => Some(ratio),
            _ => None,
        }
    }

    pub fn vertical_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.vertical_padding)
            .unwrap_or(0)
    }

    pub fn horizontal_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.horizontal_padding)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{FloatsWhenRestored, FocusedMarker, SystemTheme, Unmanaged};
    use crate::{config::Config, tests::TestHarness};
    use bevy::prelude::*;

    fn overlays_last_run(harness: &TestHarness) -> bevy::ecs::change_detection::Tick {
        let target = IntoSystem::into_system(crate::ecs::systems::update_overlays).system_type();
        let schedules = harness.app.world().resource::<Schedules>();
        let mut systems = schedules.get(PostUpdate).unwrap().systems().unwrap();
        systems
            .find(|(_, system)| system.system_type() == target)
            .map(|(_, system)| system.get_last_run())
            .unwrap()
    }

    fn border_config(enabled: bool) -> Config {
        Config::try_from(&*format!(
            "[options]\n[bindings]\n[decorations.active.border]\nenabled = {enabled}"
        ))
        .unwrap()
    }

    #[test]
    fn overlays_rerun_on_theme_and_config_changes_only() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_resource(SystemTheme { is_dark: false });
        harness.advance(Duration::from_secs(1));

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.resource_mut::<SystemTheme>().is_dark = true;
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after theme change"
        );
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(true));
        }));
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(false));
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|world| {
                world.resource_mut::<SystemTheme>().is_dark = false;
            }),
            "theme change while disabled"
        );
    }

    #[test]
    fn overlays_run_without_system_theme() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        assert!(harness.world().get_resource::<SystemTheme>().is_none());

        let before = overlays_last_run(&harness);
        harness.world().insert_resource(border_config(true));
        harness.app.update();
        assert_ne!(overlays_last_run(&harness), before);
    }

    #[test]
    fn overlays_rerun_when_scrolling_starts_and_stops() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));

        let strip_entity = harness
            .world()
            .query_filtered::<Entity, With<super::ActiveWorkspaceMarker>>()
            .single(harness.world())
            .unwrap();

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                world.entity_mut(strip_entity).insert(super::Scrolling {
                    velocity: 0.0,
                    position: 0.0,
                    is_user_swiping: false,
                    last_event: Duration::from_secs(1),
                    rubber_band: false,
                    ends: None,
                });
            }),
            "overlay must rerun to hide when Scrolling starts"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame while Scrolling persists without window movement"
        );
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                world.entity_mut(strip_entity).remove::<super::Scrolling>();
            }),
            "overlay must rerun to reappear when Scrolling ends"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after Scrolling ends"
        );
    }

    #[test]
    fn overlays_pause_during_title_bar_drag() {
        use crate::events::{Event, MouseButton};
        use crate::platform::Modifiers;
        use objc2_core_foundation::CGPoint;

        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(2);
        harness.advance(Duration::from_secs(1));

        let start = CGPoint::new(200.0, 30.0);
        harness.world().write_message(Event::MouseDown {
            point: start,
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
        });
        harness.app.update();

        // Starting the drag must run `update_overlays` once so it hides overlays.
        let before_start = overlays_last_run(&harness);
        harness.world().write_message(Event::MouseDragged {
            point: CGPoint::new(250.0, 30.0),
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
        });
        harness.mock_state.os_move_window(0, IVec2::new(50, 20));
        harness.advance(Duration::from_millis(20));
        assert!(
            harness
                .world()
                .resource::<super::drag::WindowDrag>()
                .dragging()
        );
        assert_ne!(
            overlays_last_run(&harness),
            before_start,
            "overlay must rerun to hide when title-bar drag starts"
        );

        // Further window movement while dragging must not schedule `update_overlays`.
        let before_move = overlays_last_run(&harness);
        harness.world().write_message(Event::MouseDragged {
            point: CGPoint::new(300.0, 30.0),
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
        });
        harness.mock_state.os_move_window(0, IVec2::new(100, 20));
        harness.advance(Duration::from_millis(20));
        assert_eq!(
            overlays_last_run(&harness),
            before_move,
            "overlay must stay paused across mid-drag window movement"
        );

        // Releasing must run `update_overlays` again to restore the overlay.
        let before_end = overlays_last_run(&harness);
        harness.world().write_message(Event::MouseUp {
            point: CGPoint::new(300.0, 30.0),
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
        });
        harness.advance(Duration::from_millis(20));
        assert!(
            !harness
                .world()
                .resource::<super::drag::WindowDrag>()
                .dragging()
        );
        assert_ne!(
            overlays_last_run(&harness),
            before_end,
            "overlay must rerun to reappear when title-bar drag ends"
        );
    }

    #[test]
    fn overlays_hide_without_a_focused_window() {
        use crate::overlay::OverlayManager;

        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_non_send(OverlayManager::new_headless());
        harness.advance(Duration::from_secs(1));
        assert!(
            !harness.world().non_send::<OverlayManager>().is_hidden(),
            "overlay must be visible while a window is focused"
        );

        harness.mock_state.os_close_window(0);
        harness.advance(Duration::from_secs(1));
        assert!(harness.world().non_send::<OverlayManager>().is_hidden());
    }

    #[test]
    fn overlays_rerun_when_the_focused_floating_window_closes() {
        use crate::commands::{Command, Operation};
        use crate::events::Event;

        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Manage),
        });
        harness.advance(Duration::from_secs(1));

        let before = overlays_last_run(&harness);
        harness.mock_state.os_close_window(0);
        harness.advance(Duration::from_secs(1));
        assert_ne!(overlays_last_run(&harness), before);
    }

    #[test]
    fn overlays_hide_when_lone_floating_window_minimizes_or_hides() {
        use crate::commands::{Command, Operation};
        use crate::events::Event;
        use crate::overlay::OverlayManager;
        use crate::tests::TEST_PROCESS_ID;

        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_non_send(OverlayManager::new_headless());
        harness.advance(Duration::from_secs(1));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Manage),
        });
        harness.advance(Duration::from_secs(1));
        assert!(!harness.world().non_send::<OverlayManager>().is_hidden());

        // Minimizing the lone floating window clears FocusedMarker and hides overlays.
        harness.mock_state.os_minimize_window(0, true);
        harness.advance(Duration::from_millis(500));
        assert!(
            harness.world().non_send::<OverlayManager>().is_hidden(),
            "overlay must hide when lone floating window minimizes"
        );
        let entity = harness
            .world()
            .query_filtered::<Entity, With<crate::manager::Window>>()
            .single(harness.world())
            .expect("window 0");
        assert!(harness.world().get::<FocusedMarker>(entity).is_none());
        assert!(matches!(
            harness.world().get::<Unmanaged>(entity),
            Some(Unmanaged::Minimized)
        ));
        assert!(harness.world().get::<FloatsWhenRestored>(entity).is_some());

        // Deminimizing restores floating state and re-shows overlays on focus.
        harness.mock_state.os_minimize_window(0, false);
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 0 });
        harness.advance(Duration::from_millis(500));
        assert!(matches!(
            harness.world().get::<Unmanaged>(entity),
            Some(Unmanaged::Floating)
        ));
        assert!(harness.world().get::<FloatsWhenRestored>(entity).is_none());
        assert!(!harness.world().non_send::<OverlayManager>().is_hidden());

        // Hiding the app hides the lone floating window and hides overlays.
        harness.world().write_message(Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        });
        harness.advance(Duration::from_millis(500));
        assert!(
            harness.world().non_send::<OverlayManager>().is_hidden(),
            "overlay must hide when lone floating window's app hides"
        );
        assert!(harness.world().get::<FocusedMarker>(entity).is_none());
        assert!(matches!(
            harness.world().get::<Unmanaged>(entity),
            Some(Unmanaged::Hidden)
        ));
        assert!(harness.world().get::<FloatsWhenRestored>(entity).is_some());

        // Unhiding restores floating state without re-tiling.
        harness.world().write_message(Event::ApplicationVisible {
            pid: TEST_PROCESS_ID,
        });
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 0 });
        harness.advance(Duration::from_millis(500));
        assert!(matches!(
            harness.world().get::<Unmanaged>(entity),
            Some(Unmanaged::Floating)
        ));
        assert!(harness.world().get::<FloatsWhenRestored>(entity).is_none());
        assert!(!harness.world().non_send::<OverlayManager>().is_hidden());
    }

    #[test]
    fn minimized_floating_window_hands_focus_to_tiled_and_external_focus_keeps_hidden_float() {
        use bevy::app::AppExit;
        use bevy::ecs::system::RunSystemOnce as _;

        use crate::commands::{Command, Operation};
        use crate::events::Event;
        use crate::tests::TEST_PROCESS_ID;

        let mut harness = TestHarness::new().with_windows(2);
        harness.advance(Duration::from_millis(500));
        // Float the focused window 0 while window 1 stays tiled.
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Manage),
        });
        harness.advance(Duration::from_millis(500));

        // Minimizing focused floating window 0 hands focus to tiled window 1.
        harness.mock_state.os_minimize_window(0, true);
        harness.advance(Duration::from_millis(500));
        let focused_id = harness
            .world()
            .query_filtered::<&crate::manager::Window, With<FocusedMarker>>()
            .single(harness.world())
            .map(|window| window.id())
            .ok();
        assert_eq!(focused_id, Some(1));

        // Deminimize window 0, then hide the app and verify exit cleanup leaves
        // the hidden floating window at its floating origin.
        harness.mock_state.os_minimize_window(0, false);
        harness.advance(Duration::from_millis(200));
        let floating_frame = harness.mock_state.create_window(0).frame();
        harness.world().write_message(Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        });
        harness.advance(Duration::from_millis(200));

        // External WindowFocused before ApplicationVisible restores floating, not tiled.
        let win0_entity = harness
            .world()
            .query::<(Entity, &crate::manager::Window)>()
            .iter(harness.world())
            .find_map(|(e, w)| (w.id() == 0).then_some(e))
            .expect("window 0");
        assert!(matches!(
            harness.world().get::<Unmanaged>(win0_entity),
            Some(Unmanaged::Hidden)
        ));
        assert!(
            harness
                .world()
                .get::<FloatsWhenRestored>(win0_entity)
                .is_some()
        );

        // Exit cleanup while hidden must not center a window that was floating.
        harness.world().write_message(AppExit::Success);
        harness
            .world()
            .run_system_once(super::systems::cleanup_on_exit)
            .expect("running cleanup_on_exit");
        assert_eq!(
            harness.mock_state.create_window(0).frame(),
            floating_frame,
            "cleanup_on_exit must not center a hidden floating window"
        );

        // External WindowFocused restores Unmanaged::Floating instead of tiling.
        harness.mock_state.focus_window(0);
        harness.advance(Duration::from_millis(300));
        assert!(matches!(
            harness.world().get::<Unmanaged>(win0_entity),
            Some(Unmanaged::Floating)
        ));
        assert!(
            harness
                .world()
                .get::<FloatsWhenRestored>(win0_entity)
                .is_none()
        );
    }

    fn system_ran_between<M>(
        harness: &TestHarness,
        schedule: impl bevy::ecs::schedule::ScheduleLabel,
        system: impl IntoSystem<(), (), M>,
        start: bevy::ecs::change_detection::Tick,
        end: bevy::ecs::change_detection::Tick,
    ) -> bool {
        let target = IntoSystem::into_system(system).system_type();
        let schedules = harness.app.world().resource::<Schedules>();
        let mut systems = schedules.get(schedule).unwrap().systems().unwrap();
        let last_run = systems
            .find(|(_, registered)| registered.system_type() == target)
            .map(|(_, registered)| registered.get_last_run())
            .expect("system registered in schedule");
        last_run.is_newer_than(start, end)
    }

    #[test]
    fn startup_exit_does_not_panic_finish_setup_or_overwrite_saved_state() {
        use std::sync::mpsc::channel;

        use crate::events::Event;

        let mut harness = TestHarness::new();
        // Clear TestHarness's pre-seeded mock process/ExistingMarker and Config
        // so the test mirrors a TOML startup where `finish_setup` would
        // immediately clear `Initializing` unless gated off by `not_exiting`.
        harness.world().remove_resource::<Config>();
        let seeded: Vec<Entity> = harness
            .world()
            .query_filtered::<Entity, Or<(With<super::BProcess>, With<super::ExistingMarker>)>>()
            .iter(harness.world())
            .collect();
        for entity in seeded {
            harness.world().entity_mut(entity).despawn();
        }

        let (sender, receiver) = channel();
        sender.send(Event::Exit).expect("send exit");
        sender
            .send(Event::InitialConfig(
                Config::defaults().expect("defaults should parse"),
            ))
            .expect("send initial config");
        sender.send(Event::ProcessesLoaded).expect("send loaded");
        harness.app.insert_non_send(receiver);
        // Supply a LayoutStateFile so the `Initializing` guard — not the
        // absence of a file path — is what prevents `state::cleanup_on_exit`.
        let state_path = std::env::temp_dir().join(format!(
            "paneru-startup-exit-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        harness
            .app
            .insert_resource(super::state::LayoutStateFile(state_path.clone()));

        let start = harness.app.world().read_change_tick();
        harness.app.update();
        let end = harness.app.world().read_change_tick();
        let state_written = state_path.exists();
        let _ = std::fs::remove_file(&state_path);
        assert!(
            !state_written,
            "aborted startup must not write LayoutStateFile"
        );

        assert_eq!(harness.app.should_exit(), Some(AppExit::Success));
        assert!(harness.world().contains_resource::<Config>());
        assert!(
            harness.world().contains_resource::<super::Initializing>(),
            "finish_setup must not clear Initializing when exiting during startup"
        );
        assert_eq!(
            harness
                .world()
                .query::<&super::BProcess>()
                .iter(harness.world())
                .count(),
            0,
            "startup exit must not spawn BProcess entities"
        );
        assert!(
            system_ran_between(
                &harness,
                Startup,
                super::systems::gather_initial_processes,
                start,
                end,
            ),
            "gather_initial_processes must run during Startup"
        );
        assert!(
            !system_ran_between(&harness, First, super::systems::pump_events, start, end),
            "pump_events must not run while AppExit is pending"
        );
        assert!(
            !system_ran_between(&harness, Update, super::systems::finish_setup, start, end),
            "finish_setup must not run while AppExit is pending"
        );
        assert!(
            !system_ran_between(&harness, Update, super::state::cleanup_on_exit, start, end),
            "state::cleanup_on_exit must not run and overwrite state.json during an aborted startup"
        );
        assert!(
            !system_ran_between(
                &harness,
                Update,
                super::state::periodic_state_save,
                start,
                end,
            ),
            "state::periodic_state_save must not run while Initializing is active"
        );
        assert!(
            system_ran_between(&harness, Last, super::systems::cleanup_on_exit, start, end),
            "systems::cleanup_on_exit must still run in Last when AppExit is pending"
        );
    }
}

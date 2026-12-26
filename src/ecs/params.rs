use bevy::{
    ecs::{
        entity::Entity,
        hierarchy::ChildOf,
        query::{With, Without},
        system::{Commands, Query, Res, ResMut, Single, SystemParam},
    },
    math::IRect,
};
use objc2_core_graphics::CGDirectDisplayID;
use tracing::warn;

use super::{ActiveDisplayMarker, FocusFollowsMouse, SkipReshuffle};
use crate::{
    config::Config,
    ecs::{
        ActiveWorkspaceMarker, Bounds, DockPosition, FlashMessage, FocusedMarker, FullWidthMarker,
        Initializing, LayoutPosition, NativeFullscreenMarker, PendingPositionWrite, Position,
        RepositionMarker, ResizeMarker, Scrolling, Unmanaged, WidthRatio, layout::LayoutStrip,
    },
    manager::{Application, Display, Origin, Size, Window},
    platform::{ProcessSerialNumber, WinID},
};

/// Displays paired with their Dock edge, turning raw display bounds into the
/// usable viewport on demand.
#[derive(SystemParam)]
pub(crate) struct DisplayViewports<'w, 's> {
    query: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
}

impl DisplayViewports<'_, '_> {
    pub(crate) fn get(
        &self,
        display_entity: Entity,
    ) -> Result<(&Display, Option<&DockPosition>), bevy::ecs::query::QueryEntityError> {
        self.query.get(display_entity)
    }

    pub(crate) fn viewport(&self, display_entity: Entity, config: &Config) -> Option<IRect> {
        self.query
            .get(display_entity)
            .ok()
            .map(|(display, dock)| display.actual_display_bounds(dock, config))
    }

    pub(crate) fn viewport_of(&self, child: Option<&ChildOf>, config: &Config) -> Option<IRect> {
        self.viewport(child?.parent(), config)
    }

    pub(crate) fn bounds_and_viewport(
        &self,
        display_entity: Entity,
        config: &Config,
    ) -> Option<(IRect, IRect)> {
        self.query.get(display_entity).ok().map(|(display, dock)| {
            (
                display.bounds(),
                display.actual_display_bounds(dock, config),
            )
        })
    }
}

/// A Bevy `SystemParam` that provides access to the application's configuration and related state.
/// It allows systems to query various configuration options and modify flags like `FocusFollowsMouse` or `SkipReshuffle`.
#[derive(SystemParam)]
pub struct GlobalState<'w> {
    /// Resource to manage the window ID for focus-follows-mouse behavior.
    focus_follows_mouse_id: ResMut<'w, FocusFollowsMouse>,
    /// Resource to determine if window reshuffling should be skipped.
    skip_reshuffle: ResMut<'w, SkipReshuffle>,

    initializing: Option<Res<'w, Initializing>>,
}

impl GlobalState<'_> {
    /// Returns the `WinID` of the window currently marked for focus-follows-mouse.
    ///
    /// # Returns
    ///
    /// An `Option<WinID>` if a window is marked, otherwise `None`.
    pub fn ffm_flag(&self) -> Option<WinID> {
        self.focus_follows_mouse_id.0
    }

    /// Sets the `WinID` for the focus-follows-mouse flag.
    ///
    /// # Arguments
    ///
    /// * `flag` - An `Option<WinID>` to set as the focus-follows-mouse target.
    pub fn set_ffm_flag(&mut self, flag: Option<WinID>) {
        self.focus_follows_mouse_id.as_mut().0 = flag;
    }

    /// Sets the `skip_reshuffle` flag.
    /// When `true`, window reshuffling logic will be temporarily bypassed.
    ///
    /// # Arguments
    ///
    /// * `to` - A boolean value to set the `skip_reshuffle` flag to.
    pub fn set_skip_reshuffle(&mut self, to: bool) {
        self.skip_reshuffle.as_mut().0 = to;
    }

    /// Returns `true` if window reshuffling should be skipped.
    ///
    /// # Returns
    ///
    /// `true` if reshuffling is skipped, `false` otherwise.
    pub fn skip_reshuffle(&self) -> bool {
        self.skip_reshuffle.0
    }

    pub fn initializing(&self) -> bool {
        self.initializing.is_some()
    }
}

/// The active workspace's strip, with the display it is laid out on.
type ActiveStrip = (
    &'static LayoutStrip,
    Entity,
    Option<&'static NativeFullscreenMarker>,
    Option<&'static ChildOf>,
);

/// A Bevy `SystemParam` that provides immutable access to the active workspace's strip, the
/// display it is laid out on, and the other displays.
///
/// The display is the strip's own, not the one `ActiveDisplayMarker` names: the two markers
/// move separately (focus marks a strip at once, macOS says the display changed a moment
/// later, and a gesture or a script may show a workspace on a display without focus), and a
/// strip laid out with another display's bounds is pulled between the two. The marked display
/// stands in only for a strip on no display.
#[derive(SystemParam)]
pub struct ActiveDisplay<'w, 's> {
    strip: Single<'w, 's, ActiveStrip, With<ActiveWorkspaceMarker>>,
    /// The display macOS says is active, marked with `ActiveDisplayMarker`.
    marked: Single<
        'w,
        's,
        (&'static Display, Entity, Option<&'static DockPosition>),
        With<ActiveDisplayMarker>,
    >,
    displays: Query<'w, 's, (&'static Display, Entity, Option<&'static DockPosition>)>,
}

impl ActiveDisplay<'_, '_> {
    /// The active strip's display, its entity and its dock.
    fn current(&self) -> (&Display, Entity, Option<&DockPosition>) {
        self.strip
            .3
            .and_then(|parent| self.displays.get(parent.parent()).ok())
            .unwrap_or(*self.marked)
    }

    /// Returns an immutable reference to the active `Display`.
    pub fn display(&self) -> &Display {
        self.current().0
    }

    /// Returns the `CGDirectDisplayID` of the active display.
    pub fn id(&self) -> CGDirectDisplayID {
        self.display().id()
    }

    pub fn entity(&self) -> Entity {
        self.current().1
    }

    /// Returns an iterator over immutable references to all other displays (non-active).
    pub fn other(&self) -> impl Iterator<Item = &Display> {
        let current = self.entity();
        self.displays
            .iter()
            .filter(move |(_, entity, _)| *entity != current)
            .map(|(display, _, _)| display)
    }

    pub fn active_strip(&self) -> &LayoutStrip {
        self.strip.0
    }

    pub fn active_strip_entity(&self) -> Entity {
        self.strip.1
    }

    pub fn fullscreen(&self) -> Option<&NativeFullscreenMarker> {
        self.strip.2
    }

    /// Returns the `IRect` representing the bounds of the active display.
    pub fn bounds(&self) -> IRect {
        self.display().bounds()
    }

    pub fn dock(&self) -> Option<&DockPosition> {
        self.current().2
    }

    /// Returns the `IRect` representing the bounds of the active display, correctly padded by
    /// potential dock position and or padding configuration.
    pub fn actual_bounds(&self, config: &Config) -> IRect {
        self.display().actual_display_bounds(self.dock(), config)
    }
}

/// A Bevy `SystemParam` that provides mutable access to the active workspace's strip, the
/// display it is laid out on, and the other displays. The display is the strip's own, as in
/// [`ActiveDisplay`].
#[derive(SystemParam)]
pub struct ActiveDisplayMut<'w, 's> {
    strip: Single<
        'w,
        's,
        (&'static mut LayoutStrip, Option<&'static ChildOf>, Entity),
        With<ActiveWorkspaceMarker>,
    >,
    /// The display macOS says is active, marked with `ActiveDisplayMarker`.
    marked: Single<'w, 's, Entity, (With<ActiveDisplayMarker>, With<Display>)>,
    displays: Query<'w, 's, (&'static Display, Entity, Option<&'static DockPosition>)>,
}

impl ActiveDisplayMut<'_, '_> {
    /// The active strip's display entity.
    fn current(&self) -> Entity {
        self.strip
            .1
            .map(ChildOf::parent)
            .filter(|parent| self.displays.contains(*parent))
            .unwrap_or(*self.marked)
    }

    pub fn display(&self) -> &Display {
        self.displays
            .get(self.current())
            .map(|(display, _, _)| display)
            .expect("the active display has a Display")
    }

    pub fn dock(&self) -> Option<&DockPosition> {
        self.displays
            .get(self.current())
            .ok()
            .and_then(|(_, _, dock)| dock)
    }

    /// Returns an iterator over immutable references to all other displays (non-active).
    pub fn other(&self) -> impl Iterator<Item = &Display> {
        let current = self.current();
        self.displays
            .iter()
            .filter(move |(_, entity, _)| *entity != current)
            .map(|(display, _, _)| display)
    }

    pub fn strip(&self) -> &LayoutStrip {
        &self.strip.0
    }

    pub fn active_strip(&mut self) -> &mut LayoutStrip {
        &mut self.strip.0
    }

    pub fn active_strip_entity(&self) -> Entity {
        self.strip.2
    }

    /// Returns the `CGRect` representing the bounds of the active display.
    pub fn bounds(&self) -> IRect {
        self.display().bounds()
    }

    /// Returns the `IRect` representing the bounds of the active display, correctly padded by
    /// potential dock position and or padding configuration.
    pub fn actual_bounds(&self, config: &Config) -> IRect {
        self.display().actual_display_bounds(self.dock(), config)
    }
}

/// Queries indicating layout geometry is actively changing on screen.
///
/// Kept separate from [`FrameActivity`] so `Send` systems (such as subscription
/// broadcasting) can observe layout motion without pulling in `NonSend`
/// resources like [`OverviewManager`] or unrelated OSD [`FlashMessage`]s.
#[derive(SystemParam)]
pub struct LayoutMotion<'w, 's> {
    repositioning: Query<'w, 's, (), With<RepositionMarker>>,
    resizing: Query<'w, 's, (), With<ResizeMarker>>,
    scrolling: Query<'w, 's, (), With<Scrolling>>,
    writing: Query<'w, 's, (), With<PendingPositionWrite>>,
    drag: Option<Res<'w, crate::ecs::drag::WindowDrag>>,
}

impl LayoutMotion<'_, '_> {
    /// Returns `true` while any layout strip or window is animating,
    /// scrolling, or edge-scrolling, or an app has yet to apply a move (used
    /// to pace display frames).
    pub fn is_animating(&self) -> bool {
        self.layout_is_changing() || !self.writing.is_empty()
    }

    /// Returns `true` while the layout itself still moves, whether or not the
    /// apps have caught up with it.
    pub fn layout_is_changing(&self) -> bool {
        !self.repositioning.is_empty()
            || !self.resizing.is_empty()
            || !self.scrolling.is_empty()
            || self.drag.as_ref().is_some_and(|drag| drag.edge_scrolling())
    }

    /// Returns `true` while window geometry is actively in motion, including
    /// an in-progress manual window drag.
    pub fn is_moving(&self) -> bool {
        self.is_animating() || self.drag.as_ref().is_some_and(|drag| drag.dragging())
    }
}

type VerifyingPositions<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<crate::ecs::VerifyWindowPosition>,
        Without<RepositionMarker>,
        Without<PendingPositionWrite>,
        Without<Unmanaged>,
    ),
>;

/// Markers indicating something on screen is still animating; used by the
/// event pump to decide how long it may sleep.
#[derive(SystemParam)]
pub struct FrameActivity<'w, 's> {
    layout_motion: LayoutMotion<'w, 's>,
    verifying_positions: VerifyingPositions<'w, 's>,
    flash_messages: Query<'w, 's, (), With<FlashMessage>>,
    overview: Option<bevy::ecs::system::NonSend<'w, crate::overview::view::OverviewManager>>,
    pending_desktop_ops: Option<Res<'w, crate::ecs::desktop::PendingDesktopOps>>,
    pending_same_app_focus: Option<Res<'w, crate::ecs::focus::PendingSameAppFocus>>,
    pending_viewport_refresh: Option<Res<'w, crate::ecs::display::PendingViewportRefresh>>,
    time: Option<Res<'w, bevy::time::Time>>,
}

impl FrameActivity<'_, '_> {
    /// Returns `true` only while the layout itself is stepping frames.
    /// Pending async position writes wake the loop via `EventLoopWaker` when
    /// they land instead of spinning `CVDisplayLink`.
    pub fn has_layout_motion(&self) -> bool {
        self.layout_motion.layout_is_changing()
    }

    /// Returns `true` while any window is still awaiting a post-refresh position check.
    pub fn is_verifying(&self) -> bool {
        !self.verifying_positions.is_empty()
    }

    /// Returns `true` while any window is being moved, resized or scrolled, or
    /// a flash message is on screen — i.e. while frames still need drawing.
    pub fn mid_frame(&self) -> bool {
        self.has_layout_motion()
            || !self.flash_messages.is_empty()
            || self
                .overview
                .as_ref()
                .is_some_and(|overview| overview.has_pending_deadline())
    }

    /// Maximum event-pump sleep (in ms) while waiting for an async `WMBridge`
    /// desktop mutation to confirm.
    pub fn desktop_poll_timeout_ms(&self) -> Option<u32> {
        self.pending_desktop_ops
            .as_ref()
            .is_some_and(|pending| !pending.is_empty())
            .then_some(
                u32::try_from(crate::ecs::desktop::DESKTOP_POLL_INTERVAL.as_millis()).unwrap_or(50),
            )
    }

    /// Maximum event-pump sleep (in ms) while waiting for the delayed second
    /// half of a same-app `focus_without_raise` switch.
    pub fn pending_focus_timeout_ms(&self) -> Option<u32> {
        let pending = self.pending_same_app_focus.as_ref()?;
        let now = self
            .time
            .as_ref()
            .map_or(std::time::Duration::ZERO, |time| time.elapsed());
        Some(pending.remaining_ms(now))
    }

    /// Maximum event-pump sleep (in ms) while waiting to re-read display
    /// viewport properties after a Dock or menu bar change notification.
    pub fn pending_viewport_refresh_timeout_ms(&self) -> Option<u32> {
        self.pending_viewport_refresh
            .as_ref()
            .map(|pending| pending.remaining_ms())
    }
}

/// Bundles the window queries, config, and a command buffer that most
/// window-handling systems need. Only add this to a system that already used
/// all three: granting extra world access can cause a query-conflict panic.
#[derive(SystemParam)]
pub struct WindowCtx<'w, 's> {
    pub windows: Windows<'w, 's>,
    pub config: Res<'w, Config>,
    pub commands: Commands<'w, 's>,
}

/// A window's layout slot, current frame, width ratio, and any in-flight
/// reposition/resize markers.
type WindowPlacements<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutPosition,
        &'static Position,
        &'static Bounds,
        &'static WidthRatio,
        Option<&'static RepositionMarker>,
        Option<&'static ResizeMarker>,
    ),
    With<Window>,
>;

#[derive(SystemParam)]
pub struct Windows<'w, 's> {
    all: Query<
        'w,
        's,
        (
            &'static Window,
            Entity,
            &'static ChildOf,
            Option<&'static Unmanaged>,
        ),
    >,
    focus: Query<'w, 's, (&'static Window, Entity), With<FocusedMarker>>,
    previous_size: Query<'w, 's, &'static FullWidthMarker>,
    positions: WindowPlacements<'w, 's>,
}

impl Windows<'_, '_> {
    fn get_all(&self, entity: Entity) -> Option<(&Window, Entity, &ChildOf, Option<&Unmanaged>)> {
        self.all
            .get(entity)
            .inspect_err(|err| warn!("unable to find window: {err}"))
            .ok()
    }

    pub fn get_managed(&self, entity: Entity) -> Option<(&Window, Entity, Option<&Unmanaged>)> {
        self.get_all(entity)
            .map(|(window, entity, _, unmanaged)| (window, entity, unmanaged))
    }

    pub fn get(&self, entity: Entity) -> Option<&Window> {
        self.get_all(entity).map(|(window, _, _, _)| window)
    }

    pub fn parent(&self, entity: Entity) -> Option<Entity> {
        self.all
            .get(entity)
            .ok()
            .map(|(_, _, child, _)| child.parent())
    }

    pub fn find(&self, window_id: WinID) -> Option<(&Window, Entity)> {
        self.all
            .into_iter()
            .find(|(window, _, _, _)| window.id() == window_id)
            .map(|(window, entity, _, _)| (window, entity))
    }

    pub fn find_parent(&self, window_id: WinID) -> Option<(&Window, Entity, Entity)> {
        self.all.iter().find_map(|(window, entity, childof, _)| {
            (window.id() == window_id).then_some((window, entity, childof.parent()))
        })
    }

    pub fn find_managed(&self, window_id: WinID) -> Option<(&Window, Entity)> {
        self.all.iter().find_map(|(window, entity, _, unmanaged)| {
            (unmanaged.is_none() && window.id() == window_id).then_some((window, entity))
        })
    }

    pub fn focused(&self) -> Option<(&Window, Entity)> {
        self.focus.single().ok()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Window, Entity)> {
        self.all
            .iter()
            .map(|(window, entity, _, _)| (window, entity))
    }

    pub fn managed_iter(&self) -> impl Iterator<Item = (&Window, Entity, &ChildOf)> {
        self.all
            .iter()
            .filter_map(|(window, entity, childof, unmanaged)| {
                unmanaged.is_none().then_some((window, entity, childof))
            })
    }

    pub fn floating_iter(&self) -> impl Iterator<Item = (&Window, Entity)> {
        self.all
            .iter()
            .filter_map(|(window, entity, _, unmanaged)| {
                matches!(unmanaged, Some(Unmanaged::Floating)).then_some((window, entity))
            })
    }

    pub fn full_width(&self, entity: Entity) -> Option<&FullWidthMarker> {
        self.previous_size.get(entity).ok()
    }

    pub fn psn_of(
        &self,
        entity: Entity,
        apps: &Query<&Application>,
    ) -> Option<ProcessSerialNumber> {
        self.parent(entity)
            .and_then(|parent| apps.get(parent).ok())
            .map(|app| app.psn())
    }

    pub fn origin(&self, entity: Entity) -> Option<Origin> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, _, _, _, _)| origin.0)
    }

    pub fn size(&self, entity: Entity) -> Option<Size> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, _, size, _, _, _)| size.0)
    }

    pub fn is_resizing(&self, entity: Entity) -> bool {
        self.positions
            .get(entity)
            .is_ok_and(|(_, _, _, _, _, resize)| resize.is_some())
    }

    pub fn width_ratio(&self, entity: Entity) -> Option<f64> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, _, _, ratio, _, _)| ratio.0)
    }

    pub fn frame(&self, entity: Entity) -> Option<IRect> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, size, _, _, _)| IRect::from_corners(origin.0, origin.0 + size.0))
    }

    pub fn moving_frame(&self, entity: Entity) -> Option<IRect> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, size, _, reposition, resize)| {
                let size = size.0;
                let mut frame = IRect::from_corners(origin.0, origin.0 + size);

                if let Some(reposition) = reposition {
                    frame.min = reposition.0;
                    frame.max = frame.min + size;
                }
                if let Some(resize) = resize {
                    frame.max = frame.min + resize.0;
                }
                frame
            })
    }

    pub fn layout_position(&self, entity: Entity) -> Option<&LayoutPosition> {
        self.positions
            .get(entity)
            .ok()
            .map(|(layout_position, _, _, _, _, _)| layout_position)
    }
}

use bevy::{ecs::component::Component, math::IRect};
use core::ptr::NonNull;
use objc2_core_foundation::{CFRetained, CFString, CFUUID};
use objc2_core_graphics::CGDirectDisplayID;
use stdext::function_name;
use tracing::{Level, instrument};

use super::skylight::{
    CGDisplayCreateUUIDFromDisplayID, CGDisplayGetDisplayIDFromUUID, SLSGetDisplayMenubarHeight,
};
use crate::{
    config::Config,
    ecs::DockPosition,
    errors::{Error, Result},
};

/// `Display` represents a physical monitor and manages its associated workspaces and window panes.
/// Each display has a unique ID, bounds, and a collection of `LayoutStrip`s for different spaces.
#[derive(Component, Debug)]
pub struct Display {
    /// The unique identifier for this display provided by Core Graphics.
    id: CGDirectDisplayID,
    /// The physical bounds (origin and size) of the display.
    bounds: IRect,
    /// The height of the menubar on this display (from the system).
    menubar_height: i32,
    /// Optional config override for the menubar height.
    menubar_height_override: Option<i32>,
    notch_height: i32,
}

impl Display {
    /// Creates a new `Display` instance.
    ///
    /// # Arguments
    ///
    /// * `id` - The `CGDirectDisplayID` of the display.
    /// * `spaces` - A vector of space IDs associated with this display.
    /// * `bounds` - The `CGRect` representing the bounds of the display.
    /// * `menubar_height` - The height of the menubar on this display.
    ///
    /// # Returns
    ///
    /// A new `Display` instance.
    pub fn new(id: CGDirectDisplayID, bounds: IRect, menubar_height: i32) -> Self {
        Self {
            id,
            bounds,
            menubar_height,
            menubar_height_override: None,
            notch_height: 0,
        }
    }

    /// Converts a `CGDirectDisplayID` to a `CFUUID` string.
    ///
    /// # Arguments
    ///
    /// * `id` - The `CGDirectDisplayID` to convert.
    ///
    /// # Returns
    ///
    /// `Ok(CFRetained<CFString>)` with the UUID string if successful, otherwise `Err(Error)`.
    pub fn uuid_from_id(id: CGDirectDisplayID) -> Result<CFRetained<CFString>> {
        unsafe {
            let uuid = NonNull::new(CGDisplayCreateUUIDFromDisplayID(id))
                .map(|ptr| CFRetained::from_raw(ptr))
                .ok_or_else(|| {
                    Error::InvalidInput(format!(
                        "{}: can not create uuid from {id}.",
                        function_name!()
                    ))
                })?;
            CFUUID::new_string(None, Some(&uuid)).ok_or_else(|| {
                Error::InvalidInput(format!(
                    "{}: can not create string from {uuid:?}.",
                    function_name!()
                ))
            })
        }
    }

    /// Converts a `CFUUID` string to a `CGDirectDisplayID`.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The `CFRetained<CFString>` representing the UUID.
    ///
    /// # Returns
    ///
    /// `Ok(u32)` with the `CGDirectDisplayID` if successful, otherwise `Err(Error)`.
    pub fn id_from_uuid(uuid: &CFRetained<CFString>) -> Result<u32> {
        unsafe {
            let id = CFUUID::from_string(None, Some(uuid)).ok_or_else(|| {
                Error::NotFound(format!(
                    "{}: can not convert from {uuid}.",
                    function_name!()
                ))
            })?;
            Ok(CGDisplayGetDisplayIDFromUUID(&id))
        }
    }

    /// Returns the `CGDirectDisplayID` of the display.
    ///
    /// # Returns
    ///
    /// The `CGDirectDisplayID` of the display.
    pub fn id(&self) -> CGDirectDisplayID {
        self.id
    }

    /// Queries `SkyLight` for the display's current system menu bar height
    /// (returns `0` when menu bar auto-hide is enabled).
    pub fn system_menubar_height(id: CGDirectDisplayID) -> i32 {
        let mut menubar_height: u32 = 0;
        unsafe { SLSGetDisplayMenubarHeight(id, &raw mut menubar_height) };
        menubar_height.cast_signed()
    }

    pub fn locate_dock(&self, visible_frame: &IRect) -> DockPosition {
        // `NSScreen.visibleFrame` always excludes the OS menu bar / notch,
        // never Paneru's `menubar_height` config override.
        let top_inset = self.menubar_height.max(self.notch_height);
        if self.bounds.min.x < visible_frame.min.x {
            DockPosition::Left(visible_frame.min.x - self.bounds.min.x)
        } else if visible_frame.width() < self.bounds.width() {
            DockPosition::Right(self.bounds.max.x - visible_frame.max.x)
        } else if visible_frame.height() < self.bounds.height() - top_inset {
            DockPosition::Bottom(self.bounds.height() - visible_frame.height() - top_inset)
        } else {
            DockPosition::Hidden
        }
    }

    pub fn bounds(&self) -> IRect {
        let mut bounds = self.bounds;
        bounds.min.y += self.menubar_height();
        bounds
    }

    /// The whole display, menu bar included (`bounds` starts below it).
    pub fn frame(&self) -> IRect {
        self.bounds
    }

    pub fn width(&self) -> i32 {
        self.bounds().width()
    }

    pub fn raw_menubar_height(&self) -> i32 {
        self.menubar_height
    }

    pub fn set_menubar_height(&mut self, height: i32) {
        self.menubar_height = height;
    }

    pub fn menubar_height(&self) -> i32 {
        self.menubar_height_override
            .unwrap_or(self.menubar_height)
            .max(self.notch_height)
    }

    pub fn menubar_height_override(&self) -> Option<i32> {
        self.menubar_height_override
    }

    pub fn set_menubar_height_override(&mut self, height: Option<i32>) {
        self.menubar_height_override = height;
    }

    pub fn notch_height(&self) -> i32 {
        self.notch_height
    }

    pub fn set_notch_height(&mut self, height: i32) {
        self.notch_height = height;
    }

    #[instrument(level = Level::TRACE, skip_all, ret)]
    pub fn actual_display_bounds(&self, dock: Option<&DockPosition>, config: &Config) -> IRect {
        let (pad_top, pad_right, pad_bottom, pad_left) = config.edge_padding();
        let mut viewport = self.bounds();
        viewport.min.x += pad_left;
        viewport.min.y += pad_top;
        viewport.max.x -= pad_right;
        viewport.max.y -= pad_bottom;

        match dock {
            Some(DockPosition::Bottom(size)) => viewport.max.y -= size,
            Some(DockPosition::Left(size)) => {
                viewport.min.x += size;
            }
            Some(DockPosition::Right(size)) => viewport.max.x -= size,
            _ => (),
        }
        viewport
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_dock_ignores_menubar_height_override() {
        let mut display = Display::new(1, IRect::new(0, 0, 3008, 1692), 31);
        display.set_menubar_height_override(Some(0));

        // Visible frame excludes only the 31px OS menu bar -> Dock is hidden,
        // even though the config overrides menubar_height to 0.
        let hidden_visible = IRect::new(0, 0, 3008, 1661);
        assert_eq!(display.locate_dock(&hidden_visible), DockPosition::Hidden);

        // Visible frame excludes both the 31px OS menu bar and a 90px bottom Dock.
        let bottom_visible = IRect::new(0, 90, 3008, 1661);
        assert_eq!(
            display.locate_dock(&bottom_visible),
            DockPosition::Bottom(90)
        );
    }
}

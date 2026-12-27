use accessibility_sys::{AXObserverGetRunLoopSource, AXUIElementRef};
use core::ptr::NonNull;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSScreen;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFNumberType, CFRetained, CFRunLoop, CFRunLoopMode,
    CFRunLoopSource, CFString, CFType, Type, kCFTypeArrayCallBacks,
};
use objc2_core_graphics::{CGDirectDisplayID, CGError};
use objc2_foundation::{NSNumber, NSString, NSUserDefaults, ns_string};
use std::{
    ffi::{CStr, OsStr, c_int, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
};
use stdext::function_name;
use tracing::debug;

use crate::{
    errors::{Error, Result},
    manager::{AXUIElementCopyAttributeValue, ax_window_id},
    platform::{OSStatus, WinID},
};

/// Writes `value` as pretty-printed JSON to `path` via a sibling `.json.tmp`
/// file and atomic rename so a crash mid-save never truncates the previous file.
pub fn write_json_atomic<T: serde::Serialize + ?Sized>(
    path: &Path,
    value: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, json)?;
    std::fs::rename(tmp_path, path)
}

/// Half-open point-in-rect containment (`min <= point < max` on both axes).
#[must_use]
pub fn rect_contains(rect: bevy::math::IRect, point: crate::manager::Origin) -> bool {
    (rect.min.x..rect.max.x).contains(&point.x) && (rect.min.y..rect.max.y).contains(&point.y)
}

/// Converts an ECS [`bevy::math::IRect`] to the wire/query [`crate::types::state::Frame`].
#[must_use]
pub fn frame_from_irect(rect: bevy::math::IRect) -> crate::types::state::Frame {
    crate::types::state::Frame {
        x: rect.min.x,
        y: rect.min.y,
        width: rect.width(),
        height: rect.height(),
    }
}

/// Converts a floating-point pixel measurement into whole pixels.
///
/// Rounds rather than truncates, since truncating biases every derived
/// coordinate by up to a pixel and those errors compound through downstream
/// layout math. Clamped to `i32`'s range first, so the cast below cannot
/// truncate.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "clamped to i32's range and rounded above, so the cast is exact"
)]
pub fn round_px(value: f64) -> i32 {
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Returns `true` if macOS is currently in Dark Mode.
pub fn is_dark_mode() -> bool {
    autoreleasepool(|_| {
        let defaults = NSUserDefaults::standardUserDefaults();
        let style = defaults.stringForKey(ns_string!("AppleInterfaceStyle"));
        // For dark themes, this will contain Some("Dark");
        style.is_some()
    })
}

#[derive(Debug)]
pub struct AXUIWrapper;
unsafe impl objc2_core_foundation::Type for AXUIWrapper {}

impl AXUIWrapper {
    /// Converts `self` into a raw mutable pointer of type `T`.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The target type for the raw pointer.
    ///
    /// # Returns
    ///
    /// A raw mutable pointer to `T`.
    pub fn as_ptr<T>(&self) -> *mut T {
        NonNull::from(self).cast::<T>().as_ptr()
    }

    /// Converts a raw mutable pointer of type `T` into a `NonNull<Self>`.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The type of the input raw pointer.
    ///
    /// # Arguments
    ///
    /// * `ptr` - The raw mutable pointer.
    ///
    /// # Returns
    ///
    /// `Ok(NonNull<Self>)` if the pointer is not null, otherwise `Err(Error)`.
    pub fn from_ptr<T>(ptr: *mut T) -> Result<NonNull<Self>> {
        NonNull::new(ptr)
            .map(std::ptr::NonNull::cast)
            .ok_or_else(|| Error::InvalidInput(format!("{}: nullptr passed.", function_name!())))
    }

    /// Wraps an already retained raw pointer of type `T` into a `CFRetained<Self>`.
    /// This function assumes the caller has already handled the retention count.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The type of the input raw pointer.
    ///
    /// # Arguments
    ///
    /// * `ptr` - The already retained raw mutable pointer.
    ///
    /// # Returns
    ///
    /// `Ok(CFRetained<Self>)` if the pointer is valid, otherwise `Err(Error)`.
    pub fn from_retained<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
        let ptr = Self::from_ptr(ptr)?;
        Ok(unsafe { CFRetained::from_raw(ptr) })
    }

    /// Retains a raw pointer of type `T` and wraps it into a `CFRetained<Self>`.
    /// This function increments the retention count.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The type of the input raw pointer.
    ///
    /// # Arguments
    ///
    /// * `ptr` - The raw mutable pointer to retain.
    ///
    /// # Returns
    ///
    /// `Ok(CFRetained<Self>)` if the pointer is valid, otherwise `Err(Error)`.
    pub fn retain<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
        let ptr = Self::from_ptr(ptr)?;
        Ok(unsafe { ptr.as_ref() }.retain())
    }
}

impl<T> std::convert::AsRef<T> for AXUIWrapper {
    /// Provides a shared reference to the inner data as type `T`.
    ///
    /// # Returns
    ///
    /// A shared reference to `T`.
    fn as_ref(&self) -> &T {
        let ptr = NonNull::from(self).cast();
        unsafe { ptr.as_ref() }
    }
}

impl std::fmt::Display for AXUIWrapper {
    /// Formats the `AXUIWrapper` for display, showing the raw pointer value.
    ///
    /// # Arguments
    ///
    /// * `f` - The formatter.
    ///
    /// # Returns
    ///
    /// A `std::fmt::Result`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_ptr::<AXUIElementRef>())
    }
}

/// Toll-free bridges an `&NSString` (such as a compile-time `ns_string!`) into
/// an `&CFString` with zero allocations or retain/release traffic.
#[must_use]
pub fn as_cf_string(ns: &NSString) -> &CFString {
    // SAFETY: `NSString` and `CFString` are toll-free bridged on macOS.
    unsafe { &*(&raw const *ns).cast::<CFString>() }
}

pub trait AXUIAttributes {
    fn subrole(&self) -> Result<String> {
        self.get_attribute::<CFString>(as_cf_string(ns_string!("AXSubrole")))
            .map(|value| value.to_string())
    }

    fn role(&self) -> Result<String> {
        self.get_attribute::<CFString>(as_cf_string(ns_string!("AXRole")))
            .map(|value| value.to_string())
    }

    fn title(&self) -> Result<String> {
        self.get_attribute::<CFString>(as_cf_string(ns_string!("AXTitle")))
            .map(|value| value.to_string())
    }

    fn minimized(&self) -> Result<bool> {
        self.get_attribute::<CFBoolean>(as_cf_string(ns_string!("AXMinimized")))
            .map(|value| CFBoolean::value(&value))
    }

    fn full_screen(&self) -> Result<bool> {
        self.get_attribute::<CFBoolean>(as_cf_string(ns_string!("AXFullScreen")))
            .map(|value| CFBoolean::value(&value))
    }

    fn focused_window_element(&self) -> Result<CFRetained<AXUIWrapper>> {
        self.get_attribute::<AXUIWrapper>(as_cf_string(ns_string!("AXFocusedWindow")))
    }

    fn focused_window_id(&self) -> Result<WinID> {
        self.focused_window_element()
            .and_then(|focused| ax_window_id(focused.as_ptr()))
    }

    fn windows(&self) -> Result<Vec<CFRetained<AXUIWrapper>>> {
        let array =
            self.get_attribute::<CFArray<AXUIWrapper>>(as_cf_string(ns_string!("AXWindows")))?;
        Ok(array.to_vec())
    }

    fn get_attribute<T: Type>(&self, name: &CFString) -> Result<CFRetained<T>>;
}

impl AXUIAttributes for CFRetained<AXUIWrapper> {
    fn get_attribute<T: Type>(&self, name: &CFString) -> Result<CFRetained<T>> {
        let mut attribute: *mut CFType = null_mut();
        unsafe { AXUIElementCopyAttributeValue(self.as_ptr(), name, &mut attribute) }
            .to_result(function_name!())?;
        NonNull::new(attribute)
            .map(|ptr| unsafe { CFRetained::from_raw(ptr.cast()) })
            .ok_or_else(|| Error::InvalidInput(format!("nullptr while getting attribute {name}.")))
    }
}

/// Creates a new `CFArray` from a slice of values and a specified `CFNumberType`.
///
/// # Type Parameters
///
/// * `T` - The type of the values in the input slice.
///
/// # Arguments
///
/// * `values` - A slice containing the values to be added to the array.
/// * `cftype` - The `CFNumberType` representing the type of numbers in the array.
///
/// # Returns
///
/// `Ok(CFRetained<CFArray>)` with the created array if successful, otherwise `Err(Error)`.
pub fn create_array<T>(values: &[T], cftype: CFNumberType) -> Result<CFRetained<CFArray>> {
    let numbers = values
        .iter()
        .filter_map(|value: &T| unsafe {
            CFNumber::new(None, cftype, NonNull::from(value).as_ptr().cast())
        })
        .collect::<Vec<_>>();

    let mut ptrs = numbers
        .iter()
        .map(|num| NonNull::from(&**num).as_ptr() as *const c_void)
        .collect::<Vec<_>>();

    unsafe {
        CFArray::new(
            None,
            ptrs.as_mut_ptr(),
            numbers.len().try_into()?,
            &raw const kCFTypeArrayCallBacks,
        )
    }
    .ok_or_else(|| Error::InvalidInput(format!("{}: can not create an array.", function_name!())))
}

/// Retrieves the `CFRunLoopSource` associated with an `AXObserver`.
///
/// # Arguments
///
/// * `observer` - A reference to the `AXUIWrapper` wrapping the `AXObserverRef`.
///
/// # Returns
///
/// `Some(&CFRunLoopSource)` if a run loop source is found, otherwise `None`.
fn run_loop_source(observer: &AXUIWrapper) -> Option<&CFRunLoopSource> {
    let ptr = NonNull::new(unsafe { AXObserverGetRunLoopSource(observer.as_ptr()) })?;
    Some(unsafe { ptr.cast::<CFRunLoopSource>().as_ref() })
}

/// Adds the `CFRunLoopSource` of an `AXObserver` to the main run loop.
///
/// # Arguments
///
/// * `observer` - A reference to the `AXUIWrapper` wrapping the `AXObserverRef`.
/// * `mode` - An optional `CFRunLoopMode` for adding the source.
///
/// # Returns
///
/// `Ok(())` if the run loop source is added successfully, otherwise `Err(Error)`.
pub fn add_run_loop(observer: &AXUIWrapper, mode: Option<&CFRunLoopMode>) -> Result<()> {
    let run_loop = run_loop_source(observer);

    match CFRunLoop::main() {
        Some(main_loop) if run_loop.is_some() => {
            debug!(
                "add runloop: {run_loop:?} observer {:?}",
                observer.as_ptr::<CFRunLoopSource>(),
            );
            CFRunLoop::add_source(&main_loop, run_loop, mode);
            Ok(())
        }
        _ => Err(Error::PermissionDenied(format!(
            "Unable to register run loop source for observer {:?} ",
            observer.as_ptr::<CFRunLoopSource>(),
        ))),
    }
}

/// Invalidates and removes the `CFRunLoopSource` of an `AXObserver` from the main run loop.
///
/// # Arguments
///
/// * `observer` - A reference to the `AXUIWrapper` wrapping the `AXObserverRef`.
pub fn remove_run_loop(observer: &AXUIWrapper) {
    if let Some(run_loop_source) = run_loop_source(observer) {
        debug!(
            "removing runloop: {run_loop_source:?} observer {:?}",
            observer.as_ptr::<CFRunLoopSource>(),
        );
        CFRunLoopSource::invalidate(run_loop_source);
    }
}

/// Returns the path of the current executable.
#[must_use]
pub fn exe_path() -> Option<PathBuf> {
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        fn _NSGetExecutablePath(buf: *mut u8, buf_size: *mut u32) -> c_int;
    }

    let mut path_buf = [0_u8; 4096];

    let mut path_buf_size = u32::try_from(path_buf.len()).ok()?;
    let path = unsafe { _NSGetExecutablePath(path_buf.as_mut_ptr(), &raw mut path_buf_size) == 0 }
        .then(|| CStr::from_bytes_until_nul(&path_buf).ok())??;
    Some(OsStr::from_bytes(path.to_bytes()).into())
}

pub fn symlink_target(path: &Path) -> Option<PathBuf> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
        && let Ok(target) = std::fs::canonicalize(path)
    {
        Some(target)
    } else {
        None
    }
}

pub trait MacResult {
    fn to_result(self, place: &str) -> Result<()>;
}

impl MacResult for OSStatus {
    fn to_result(self, place: &str) -> Result<()> {
        match self {
            0 => Ok(()),
            err => Err(Error::Generic(format!("{place}: MacOS Error Code: {err}"))),
        }
    }
}

impl MacResult for CGError {
    fn to_result(self, place: &str) -> Result<()> {
        match self {
            CGError::Success => Ok(()),
            err => Err(Error::Generic(format!(
                "{place}: MacOS Error Code: {err:?}"
            ))),
        }
    }
}

pub fn read_screen_property<F, R>(
    screens: &Retained<objc2_foundation::NSArray<NSScreen>>,
    display_id: CGDirectDisplayID,
    getter: F,
) -> Option<R>
where
    F: Fn(Retained<NSScreen>) -> R,
{
    screens.iter().find_map(|screen| {
        let dict = screen.deviceDescription();
        let numbers = unsafe { dict.cast_unchecked::<NSString, NSNumber>() };
        let id = numbers.objectForKey(ns_string!("NSScreenNumber"));
        id.is_some_and(|id| id.as_u32() == display_id)
            .then(|| getter(screen))
    })
}

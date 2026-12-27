use std::{ffi::c_void, os::raw::c_float, ptr::NonNull};

use accessibility_sys::AXUIElementRef;
use objc2_core_foundation::{CFArray, CFMutableData, CFString, CFType, CFUUID, CGPoint};
use objc2_core_graphics::{CGDirectDisplayID, CGError};

use crate::platform::{CFStringRef, ConnID, OSStatus, Pid, ProcessSerialNumber, WinID};

#[link(name = "SkyLight", kind = "framework")]
unsafe extern "C" {
    /// Retrieves the window ID (`WinID`) associated with an Accessibility UI element.
    ///
    /// # Arguments
    ///
    /// * `element` - An `AXUIElementRef` pointing to the UI element.
    /// * `wid` - A mutable reference to a `WinID` where the window ID will be stored.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    ///
    /// # Original signature
    /// extern `AXError` _AXUIElementGetWindow(AXUIElementRef ref, `uint32_t` *wid);
    pub fn _AXUIElementGetWindow(element: AXUIElementRef, wid: &mut WinID) -> OSStatus;

    /// Retrieves the main connection ID for the `SkyLight` API.
    /// This connection ID is required for most `SkyLight` API calls.
    ///
    /// # Returns
    ///
    /// A `ConnID` representing the main connection ID.
    ///
    /// # Original signature
    /// extern int SLSMainConnectionID(void);
    pub fn SLSMainConnectionID() -> ConnID;

    /// Reports whether a window is currently ordered into the window list.
    pub fn SLSWindowIsOrderedIn(cid: ConnID, window_id: WinID, ordered_in: &mut u8) -> OSStatus;

    /// Retrieves the bounding rectangle (`CGRect`) of a window.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `window_id` - The `WinID` of the window.
    /// * `frame` - A mutable reference to a `CGRect` where the window bounds will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLSGetWindowBounds(int cid, `uint32_t` wid, `CGRect` *frame);
    // pub fn SLSGetWindowBounds(cid: ConnID, window_id: WinID, frame: &mut CGRect) -> CGError;

    /// Moves a window to a new position at the compositor level (no IPC to the app).
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `wid` - The `WinID` of the window to move.
    /// * `point` - A pointer to a `CGPoint` with the new origin.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    // pub fn SLSMoveWindow(cid: ConnID, wid: WinID, point: *const CGPoint) -> CGError;

    /// Copies the managed display identifier for a given window.
    /// This function returns a `CFStringRef` that identifies the display where the window is currently located.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `window_id` - The `WinID` of the window.
    ///
    /// # Returns
    ///
    /// A `CFStringRef` representing the display identifier, or `NULL` if not found.
    ///
    /// # Original signature
    /// extern `CFStringRef` SLSCopyManagedDisplayForWindow(int cid, `uint32_t` wid);
    // pub fn SLSCopyManagedDisplayForWindow(cid: ConnID, window_id: WinID) -> CFStringRef;

    /// Copies the best managed display identifier for a given rectangle.
    /// This function determines which display best contains or is intersected by the provided rectangle.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `frame` - The `CGRect` to find the best display for.
    ///
    /// # Returns
    ///
    /// A `CFStringRef` representing the best display identifier, or `NULL` if not found.
    ///
    /// # Original signature
    /// extern `CFStringRef` SLSCopyBestManagedDisplayForRect(int cid, `CGRect` rect);
    // pub fn SLSCopyBestManagedDisplayForRect(cid: ConnID, frame: CGRect) -> CFStringRef;

    /// Copies the managed space IDs (`u64` `CFNumber`s) hosting the given windows (`SInt32` `CFNumber`s).
    ///
    /// # Original signature
    /// extern `CFArrayRef` SLSCopySpacesForWindows(int cid, int selector, `CFArrayRef` `window_list`);
    pub fn SLSCopySpacesForWindows(
        cid: ConnID,
        selector: i32,
        window_list: *const CFArray,
    ) -> *mut CFArray<CFType>;

    /// Creates a `CFUUIDRef` from a `CGDirectDisplayID`.
    ///
    /// # Arguments
    ///
    /// * `display` - The `CGDirectDisplayID` of the display.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFUUID` if successful, or `NULL` if the UUID cannot be created.
    ///
    /// # Original signature
    /// extern `CFUUIDRef` `CGDisplayCreateUUIDFromDisplayID`(`uint32_t` did);
    pub fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> *mut CFUUID;

    /// Retrieves the `CGDirectDisplayID` from a `CFUUID`.
    ///
    /// # Arguments
    ///
    /// * `display` - A reference to the `CFUUID`.
    ///
    /// # Returns
    ///
    /// A `u32` representing the `CGDirectDisplayID`.
    ///
    /// # Original signature
    /// extern `uint32_t` `CGDisplayGetDisplayIDFromUUID`(`CFUUIDRef` uuid);
    pub fn CGDisplayGetDisplayIDFromUUID(display: &CFUUID) -> u32;

    /// Retrieves the current space ID for a managed display.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `uuid` - A `CFStringRef` representing the display's UUID.
    ///
    /// # Returns
    ///
    /// A `u64` representing the current space ID.
    ///
    /// # Original signature
    /// extern `uint64_t` SLSManagedDisplayGetCurrentSpace(int cid, `CFStringRef` uuid);
    pub fn SLSManagedDisplayGetCurrentSpace(cid: ConnID, uuid: CFStringRef) -> u64;

    /// Returns the type of a space.
    ///
    /// # Returns
    ///
    /// `0` = user/desktop, `4` = fullscreen, `2` = system (e.g. dashboard).
    ///
    /// # Original signature
    /// extern int SLSSpaceGetType(int cid, `uint64_t` `space_id`);
    pub fn SLSSpaceGetType(cid: ConnID, space_id: u64) -> i32;

    /// Copies the active menu bar display identifier.
    /// This function returns a `CFStringRef` that identifies the display where the primary menu bar is currently active.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    ///
    /// # Returns
    ///
    /// A `CFStringRef` representing the active menu bar display identifier, or `NULL` if not found.
    ///
    /// # Original signature
    /// extern `CFStringRef` SLSCopyActiveMenuBarDisplayIdentifier(int cid);
    pub fn SLSCopyActiveMenuBarDisplayIdentifier(cid: ConnID) -> CFStringRef;

    /// Retrieves the height of the menu bar for a given display.
    ///
    /// # Arguments
    ///
    /// * `did` - The `CGDirectDisplayID` of the display.
    /// * `height` - A mutable pointer to a `u32` where the height will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    pub fn SLSGetDisplayMenubarHeight(did: CGDirectDisplayID, height: *mut u32) -> CGError;

    /// Copies a list of windows with specified options and tags.
    /// This function is used to query windows based on their owner, associated spaces, and various options like including minimized windows.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `owner` - The owner connection ID (0 for all windows, or a specific application's `ConnID`).
    /// * `spaces` - A raw pointer to a `CFArray` of space IDs to query within.
    /// * `options` - An integer representing the query options (e.g., `0x2` for normal windows, `0x7` for normal + minimized).
    /// * `set_tags` - A mutable reference to an `i64` to store tags that are set on the returned windows.
    /// * `clear_tags` - A mutable reference to an `i64` to store tags that are cleared on the returned windows.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFArray` of window information (dictionaries), or `NULL` if no windows are found or an error occurs.
    ///
    /// # Original signature
    /// extern `CFArrayRef` SLSCopyWindowsWithOptionsAndTags(int cid, `uint32_t` owner, `CFArrayRef` spaces, `uint32_t` options, `uint64_t` *`set_tags`, `uint64_t` *`clear_tags`);
    pub fn SLSCopyWindowsWithOptionsAndTags(
        cid: ConnID,
        owner: ConnID,
        spaces: *const CFArray,
        options: i32,
        set_tags: &mut i64,
        clear_tags: &mut i64,
    ) -> *mut CFArray;

    /// Retrieves the space management mode for a connection ID.
    /// This function is typically used to check if "Displays have separate Spaces" is enabled.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    ///
    /// # Returns
    ///
    /// An `i32` representing the space management mode (1 if separate spaces are enabled, 0 otherwise).
    ///
    /// # Original signature
    /// extern int SLSGetSpaceManagementMode(int cid);
    pub fn SLSGetSpaceManagementMode(cid: ConnID) -> i32;

    /// Copies a list of managed display spaces.
    /// This function returns an array of dictionaries, where each dictionary describes a managed display and its associated spaces.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFArray` of managed display spaces, or `NULL` if not found or an error occurs.
    ///
    /// # Original signature
    /// extern `CFArrayRef` SLSCopyManagedDisplaySpaces(int cid);
    pub fn SLSCopyManagedDisplaySpaces(cid: ConnID) -> *mut CFArray<CFType>;

    /// Copies a list of associated windows for a given window ID.
    /// This typically refers to child windows or windows grouped with the primary window.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `window_id` - The `WinID` of the window.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFArray` containing associated windows, or `NULL` if not found or an error occurs.
    ///
    /// # Original signature
    /// extern `CFArrayRef` SLSCopyAssociatedWindows(int cid, `uint32_t` wid);
    pub fn SLSCopyAssociatedWindows(cid: ConnID, window_id: WinID) -> *mut CFArray<CFType>;

    /// Queries windows based on a provided `CFArray` of window IDs.
    ///
    /// # Arguments
    ///
    /// * `cid` - The connection ID.
    /// * `windows` - A raw pointer to a `CFArray` of window IDs.
    /// * `count` - The number of windows in the array.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFType` representing the window query result, or `NULL` on failure.
    ///
    /// # Original signature
    /// extern `CFTypeRef` SLSWindowQueryWindows(int cid, `CFArrayRef` windows, int count);
    pub fn SLSWindowQueryWindows(cid: ConnID, windows: *const CFArray, count: isize)
    -> *mut CFType;

    /// Copies windows from a window query result.
    ///
    /// # Arguments
    ///
    /// * `type_ref` - A `NonNull<CFType>` representing the window query result.
    ///
    /// # Returns
    ///
    /// A raw pointer to a `CFType` representing an iterator for the windows, or `NULL` on failure.
    ///
    /// # Original signature
    /// extern `CFTypeRef` SLSWindowQueryResultCopyWindows(CFTypeRef `window_query`);
    pub fn SLSWindowQueryResultCopyWindows(type_ref: NonNull<CFType>) -> *mut CFType;

    /// Advances the window iterator to the next window.
    ///
    /// # Arguments
    ///
    /// * `iterator` - A raw pointer to a `CFType` representing the window iterator.
    ///
    /// # Returns
    ///
    /// `true` if the iterator advanced successfully, `false` otherwise.
    ///
    /// # Original signature
    /// extern bool SLSWindowIteratorAdvance(CFTypeRef iterator);
    pub fn SLSWindowIteratorAdvance(iterator: *const CFType) -> bool;

    /// Retrieves the parent window ID from a window iterator.
    ///
    /// # Arguments
    ///
    /// * `iterator` - A raw pointer to a `CFType` representing the window iterator.
    ///
    /// # Returns
    ///
    /// An `i32` representing the parent window ID.
    ///
    /// # Original signature
    /// extern `uint32_t` SLSWindowIteratorGetParentID(CFTypeRef iterator);
    pub fn SLSWindowIteratorGetParentID(iterator: *const CFType) -> i32;

    /// Retrieves the window ID from a window iterator.
    ///
    /// # Arguments
    ///
    /// * `iterator` - A raw pointer to a `CFType` representing the window iterator.
    ///
    /// # Returns
    ///
    /// An `i32` representing the window ID.
    ///
    /// # Original signature
    /// extern `uint32_t` SLSWindowIteratorGetWindowID(CFTypeRef iterator);
    pub fn SLSWindowIteratorGetWindowID(iterator: *const CFType) -> i32;

    /// Retrieves the tags from a window iterator.
    ///
    /// # Arguments
    ///
    /// * `iterator` - A raw pointer to a `CFType` representing the window iterator.
    ///
    /// # Returns
    ///
    /// An `i64` representing the tags.
    ///
    /// # Original signature
    /// extern `uint64_t` SLSWindowIteratorGetTags(CFTypeRef iterator);
    pub fn SLSWindowIteratorGetTags(iterator: *const CFType) -> i64;

    /// Retrieves the attributes from a window iterator.
    ///
    /// # Arguments
    ///
    /// * `iterator` - A raw pointer to a `CFType` representing the window iterator.
    ///
    /// # Returns
    ///
    /// An `i64` representing the attributes.
    ///
    /// # Original signature
    /// extern `uint64_t` SLSWindowIteratorGetAttributes(CFTypeRef iterator);
    pub fn SLSWindowIteratorGetAttributes(iterator: *const CFType) -> i64;

    /// Retrieves the frontmost process's `ProcessSerialNumber`.
    ///
    /// # Arguments
    ///
    /// * `psn` - A mutable reference to a `ProcessSerialNumber` where the front process's PSN will be stored.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    ///
    /// # Original signature
    /// extern `OSStatus` _SLPSGetFrontProcess(ProcessSerialNumber *psn);
    pub fn _SLPSGetFrontProcess(psn: &mut ProcessSerialNumber) -> OSStatus;

    /// Retrieves the connection ID for a given `ProcessSerialNumber`.
    ///
    /// # Arguments
    ///
    /// * `cid` - The main connection ID.
    /// * `psn` - A reference to the `ProcessSerialNumber`.
    /// * `psn_cid` - A mutable reference to a `ConnID` where the process's connection ID will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLSGetConnectionIDForPSN(int cid, `ProcessSerialNumber` *psn, int *`psn_cid`);
    pub fn SLSGetConnectionIDForPSN(
        cid: ConnID,
        psn: &ProcessSerialNumber,
        psn_cid: &mut ConnID,
    ) -> CGError;

    /// Retrieves the connection ID of the process that owns a window.
    ///
    /// # Arguments
    ///
    /// * `cid` - The main connection ID.
    /// * `wid` - The `WinID` of the window.
    /// * `wid_cid` - A mutable reference to a `ConnID` where the owner's connection ID will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLSGetWindowOwner(int cid, `uint32_t` wid, int *`wid_cid`);
    pub fn SLSGetWindowOwner(cid: ConnID, wid: WinID, wid_cid: &mut ConnID) -> CGError;

    /// Retrieves the process ID behind a connection.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `pid` - A mutable reference to a `Pid` where the process ID will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLSConnectionGetPID(int cid, `pid_t` *pid);
    pub fn SLSConnectionGetPID(cid: ConnID, pid: &mut Pid) -> CGError;

    /// Sets the frontmost process with additional options and a target window ID.
    /// This function brings the specified process to the front and can optionally focus on a specific window within that process.
    ///
    /// # Arguments
    ///
    /// * `psn` - A reference to the `ProcessSerialNumber` of the process to bring to front.
    /// * `window_id` - The `WinID` of the window to focus within the process (0 for no specific window).
    /// * `mode` - A `u32` representing the activation mode (e.g., `0x1` for `kCGSProcessActivateOptionsPreferringOtherApps`).
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` _SLPSSetFrontProcessWithOptions(ProcessSerialNumber *psn, `uint32_t` wid, `uint32_t` mode);
    pub fn _SLPSSetFrontProcessWithOptions(
        psn: &ProcessSerialNumber,
        window_id: WinID,
        mode: u32,
    ) -> CGError;

    /// Posts an event record to a target `ProcessSerialNumber`.
    /// This function sends a low-level event to a specific process, often used for synthetic input.
    ///
    /// # Arguments
    ///
    /// * `psn` - A reference to the `ProcessSerialNumber` of the target process.
    /// * `event` - A raw pointer to the event data (e.g., `CGEventRef` converted to `*const c_void`).
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLPSPostEventRecordTo(ProcessSerialNumber *psn, `uint8_t` *bytes);
    pub fn SLPSPostEventRecordTo(psn: &ProcessSerialNumber, event: *const c_void) -> CGError;

    /// Finds a window and its owner at a specified screen point.
    /// This function can be used to identify which window is under the mouse cursor and its owning application.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `filter_window_id` - A `WinID` to filter the search (0 for no filter).
    /// * `_unused1` - An unused `i64` argument (historically used for options).
    /// * `_unused2` - Another unused `i64` argument.
    /// * `point` - A reference to a `CGPoint` representing the screen coordinate.
    /// * `window_point` - A mutable reference to a `CGPoint` to store the window-relative coordinate of the found window.
    /// * `window_id` - A mutable reference to a `WinID` to store the found window's ID.
    /// * `window_cid` - A mutable reference to a `ConnID` to store the found window's connection ID.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    ///
    /// # Original signature
    /// extern `OSStatus` SLSFindWindowAndOwner(int cid, int zero, int one, int `zero_again`, `CGPoint` *`screen_point`, `CGPoint` *`window_point`, `uint32_t` *wid, int *wcid);
    pub fn SLSFindWindowAndOwner(
        cid: ConnID,
        filter_window_id: WinID,
        _unused1: i64,
        _unused2: i64,
        point: &CGPoint,
        window_point: &mut CGPoint,
        window_id: &mut WinID,
        window_cid: &mut ConnID,
    ) -> OSStatus;

    /// Retrieves the current cursor location.
    ///
    /// # Arguments
    ///
    /// * `cid` - The `ConnID` of the connection.
    /// * `cursor` - A mutable reference to a `CGPoint` where the cursor location will be stored.
    ///
    /// # Returns
    ///
    /// A `CGError` indicating success or failure.
    ///
    /// # Original signature
    /// extern `CGError` SLSGetCurrentCursorLocation(int cid, `CGPoint` *point);
    pub fn SLSGetCurrentCursorLocation(cid: ConnID, cursor: &mut CGPoint) -> CGError;

    /// Copies the value of an accessibility attribute from a UI element.
    ///
    /// # Arguments
    ///
    /// * `element` - An `AXUIElementRef` pointing to the UI element.
    /// * `attribute` - A reference to a `CFString` representing the attribute name (e.g., `kAXWindowsAttribute`).
    /// * `value` - A mutable reference to a raw pointer to a `CFType` where the attribute value will be stored.
    ///
    /// # Returns
    ///
    /// An `i32` indicating success or failure (`kAXErrorSuccess` for success).
    pub fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: &CFString,
        value: &mut *mut CFType,
    ) -> OSStatus;

    /// Fetches multiple accessibility attributes in a single Mach IPC round-trip.
    pub fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: &CFArray<CFString>,
        options: u32,
        values: &mut *mut CFArray<CFType>,
    ) -> OSStatus;

    /// Sets the value of an accessibility attribute for a UI element.
    ///
    /// # Arguments
    ///
    /// * `element` - An `AXUIElementRef` pointing to the UI element.
    /// * `attribute` - A reference to a `CFString` representing the attribute name.
    /// * `value` - A reference to a `CFType` representing the new attribute value.
    ///
    /// # Returns
    ///
    /// An `i32` indicating success or failure (`kAXErrorSuccess` for success).
    pub fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: &CFString,
        value: &CFType,
    ) -> OSStatus;

    /// Reports whether an accessibility attribute of a UI element can be set.
    pub fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: &CFString,
        settable: &mut u8,
    ) -> OSStatus;

    /// Performs an action on an accessibility UI element.
    ///
    /// # Arguments
    ///
    /// * `element` - An `AXUIElementRef` pointing to the UI element.
    /// * `action` - A reference to a `CFString` representing the action to perform (e.g., `kAXRaiseAction`).
    ///
    /// # Returns
    ///
    /// An `i32` indicating success or failure (`kAXErrorSuccess` for success).
    pub fn AXUIElementPerformAction(element: AXUIElementRef, action: &CFString) -> OSStatus;

    /// Creates an `AXUIElementRef` from a remote token (`CFDataRef`).
    /// This is often used to get an `AXUIElementRef` for windows on inactive spaces or to access windows that are not directly discoverable through other Accessibility APIs.
    ///
    /// # Arguments
    ///
    /// * `data` - A reference to a `CFMutableData` containing the remote token, which includes process ID and window details.
    ///
    /// # Returns
    ///
    /// An `AXUIElementRef` if successful, or `NULL` if the element cannot be created from the token.
    ///
    /// # Original signature
    /// extern `AXUIElementRef` _AXUIElementCreateWithRemoteToken(CFDataRef data);
    pub fn _AXUIElementCreateWithRemoteToken(data: &CFMutableData) -> AXUIElementRef;

    // The SLS version of the brightness function
    pub fn SLSSetWindowListBrightness(
        cid: ConnID,
        window_list: *const WinID,
        brightness_levels: *const c_float,
        count: isize,
    ) -> CGError;
}

use mockall::automock;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{
    NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSString,
};
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use tracing::debug;

use crate::ecs::BProcess;
use crate::platform::{OSStatus, Pid, ProcessSerialNumber, WorkspaceObserver};

unsafe extern "C" {
    /// Get a copy of the name of a process.
    ///
    /// # Deprecated
    /// Use the `localizedName` property of the appropriate `NSRunningApplication` object.
    ///
    /// # Discussion
    /// Use this call to get the name of a process as a `CFString`. The name returned is a copy,
    /// so the caller must `CFRelease` the name when finished with it. The difference between
    /// this call and the `processName` field filled in by `GetProcessInformation` is that
    /// the name here is a `CFString`, and thus is capable of representing a multi-lingual name,
    /// whereas previously only a mac-encoded string was possible.
    ///
    /// # Mac OS X threading
    /// Thread safe since version 10.3
    ///
    /// # Arguments
    ///
    /// * `psn` - Serial number of the target process.
    /// * `name` - `CFString` representing the name of the process (must be released by caller with `CFRelease`).
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    ///
    /// # Original signature:
    /// `OSStatus` CopyProcessName(const `ProcessSerialNumber` *psn, `CFStringRef` *name);
    fn CopyProcessName(psn: *const ProcessSerialNumber, name: *mut *const CFString) -> OSStatus;

    /// Get the UNIX process ID corresponding to a process.
    ///
    /// # Deprecated
    /// Use the `processIdentifier` property of the appropriate `NSRunningApplication` object.
    ///
    /// # Discussion
    /// Given a Process serial number, this call will get the UNIX process ID for that process.
    /// Note that this call does not make sense for Classic apps, since they all share a single
    /// UNIX process ID.
    ///
    /// # Mac OS X threading
    /// Thread safe since version 10.3
    ///
    /// # Arguments
    ///
    /// * `psn` - Serial number of the target process.
    /// * `pid` - UNIX process ID of the process.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    /// # Original signature:
    /// `OSStatus` GetProcessPID(const `ProcessSerialNumber` *psn, `pid_t` *pid);
    fn GetProcessPID(psn: *const ProcessSerialNumber, pid: *mut Pid) -> OSStatus;
}

/// Defines the interface for interacting with a macOS process, abstracting OS-specific details.
#[automock]
pub trait ProcessApi: Send + Sync {
    /// Checks if the process is observable (i.e., has a regular activation policy).
    /// This typically means the application is a standard GUI application that can be managed by the window manager.
    ///
    /// # Returns
    ///
    /// `true` if the process is observable, `false` otherwise.
    fn is_observable(&mut self) -> bool;
    /// Returns the name of the process.
    fn name(&self) -> &str;
    /// Returns the process ID (`Pid`) of the process.
    fn pid(&self) -> Pid;
    /// Returns the process serial number (`ProcessSerialNumber`) of the process.
    fn psn(&self) -> ProcessSerialNumber;
    /// Returns the bundle identifier associated with this process, if an
    /// `NSRunningApplication` has been resolved and reports one.
    fn bundle_id(&self) -> Option<String>;
    /// Checks if the process is ready for full window management.
    /// This typically involves ensuring the application has finished launching and is observable.
    ///
    /// # Returns
    ///
    /// `true` if the process is ready, `false` otherwise.
    fn ready(&mut self) -> bool;
    /// Forces the process to be treated as manageable even if macOS reports it as
    /// unobservable. This is used for user-configured apps such as `LSUIElement`
    /// background apps that still create standard windows.
    ///
    /// # Arguments
    ///
    /// * `force` - If `true`, skip the observable check in `ready()`.
    fn force_manage(&mut self, force: bool);
}

/// `ProcessOS` is a concrete implementation of the `ProcessApi` trait for macOS.
/// It wraps a `Pin<Box<Process>>` and provides access to its underlying process information.
pub struct ProcessOS {
    /// The pinned boxed `Process` instance.
    pub inner: Pin<Box<Process>>,
}

impl ProcessApi for ProcessOS {
    /// Delegates the `is_observable` call to the inner `Process`.
    fn is_observable(&mut self) -> bool {
        self.inner.is_observable()
    }

    /// Returns the name of the inner `Process`.
    fn name(&self) -> &str {
        self.inner.name.as_str()
    }

    /// Returns the process ID (`Pid`) of the inner `Process`.
    fn pid(&self) -> Pid {
        self.inner.pid
    }

    /// Returns the process serial number (`ProcessSerialNumber`) of the inner `Process`.
    fn psn(&self) -> ProcessSerialNumber {
        self.inner.psn
    }

    /// Returns the bundle identifier of the inner `Process`, if known.
    fn bundle_id(&self) -> Option<String> {
        self.inner.bundle_id()
    }

    /// Delegates the `ready` call to the inner `Process`.
    fn ready(&mut self) -> bool {
        self.inner.ready()
    }

    /// Sets the force-manage flag on the inner `Process`.
    fn force_manage(&mut self, force: bool) {
        self.inner.force_manage(force);
    }
}

impl From<Pin<Box<Process>>> for BProcess {
    /// Converts a `Pin<Box<Process>>` into a `BProcess` by wrapping it in `ProcessOS`.
    fn from(inner: Pin<Box<Process>>) -> Self {
        BProcess(Box::new(ProcessOS { inner }))
    }
}

/// `Process` represents a running application process on macOS, containing its serial number, PID, name, and associated `NSRunningApplication`.
/// It also manages observers for application launch and activation policy changes.
#[repr(C)]
pub struct Process {
    /// The process serial number (PSN) of the application.
    pub psn: ProcessSerialNumber,
    /// The UNIX process ID (PID) of the application.
    pub pid: Pid,
    /// The name of the application.
    pub name: String,
    /// An optional `NSRunningApplication` instance, providing access to Cocoa-level application properties.
    application: OnceLock<Retained<NSRunningApplication>>,
    /// The current activation policy of the application (`NSApplicationActivationPolicy.0`).
    policy: AtomicIsize,

    /// A retained reference to the `WorkspaceObserver`, used for KVO.
    pub observer: Retained<WorkspaceObserver>,
    /// Atomic boolean to track if "finishedLaunching" is being observed.
    observing_launched: AtomicBool,
    /// Atomic boolean to track if "activationPolicy" is being observed.
    observing_activated: AtomicBool,
    /// When `true`, the process is treated as manageable regardless of its activation policy.
    force_manage: AtomicBool,
    /// Prevents moving `Process` while its address is registered as a KVO context pointer.
    _pin: PhantomPinned,
}

impl Drop for Process {
    /// Cleans up observers when the `Process` object is dropped.
    /// It ensures that any active key-value observations for "finishedLaunching" and "activationPolicy" are unregistered.
    fn drop(&mut self) {
        self.unobserve_finished_launching();
        self.unobserve_activation_policy();
    }
}

fn lookup_running_application(pid: Pid) -> Option<Retained<NSRunningApplication>> {
    (pid > 0)
        .then(|| NSRunningApplication::runningApplicationWithProcessIdentifier(pid))
        .flatten()
}

impl Process {
    /// Creates a new `Process` instance. It retrieves process information (PID, name) and attempts to get an `NSRunningApplication` instance.
    /// It also initializes the observation flags for application launch and activation policy.
    ///
    /// # Arguments
    ///
    /// * `psn` - A reference to the `ProcessSerialNumber` of the process.
    /// * `observer` - A `Retained<WorkspaceObserver>` for observing workspace events.
    ///
    /// # Returns
    ///
    /// A `Pin<Box<Self>>` containing the new `Process` instance.
    pub fn new(psn: &ProcessSerialNumber, observer: Retained<WorkspaceObserver>) -> Pin<Box<Self>> {
        let mut pid: Pid = 0;
        unsafe { GetProcessPID(psn, NonNull::from(&mut pid).as_ptr()) };

        let mut nameref: *const CFString = std::ptr::null();
        unsafe { CopyProcessName(psn, &raw mut nameref) };
        let name = NonNull::new(nameref.cast_mut())
            .map(|ptr| unsafe { CFRetained::from_raw(ptr) })
            .map(|name| name.to_string())
            .unwrap_or_default();

        // [[NSRunningApplication runningApplicationWithProcessIdentifier:process->pid] retain];
        let application = OnceLock::new();
        if let Some(app) = lookup_running_application(pid) {
            _ = application.set(app);
        }

        Box::pin(Process {
            psn: *psn,
            name,
            pid,
            application,
            policy: AtomicIsize::new(NSApplicationActivationPolicy::Prohibited.0),
            observer,
            observing_launched: AtomicBool::new(false),
            observing_activated: AtomicBool::new(false),
            force_manage: AtomicBool::new(false),
            _pin: PhantomPinned,
        })
    }

    /// Returns the cached activation policy of the application.
    pub fn policy(&self) -> NSApplicationActivationPolicy {
        NSApplicationActivationPolicy(self.policy.load(Ordering::Relaxed))
    }

    /// Updates the cached activation policy of the application.
    pub fn set_policy(&self, policy: NSApplicationActivationPolicy) {
        self.policy.store(policy.0, Ordering::Relaxed);
    }

    /// Returns the bundle identifier of the associated `NSRunningApplication`, if known.
    pub fn bundle_id(&self) -> Option<String> {
        self.application
            .get()
            .and_then(|app| app.bundleIdentifier())
            .map(|id| id.to_string())
    }

    /// Checks if the application associated with this process is observable (i.e., has a regular activation policy).
    /// It updates the internal `policy` field based on the `NSRunningApplication`'s activation policy.
    ///
    /// # Returns
    ///
    /// `true` if the application is observable, `false` otherwise.
    pub fn is_observable(&self) -> bool {
        if let Some(app) = self.application.get() {
            let policy = app.activationPolicy();
            self.set_policy(policy);
            policy == NSApplicationActivationPolicy::Regular
        } else {
            self.set_policy(NSApplicationActivationPolicy::Prohibited);
            false
        }
    }

    /// Forces the process to be treated as manageable regardless of its activation policy.
    ///
    /// # Arguments
    ///
    /// * `force` - If `true`, `ready()` will skip the observable check.
    pub fn force_manage(&self, force: bool) {
        self.force_manage.store(force, Ordering::Relaxed);
    }

    /// Checks if the application associated with this process has finished launching.
    /// This relies on the `isFinishedLaunching` method of `NSRunningApplication`.
    ///
    /// # Returns
    ///
    /// `true` if the application has finished launching, `false` otherwise.
    pub fn finished_launching(&self) -> bool {
        self.application
            .get()
            .is_some_and(|app| app.isFinishedLaunching())
    }

    /// Subscribes to "finishedLaunching" key-value observations for the associated `NSRunningApplication`.
    /// This ensures that the process can react when the application completes its launch sequence.
    ///
    /// # Side Effects
    ///
    /// - Adds a KVO observer to the `NSRunningApplication`.
    pub fn observe_finished_launching(&self) {
        if self.application.get().is_some()
            && !self.observing_launched.swap(true, Ordering::Acquire)
        {
            self.observe("finishedLaunching");
        }
    }

    /// Unsubscribes from "finishedLaunching" key-value observations.
    ///
    /// # Side Effects
    ///
    /// - Removes the KVO observer from the `NSRunningApplication`.
    pub fn unobserve_finished_launching(&self) {
        if self.observing_launched.swap(false, Ordering::Release) {
            self.unobserve("finishedLaunching");
        }
    }

    /// Subscribes to "activationPolicy" key-value observations for the associated `NSRunningApplication`.
    /// This allows the process to react to changes in the application's activation state.
    ///
    /// # Side Effects
    ///
    /// - Adds a KVO observer to the `NSRunningApplication`.
    pub fn observe_activation_policy(&self) {
        if self.application.get().is_some()
            && !self.observing_activated.swap(true, Ordering::Acquire)
        {
            self.observe("activationPolicy");
        }
    }

    /// Unsubscribes from "activationPolicy" key-value observations.
    ///
    /// # Side Effects
    ///
    /// - Removes the KVO observer from the `NSRunningApplication`.
    pub fn unobserve_activation_policy(&self) {
        if self.observing_activated.swap(false, Ordering::Release) {
            self.unobserve("activationPolicy");
        }
    }

    /// Helper function to add a key-value observer for a specified `flavor` (key path).
    /// This is a generic method used by `observe_finished_launching` and `observe_activation_policy`.
    ///
    /// # Arguments
    ///
    /// * `flavor` - The key path string to observe (e.g., "finishedLaunching", "activationPolicy").
    ///
    /// # Side Effects
    ///
    /// - Adds a KVO observer to the `NSRunningApplication`.
    fn observe(&self, flavor: &str) {
        if let Some(app) = self.application.get() {
            unsafe {
                let key_path = NSString::from_str(flavor);
                let options = NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial;
                app.addObserver_forKeyPath_options_context(
                    &self.observer,
                    key_path.as_ref(),
                    options,
                    NonNull::from(self).as_ptr().cast(),
                );
            }
            debug!("observing {flavor} for {}", &self.name);
        }
    }

    /// Helper function to remove a key-value observer for a specified `flavor` (key path).
    /// This is a generic method used by `unobserve_finished_launching` and `unobserve_activation_policy`.
    ///
    /// # Arguments
    ///
    /// * `flavor` - The key path string to unobserve.
    ///
    /// # Side Effects
    ///
    /// - Removes a KVO observer from the `NSRunningApplication`.
    fn unobserve(&self, flavor: &str) {
        if let Some(app) = self.application.get() {
            unsafe {
                let key_path = NSString::from_str(flavor);
                app.removeObserver_forKeyPath_context(
                    &self.observer,
                    key_path.as_ref(),
                    NonNull::from(self).as_ptr().cast(),
                );
            }
            debug!("removed {flavor} observers for {}", &self.name);
        }
    }

    /// Checks if the process is ready for window management (finished launching and is observable).
    /// It subscribes to and unsubscribes from observers as needed to ensure the ready state.
    ///
    /// # Returns
    ///
    /// `true` if the process is ready, `false` otherwise.
    ///
    /// # Side Effects
    ///
    /// - Adds or removes KVO observers based on the application's launch and activation state.
    pub fn ready(&self) -> bool {
        self.ready_with(lookup_running_application)
    }

    fn ready_with(
        &self,
        lookup: impl FnOnce(Pid) -> Option<Retained<NSRunningApplication>>,
    ) -> bool {
        // macOS can announce a launch before NSRunningApplication knows the
        // pid, and without it no KVO can ever report readiness. Return before
        // the observe calls below, which have nothing to attach to yet.
        if self.application.get().is_none() {
            if let Some(app) = lookup(self.pid) {
                _ = self.application.set(app);
            } else {
                return false;
            }
        }
        if !self.finished_launching() {
            debug!(
                "{} ({}) is not finished launching, subscribing to finishedLaunching changes",
                self.name, self.pid
            );
            self.observe_finished_launching();
            return false;
        }
        self.unobserve_finished_launching();

        if !self.force_manage.load(Ordering::Relaxed) && !self.is_observable() {
            debug!(
                "{} ({}) is not observable, subscribing to activationPolicy changes",
                self.name, self.pid
            );
            self.observe_activation_policy();
            return false;
        }
        self.unobserve_activation_policy();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventSender;

    fn test_process(pid: Pid) -> Pin<Box<Process>> {
        let (events, _receiver) = EventSender::new();
        Box::pin(Process {
            psn: ProcessSerialNumber {
                high: 0,
                low: pid.max(0).cast_unsigned(),
            },
            pid,
            name: "TestApp".to_string(),
            application: OnceLock::new(),
            policy: AtomicIsize::new(NSApplicationActivationPolicy::Prohibited.0),
            observer: WorkspaceObserver::new(events),
            observing_launched: AtomicBool::new(false),
            observing_activated: AtomicBool::new(false),
            force_manage: AtomicBool::new(false),
            _pin: PhantomPinned,
        })
    }

    #[test]
    fn observe_methods_ignore_missing_application() {
        let process = test_process(42);
        process.observe_finished_launching();
        process.observe_activation_policy();
        assert!(!process.observing_launched.load(Ordering::Relaxed));
        assert!(!process.observing_activated.load(Ordering::Relaxed));

        // Attaching an application later and dropping must not attempt to
        // remove KVO observers that were never registered.
        _ = process
            .application
            .set(NSRunningApplication::currentApplication());
        drop(process);
    }

    #[test]
    fn ready_with_retries_lookup_and_caches_resolved_application() {
        let process = test_process(42);

        let mut queried_pid = None;
        assert!(!process.ready_with(|pid| {
            queried_pid = Some(pid);
            None
        }));
        assert_eq!(queried_pid, Some(42));
        assert!(process.application.get().is_none());
        assert!(!process.observing_launched.load(Ordering::Relaxed));
        assert!(!process.observing_activated.load(Ordering::Relaxed));

        let _ = process.ready_with(|pid| {
            assert_eq!(pid, 42);
            Some(NSRunningApplication::currentApplication())
        });
        assert!(process.application.get().is_some());

        // Once resolved, subsequent readiness checks must reuse the cached application.
        let _ = process.ready_with(|_| panic!("lookup must not rerun once application is cached"));
    }

    #[test]
    fn lookup_running_application_ignores_non_positive_pid() {
        assert!(lookup_running_application(0).is_none());
        assert!(lookup_running_application(-1).is_none());

        let zero_pid = test_process(0);
        assert!(!zero_pid.ready());
        assert!(zero_pid.application.get().is_none());

        let negative_pid = test_process(-1);
        assert!(!negative_pid.ready());
        assert!(negative_pid.application.get().is_none());
    }
}

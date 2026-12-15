//! macOS OBS capture window configuration (`NSWindow.setHasShadow(false)`) and
//! App Nap / occlusion rendering freeze protection (`NSProcessInfo::beginActivityWithOptions_reason`).
//!
//! Only this module enables `unsafe_code`, strictly confined to AppKit / Foundation Objective-C
//! interop boundaries with explicit `// SAFETY:` invariants on every `unsafe` block.

// Rationale: AppKit NSView pointer dereference from `raw-window-handle` and
// `NSProcessInfo::endActivity` require `unsafe` Objective-C FFI calls on macOS.
#![allow(unsafe_code)]

use gpui::Window;

/// Disables the macOS WindowServer drop shadow on a transparent OBS ViewOnly window
/// (`NSWindow.setHasShadow(false)`) so rising note bars never acquire dark shadow fringes
/// under ScreenCaptureKit capture (`docs/architecture.md` §7.3).
///
/// Returns `true` if `setHasShadow(false)` was applied on macOS, or `false` on other platforms.
#[cfg(target_os = "macos")]
pub fn configure_transparent_obs_window(window: &Window) -> bool {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };

    if let RawWindowHandle::AppKit(appkit) = handle.as_raw() {
        let ns_view_ptr = appkit.ns_view.as_ptr().cast::<NSView>();
        // SAFETY: `gpui::Window::window_handle()` returns a live `NSView` owned by the
        // window on the AppKit main thread for the duration of this borrow.
        let ns_view: &NSView = unsafe { &*ns_view_ptr };
        if let Some(ns_window) = ns_view.window() {
            ns_window.setHasShadow(false);
            ns_window.invalidateShadow();
            return true;
        }
    }

    false
}

/// Non-macOS no-op stub for OBS window shadow configuration.
#[cfg(not(target_os = "macos"))]
pub fn configure_transparent_obs_window(_window: &Window) -> bool {
    false
}

/// RAII guard preventing macOS App Nap / occluded-window timer throttling while the ViewOnly
/// OBS capture window is open or live playback/recording is active (`docs/architecture.md` §7.3).
///
/// Holds an `NSProcessInfo` activity token created with
/// `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical`
/// and automatically ends the activity when dropped.
#[cfg(target_os = "macos")]
pub struct AppNapGuard {
    token: objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
}

#[cfg(target_os = "macos")]
impl AppNapGuard {
    /// Begins a latency-critical macOS process activity preventing App Nap throttling.
    #[must_use]
    pub fn acquire(reason: &str) -> Self {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

        let process_info = NSProcessInfo::processInfo();
        let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical;
        let ns_reason = NSString::from_str(reason);
        let token = process_info.beginActivityWithOptions_reason(options, &ns_reason);
        Self { token }
    }
}

#[cfg(target_os = "macos")]
impl Drop for AppNapGuard {
    fn drop(&mut self) {
        use objc2_foundation::NSProcessInfo;

        let process_info = NSProcessInfo::processInfo();
        // SAFETY: `self.token` was returned by `beginActivityWithOptions_reason` on the shared
        // `NSProcessInfo` instance and is ended exactly once here in `Drop`.
        unsafe {
            process_info.endActivity(&self.token);
        }
    }
}

/// Non-macOS zero-sized no-op guard.
#[cfg(not(target_os = "macos"))]
pub struct AppNapGuard;

#[cfg(not(target_os = "macos"))]
impl AppNapGuard {
    /// No-op on non-macOS platforms.
    #[must_use]
    pub const fn acquire(_reason: &str) -> Self {
        Self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_nap_guard_acquires_and_releases_cleanly() {
        let guard = AppNapGuard::acquire("midiseokey unit test");
        drop(guard);
    }
}

//! AppKit configuration and frame delivery for the OBS capture window.
//!
//! Only this module enables `unsafe_code`, strictly confined to AppKit / Foundation Objective-C
//! interop boundaries with explicit `// SAFETY:` invariants on every `unsafe` block.

// Rationale: AppKit NSView pointer dereference from `raw-window-handle` and
// `NSProcessInfo::endActivity` require `unsafe` Objective-C FFI calls on macOS.
#![allow(unsafe_code)]

use crate::view_only::ViewOnlyWindowView;
use gpui::{App, Pixels, Point, Window, WindowHandle};

#[cfg(target_os = "macos")]
use gpui::{Task, WindowVisibility, point, px};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSView, NSWindow, NSWindowOcclusionState, NSWindowStyleMask};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSPoint, NSRect};
#[cfg(target_os = "macos")]
use objc2_quartz_core::CAMetalLayer;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
fn native_view(window: &Window) -> Option<Retained<NSView>> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI's AppKit handle points to a live NSView on the main thread.
    // Keeping it retained lets us use it after releasing the GPUI app borrow.
    unsafe { Retained::retain(appkit.ns_view.as_ptr().cast::<NSView>()) }
}

#[cfg(target_os = "macos")]
fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    native_view(window)?.window()
}

/// Disables the macOS WindowServer drop shadow on a transparent OBS ViewOnly window
/// (`NSWindow.setHasShadow(false)`) so rising note bars never acquire dark shadow fringes
/// under ScreenCaptureKit capture (`docs/architecture.md` §7.3).
///
/// Returns `true` if `setHasShadow(false)` was applied on macOS, or `false` on other platforms.
#[cfg(target_os = "macos")]
pub fn configure_transparent_obs_window(window: &Window) -> bool {
    let Some(native) = native_window(window) else {
        return false;
    };

    native.setHasShadow(false);
    native.invalidateShadow();
    !native.hasShadow()
}

/// Non-macOS no-op stub for OBS window shadow configuration.
#[cfg(not(target_os = "macos"))]
pub fn configure_transparent_obs_window(_window: &Window) -> bool {
    false
}

/// Removes the native titlebar and enables background dragging for the OBS window.
#[cfg(target_os = "macos")]
pub fn configure_borderless_obs_window(handle: WindowHandle<ViewOnlyWindowView>, cx: &App) {
    update_native_window(handle, cx, |native| {
        let had_shadow = native.hasShadow();
        native.setStyleMask(NSWindowStyleMask::Borderless);
        native.setMovableByWindowBackground(native.isMovable());
        native.setHasShadow(had_shadow);
    });
}

/// GPUI's native window options handle the frame on other platforms.
#[cfg(not(target_os = "macos"))]
pub fn configure_borderless_obs_window(_handle: WindowHandle<ViewOnlyWindowView>, _cx: &App) {}

#[cfg(target_os = "macos")]
pub(crate) fn lock_capture_position(
    handle: WindowHandle<ViewOnlyWindowView>,
    locked: bool,
    cx: &App,
) {
    update_native_window(handle, cx, move |native| {
        native.setMovable(!locked);
        native.setMovableByWindowBackground(!locked);
    });
}

/// Change the native frame first, then align the actual GPUI view to backing pixels.
/// AppKit rounds a borderless NSWindow to whole points even on a Retina screen.
#[cfg(target_os = "macos")]
pub(crate) fn resize_capture(window: &mut Window, target: gpui::Size<Pixels>, cx: &App) {
    use objc2_foundation::NSSize;
    let Some(view) = native_view(window) else {
        window.resize(target);
        return;
    };
    let size = NSSize::new(
        f64::from(target.width.as_f32()),
        f64::from(target.height.as_f32()),
    );
    cx.spawn(async move |_| {
        let Some(native) = view.window() else { return };
        let outer = NSSize::new(size.width.ceil(), size.height.ceil());
        native.setContentSize(outer);
        if let Some(content) = native.contentView() {
            // Leave any fractional-point padding on the bottom and right, outside
            // the drawable. The top-left origin is stable when sizes change.
            content.setFrameOrigin(NSPoint::new(0.0, outer.height - size.height));
            content.setFrameSize(size);
            view.setFrameSize(size);
        }
    })
    .detach();
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn resize_capture(window: &mut Window, target: gpui::Size<Pixels>, _cx: &App) {
    window.resize(target);
}

/// Moves the macOS OBS window using a logical top-left offset from its current display.
#[cfg(target_os = "macos")]
pub fn set_obs_window_position(
    handle: WindowHandle<ViewOnlyWindowView>,
    position: Point<Pixels>,
    cx: &App,
) {
    update_native_window(handle, cx, move |native| {
        if let Some(screen) = native.screen() {
            native.setFrameTopLeftPoint(screen_to_native_position(screen.frame(), position));
        }
    });
}

/// Native position changes are currently supported on macOS.
#[cfg(not(target_os = "macos"))]
pub fn set_obs_window_position(
    _handle: WindowHandle<ViewOnlyWindowView>,
    _position: Point<Pixels>,
    _cx: &App,
) {
}

#[cfg(target_os = "macos")]
fn update_native_window(
    handle: WindowHandle<ViewOnlyWindowView>,
    cx: &App,
    update: impl FnOnce(&NSWindow) + 'static,
) {
    cx.spawn(async move |cx| {
        if let Ok(Some(native)) = handle.update(cx, |_, window, _| native_window(window)) {
            // Changing an AppKit frame or style can synchronously run GPUI's
            // resize/move callbacks. They need to be able to borrow the app.
            update(&native);
        }
    })
    .detach();
}

/// Reads the OBS window's logical top-left offset from its current display.
#[cfg(target_os = "macos")]
pub fn obs_window_position(window: &Window) -> Option<Point<Pixels>> {
    let native = native_window(window)?;
    let screen = native.screen()?.frame();
    let frame = native.frame();
    Some(native_to_screen_position(
        screen,
        NSPoint::new(frame.origin.x, frame.origin.y + frame.size.height),
    ))
}

/// Reads GPUI's logical window position on other platforms.
#[cfg(not(target_os = "macos"))]
pub fn obs_window_position(window: &Window) -> Option<Point<Pixels>> {
    Some(window.bounds().origin)
}

#[cfg(target_os = "macos")]
fn screen_to_native_position(screen: NSRect, position: Point<Pixels>) -> NSPoint {
    NSPoint::new(
        screen.origin.x + position.x.as_f32() as f64,
        screen.origin.y + screen.size.height - position.y.as_f32() as f64,
    )
}

#[cfg(target_os = "macos")]
fn native_to_screen_position(screen: NSRect, top_left: NSPoint) -> Point<Pixels> {
    point(
        px((top_left.x - screen.origin.x) as f32),
        px((screen.origin.y + screen.size.height - top_left.y) as f32),
    )
}

#[cfg(target_os = "macos")]
fn metal_layer(view: &NSView) -> Option<Retained<CAMetalLayer>> {
    view.layer()?.downcast().ok()
}

/// Reads the Metal layer's physical drawable dimensions.
#[cfg(target_os = "macos")]
pub fn obs_drawable_size(window: &Window) -> Option<[u32; 2]> {
    let view = native_view(window)?;
    let drawable = metal_layer(&view)?.drawableSize();
    Some([drawable.width as u32, drawable.height as u32])
}

/// Non-macOS backends do not expose a Metal layer.
#[cfg(not(target_os = "macos"))]
pub fn obs_drawable_size(_window: &Window) -> Option<[u32; 2]> {
    None
}

/// Installs a timer-driven frame source for the lifetime of the OBS window.
#[cfg(target_os = "macos")]
pub fn start_occlusion_fallback(handle: WindowHandle<ViewOnlyWindowView>, cx: &App) {
    cx.spawn(async move |cx| {
        let _ = handle.update(cx, |_, window, cx| {
            let mut fallback = (!window.is_visible()).then(|| occluded_frames(handle, cx));
            window
                .observe_window_visibility(move |visibility, _, cx| match visibility {
                    WindowVisibility::Visible => fallback = None,
                    WindowVisibility::Hidden if fallback.is_none() => {
                        fallback = Some(occluded_frames(handle, cx));
                    }
                    WindowVisibility::Hidden => {}
                })
                .detach();
        });
    })
    .detach();
}

#[cfg(target_os = "macos")]
fn occluded_frames(handle: WindowHandle<ViewOnlyWindowView>, cx: &App) -> Task<()> {
    use objc2::msg_send;

    cx.spawn(async move |cx| {
        let timer = cx.background_executor().clone();
        let mut next_frame = timer.now();
        loop {
            let Ok((target, refresh_interval)) = handle.update(cx, |_, window, cx| {
                (occluded_drawable(window), window.refresh_interval(cx))
            }) else {
                break;
            };
            let interval = if let Some((view, layer)) = target {
                // GPUI 0.3's CALayer delegate invokes its frame callback with
                // draw demand and next-frame callbacks intact. That callback
                // builds the scene and presents through MacWindow::draw.
                // SAFETY: The retained GPUI view implements this selector and
                // the CAMetalLayer is its own backing layer. This main-thread
                // task has released its GPUI app borrow before the callback.
                unsafe {
                    let _: () = msg_send![&*view, displayLayer: &*layer];
                }
                refresh_interval
                    .filter(|interval| !interval.is_zero())
                    .unwrap_or(Duration::from_nanos(16_666_667))
            } else {
                // GPUI reports ordered-out and minimized windows as hidden
                // too. Check them at a lower cadence in case they are shown
                // already covered, leaving GPUI's visibility unchanged.
                Duration::from_millis(250)
            };
            next_frame += interval;
            let now = timer.now();
            if next_frame <= now {
                next_frame = now + interval;
            }
            timer.timer(next_frame - now).await;
        }
    })
}

#[cfg(target_os = "macos")]
fn occluded_drawable(window: &Window) -> Option<(Retained<NSView>, Retained<CAMetalLayer>)> {
    use objc2::sel;
    use objc2_foundation::NSObjectProtocol;

    let view = native_view(window)?;
    let native = view.window()?;
    if native
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible)
        || !native.isVisible()
        || native.isMiniaturized()
        || !native.isOnActiveSpace()
        || !view.respondsToSelector(sel!(displayLayer:))
    {
        return None;
    }
    let layer = metal_layer(&view)?;
    Some((view, layer))
}

/// Other platforms use their native GPUI frame source.
#[cfg(not(target_os = "macos"))]
pub fn start_occlusion_fallback(_handle: WindowHandle<ViewOnlyWindowView>, _cx: &App) {}

/// RAII guard preventing macOS App Nap throttling while the ViewOnly
/// OBS capture window is open or live playback/recording is active (`docs/architecture.md` §7.3).
///
/// Holds an `NSProcessInfo` activity token created with
/// `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical`
/// and automatically ends the activity when dropped.
#[cfg(target_os = "macos")]
pub struct AppNapGuard {
    token:
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
}

#[cfg(target_os = "macos")]
impl AppNapGuard {
    /// Begins a latency-critical macOS process activity preventing App Nap throttling.
    #[must_use]
    pub fn acquire(reason: &str) -> Self {
        use objc2_foundation::NSActivityOptions as Options;
        Self::begin(
            Options::UserInitiatedAllowingIdleSystemSleep | Options::LatencyCritical,
            reason,
        )
    }

    /// Also keeps an unattended Mac from falling asleep. The display may.
    #[must_use]
    pub fn keep_awake(reason: &str) -> Self {
        Self::begin(objc2_foundation::NSActivityOptions::UserInitiated, reason)
    }

    fn begin(options: objc2_foundation::NSActivityOptions, reason: &str) -> Self {
        use objc2_foundation::{NSProcessInfo, NSString};

        let process_info = NSProcessInfo::processInfo();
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

    /// No-op on non-macOS platforms.
    #[must_use]
    pub const fn keep_awake(_reason: &str) -> Self {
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

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_position_is_relative_to_a_secondary_display() {
        use objc2_foundation::NSSize;

        let screen = NSRect::new(NSPoint::new(-2560.0, 400.0), NSSize::new(2560.0, 1440.0));
        let position = point(px(120.5), px(80.0));
        let native = screen_to_native_position(screen, position);

        assert_eq!(native, NSPoint::new(-2439.5, 1760.0));
        assert_eq!(native_to_screen_position(screen, native), position);
    }
}

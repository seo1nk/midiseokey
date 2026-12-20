//! A standalone AppKit window, independent of GPUI's keyboard dispatch.

use crate::PluginError;
use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
use objc2_app_kit::{NSBackingStoreType, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::ffi::c_void;
use vst3::{ComPtr, Steinberg::IPlugView};

pub(super) struct EditorWindow {
    window: Retained<NSWindow>,
    content: Retained<NSView>,
}

impl EditorWindow {
    pub(super) fn new(
        title: &str,
        width: i32,
        height: i32,
        _view: &ComPtr<IPlugView>,
    ) -> Result<Self, PluginError> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| PluginError::Vst3Host("open the editor on the main thread".into()))?;
        let size = NSSize::new(f64::from(width), f64::from(height));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        // SAFETY: AppKit owns no extra release on close. The host retains both
        // window and content view until IPlugView::removed has completed.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0., 0.), size),
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(title));
        let content = window
            .contentView()
            .ok_or_else(|| PluginError::Vst3Host("missing editor content view".into()))?;
        window.center();
        Ok(Self { window, content })
    }

    pub(super) fn parent(&self) -> *mut c_void {
        Retained::as_ptr(&self.content).cast_mut().cast()
    }

    pub(super) fn resize(&self, width: i32, height: i32) -> bool {
        // VST3 NSView sizes use logical points, including on Retina displays.
        self.window
            .setContentSize(NSSize::new(f64::from(width), f64::from(height)));
        true
    }

    pub(super) fn show(&self) {
        self.window.makeKeyAndOrderFront(None);
    }

    pub(super) fn hide(&self) {
        self.window.orderOut(None);
    }

    pub(super) fn is_visible(&self) -> bool {
        self.window.isVisible() || self.window.isMiniaturized()
    }

    pub(super) fn focused(&self) -> bool {
        self.window.isKeyWindow()
    }
}

impl Drop for EditorWindow {
    fn drop(&mut self) {
        self.window.close();
    }
}

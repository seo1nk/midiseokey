//! Window for an AudioUnit's Cocoa view, or for the system's parameter list if
//! it has none.
#![allow(unsafe_code)] // AppKit and AudioToolbox calls are isolated in this adapter.

use crate::PluginError;
use crate::au_macos::{AudioUnit, cocoa_view_class};
use crate::vst3_editor::macos::EditorWindow;
use objc2::ffi::objc_msgSend;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{AnyThread as _, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{NSBundle, NSPoint, NSSize, NSString, NSURL};
use std::ffi::c_void;

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

fn error(reason: &str) -> PluginError {
    PluginError::AudioUnitEditor(reason.into())
}

/// The unit's own view.
///
/// # Safety
///
/// `unit` must be live. Call this on the main thread.
unsafe fn cocoa_view(unit: AudioUnit) -> Option<Retained<NSView>> {
    // SAFETY: The caller keeps the unit alive.
    let (bundle, class) = unsafe { cocoa_view_class(unit) }?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(bundle.to_str()?));
    let bundle = NSBundle::initWithURL(NSBundle::alloc(), &url)?;
    // The class must stay loaded for as long as any view of it may live.
    let class = bundle.classNamed(&NSString::from_str(&class))?;
    std::mem::forget(bundle);
    // SAFETY: The class implements AUCocoaUIBase, whose factory method takes an
    // AudioUnit and a preferred size and returns an autoreleased NSView. Calling
    // through objc_msgSend avoids declaring the opaque AudioUnit pointee, which
    // plug-ins encode differently.
    unsafe {
        let factory: Retained<AnyObject> = objc2::msg_send![class, new];
        let make: unsafe extern "C-unwind" fn(
            *const AnyObject,
            Sel,
            *mut c_void,
            NSSize,
        ) -> *mut NSView = std::mem::transmute(objc_msgSend as unsafe extern "C-unwind" fn());
        let selector = sel!(uiViewForAudioUnit:withSize:);
        let responds: bool = objc2::msg_send![&*factory, respondsToSelector: selector];
        if !responds {
            return None;
        }
        Retained::retain(make(
            Retained::as_ptr(&factory),
            selector,
            unit,
            NSSize::new(800., 600.),
        ))
    }
}

/// The system's list of sliders for any unit.
///
/// # Safety
///
/// `unit` must be live. Call this on the main thread.
unsafe fn generic_view(unit: AudioUnit) -> Option<Retained<NSView>> {
    let class = AnyClass::get(c"AUGenericView")?;
    // SAFETY: initWithAudioUnit: consumes the allocation and returns an owned view.
    unsafe {
        let allocated: *mut AnyObject = objc2::msg_send![class, alloc];
        let init: unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut c_void) -> *mut NSView =
            std::mem::transmute(objc_msgSend as unsafe extern "C-unwind" fn());
        Retained::from_raw(init(allocated, sel!(initWithAudioUnit:), unit))
    }
}

pub(crate) struct AuEditor {
    window: EditorWindow,
    view: Retained<NSView>,
    size: (i32, i32),
}

fn size(view: &NSView) -> Option<(i32, i32)> {
    let size = view.frame().size;
    let fits = |side: f64| {
        (1. ..=16_384.)
            .contains(&side)
            .then_some(side.ceil() as i32)
    };
    Some((fits(size.width)?, fits(size.height)?))
}

impl AuEditor {
    /// # Safety
    ///
    /// `unit` must outlive the editor. Call this on the main thread.
    pub(crate) unsafe fn open(unit: AudioUnit, title: &str) -> Result<Self, PluginError> {
        if objc2::MainThreadMarker::new().is_none() {
            return Err(error("open it on the main thread"));
        }
        // SAFETY: Forwarded from the caller.
        let view = unsafe { cocoa_view(unit).or_else(|| generic_view(unit)) }
            .ok_or_else(|| error("the plug-in has no window"))?;
        let size = size(&view).unwrap_or((480, 320));
        let window = EditorWindow::open(title, size.0, size.1)?;
        view.setFrameOrigin(NSPoint::new(0., 0.));
        window.add(&view);
        window.show();
        Ok(Self { window, view, size })
    }

    /// Lets the window follow a view that changed its own size. Returns whether
    /// it is still open.
    pub(crate) fn poll(&mut self) -> bool {
        if let Some(size) = size(&self.view)
            && size != self.size
        {
            self.size = size;
            self.window.resize(size.0, size.1);
            self.view.setFrameOrigin(NSPoint::new(0., 0.));
        }
        self.window.is_visible()
    }
}

impl Drop for AuEditor {
    fn drop(&mut self) {
        // The view must let go of the unit before the unit is disposed of.
        self.window.hide();
        self.view.removeFromSuperview();
    }
}

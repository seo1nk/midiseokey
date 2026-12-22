//! Main-thread VST3 view attachment, frame callbacks, focus and teardown.
#![allow(unsafe_code)] // Native window and VST3 COM boundary.

use crate::PluginError;
use std::cell::Cell;
use std::ptr;
use std::rc::{Rc, Weak};
use std::thread::{self, ThreadId};
use vst3::{Class, ComPtr, ComRef, ComWrapper, Steinberg::Vst::*, Steinberg::*};

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "macos")]
use macos::EditorWindow;
#[cfg(target_os = "macos")]
const PLATFORM: FIDString = kPlatformTypeNSView;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::EditorWindow;
#[cfg(windows)]
const PLATFORM: FIDString = kPlatformTypeHWND;

fn dimensions(rect: &ViewRect) -> Option<(i32, i32)> {
    let width = rect.right.checked_sub(rect.left)?;
    let height = rect.bottom.checked_sub(rect.top)?;
    ((1..=16_384).contains(&width) && (1..=16_384).contains(&height)).then_some((width, height))
}

// A plug-in may retain its frame. Neither it nor a late resize callback can
// keep the native parent alive after the host detaches the editor.
struct Frame {
    owner: ThreadId,
    window: Weak<EditorWindow>,
    view: *mut IPlugView,
    resizing: Cell<bool>,
    detached: Cell<bool>,
}

impl Class for Frame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for Frame {
    unsafe fn resizeView(&self, view: *mut IPlugView, requested: *mut ViewRect) -> tresult {
        if thread::current().id() != self.owner || view != self.view || requested.is_null() {
            return kInvalidArgument;
        }
        if self.detached.get() || self.resizing.get() {
            return kResultFalse;
        }
        let Some(window) = self.window.upgrade() else {
            return kResultFalse;
        };
        // SAFETY: The SDK supplies a valid rectangle for the duration of this call,
        // and we only call the live attached view identified above.
        let Some((width, height)) = dimensions(unsafe { &*requested }) else {
            return kInvalidArgument;
        };
        let Some(view) = (unsafe { ComRef::from_raw(view) }) else {
            return kInvalidArgument;
        };
        self.resizing.set(true);
        let result = if window.resize(width, height) {
            let mut rect = ViewRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            // SAFETY: Synchronous call on the UI thread with an owned local rect.
            unsafe { view.onSize(&mut rect) }
        } else {
            kResultFalse
        };
        self.resizing.set(false);
        result
    }
}

pub(crate) struct NativeEditor {
    view: ComPtr<IPlugView>,
    frame: ComWrapper<Frame>,
    window: Rc<EditorWindow>,
    attached: bool,
    focused: bool,
}

impl NativeEditor {
    pub(crate) fn open(
        controller: &ComPtr<IEditController>,
        title: &str,
    ) -> Result<Self, PluginError> {
        // SAFETY: The UI-thread instance owns the initialized controller and module.
        // createView returns an owned interface reference. All frame and parent
        // references remain valid until removed and setFrame(null) in Drop.
        unsafe {
            let view = ComPtr::from_raw(controller.createView(ViewType::kEditor))
                .ok_or_else(|| PluginError::Vst3Host("plug-in has no native editor".into()))?;
            if view.isPlatformTypeSupported(PLATFORM) != kResultOk {
                return Err(PluginError::Vst3Host(
                    "unsupported native editor platform".into(),
                ));
            }
            let mut rect = ViewRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let (width, height) = if view.getSize(&mut rect) == kResultOk {
                dimensions(&rect)
                    .ok_or_else(|| PluginError::Vst3Host("invalid editor size".into()))?
            } else {
                // Some editors only know their size after attached().
                (800, 600)
            };
            let window = Rc::new(EditorWindow::new(title, width, height, &view)?);
            let frame = ComWrapper::new(Frame {
                owner: thread::current().id(),
                window: Rc::downgrade(&window),
                view: view.as_ptr(),
                resizing: Cell::new(false),
                detached: Cell::new(false),
            });
            let mut editor = Self {
                view,
                frame,
                window,
                attached: false,
                focused: false,
            };
            let frame = editor
                .frame
                .as_com_ref::<IPlugFrame>()
                .ok_or_else(|| PluginError::Vst3Host("could not create plug-in frame".into()))?;
            editor.view.setFrame(frame.as_ptr());
            let attach = || editor.view.attached(editor.window.parent(), PLATFORM);
            #[cfg(windows)]
            let result = editor.window.with_dpi_context(attach);
            #[cfg(target_os = "macos")]
            let result = attach();
            if result != kResultOk {
                return Err(PluginError::Vst3Host(format!(
                    "editor attachment failed ({result})"
                )));
            }
            editor.attached = true;
            if editor.view.getSize(&mut rect) == kResultOk
                && let Some((w, h)) = dimensions(&rect)
            {
                editor.window.resize(w, h);
                editor.view.onSize(&mut rect);
            }
            editor.window.show();
            editor.poll();
            Ok(editor)
        }
    }

    pub(crate) fn poll(&mut self) -> bool {
        let visible = self.window.is_visible();
        let focused = visible && self.window.focused();
        if focused != self.focused {
            self.focused = focused;
            // SAFETY: Called only while attached and on the view's GUI thread.
            unsafe {
                self.view.onFocus(u8::from(focused));
            }
        }
        visible
    }
}

impl Drop for NativeEditor {
    fn drop(&mut self) {
        self.frame.detached.set(true);
        // SAFETY: The host still owns the parent, frame, and all native interfaces.
        unsafe {
            if self.attached {
                if self.focused {
                    self.view.onFocus(0);
                }
                self.window.hide();
                self.view.removed();
            }
            self.view.setFrame(ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plugin_resize_uses_content_extent_and_rejects_invalid_bounds() {
        let mut rect = ViewRect {
            left: 100,
            top: -20,
            right: 900,
            bottom: 580,
        };
        assert_eq!(dimensions(&rect), Some((800, 600)));
        for right in [99, 100, 20_000, i32::MIN] {
            rect.right = right;
            assert_eq!(dimensions(&rect), None);
        }
    }
}

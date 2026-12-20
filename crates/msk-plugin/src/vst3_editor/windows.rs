//! Win32 parent window for a VST3 editor hosted on the UI thread.

use crate::PluginError;
use std::cell::Cell;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use vst3::ComPtr;
use vst3::Steinberg::{IPlugView, IPlugViewContentScaleSupport, IPlugViewContentScaleSupportTrait};
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_UNAWARE,
    DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED, GetDpiForWindow, GetWindowDpiAwarenessContext,
    SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GA_ROOTOWNER,
    GWLP_USERDATA, GetAncestor, GetClientRect, GetForegroundWindow, GetWindowLongPtrW, IDC_ARROW,
    IsWindowVisible, LoadCursorW, RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WM_CLOSE, WM_DPICHANGED, WM_NCCREATE, WM_NCDESTROY, WNDCLASSW, WS_CAPTION, WS_CLIPCHILDREN,
    WS_EX_TOOLWINDOW, WS_SYSMENU,
};

const CLASS: *const u16 = windows_sys::core::w!("midiseokey.vst3.editor");
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_TOOLWINDOW;
const BASE_DPI: u32 = 96;

pub(super) struct EditorWindow {
    state: Box<WindowState>,
}

impl EditorWindow {
    pub(super) fn new(
        title: &str,
        width: i32,
        height: i32,
        view: &ComPtr<IPlugView>,
    ) -> Result<Self, PluginError> {
        let scale = view.cast::<IPlugViewContentScaleSupport>();
        let mut state = Box::new(WindowState {
            hwnd: Cell::new(null_mut()),
            dpi: Cell::new(0),
            scale,
        });
        let module = register_class()?;
        let title: Vec<_> = title.encode_utf16().chain([0]).collect();
        let (preferred, fallback) = if state.scale.is_some() {
            (
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
            )
        } else {
            (
                DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED,
                DPI_AWARENESS_CONTEXT_UNAWARE,
            )
        };

        // SAFETY: Class and title are valid wide strings. The boxed state has a stable address
        // and remains alive until WM_NCDESTROY on this UI thread.
        let hwnd = unsafe {
            let _dpi = DpiContext::enter(preferred).or_else(|| DpiContext::enter(fallback));
            CreateWindowExW(
                EX_STYLE,
                CLASS,
                title.as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                null_mut(),
                null_mut(),
                module,
                (&raw mut *state).cast(),
            )
        };
        if hwnd.is_null() {
            return Err(last_error("CreateWindowExW"));
        }

        let window = Self { state };
        // SAFETY: The parent window and its scale interface are live on their owning thread.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        window.state.report_dpi(dpi);
        if !window.resize(width, height) {
            return Err(last_error("size VST3 editor HWND"));
        }
        Ok(window)
    }

    pub(super) fn with_dpi_context<T>(&self, f: impl FnOnce() -> T) -> T {
        // SAFETY: The parent is live on this thread. Any child windows created
        // by the plug-in during attachment must inherit its DPI awareness.
        let _dpi =
            unsafe { DpiContext::enter(GetWindowDpiAwarenessContext(self.state.hwnd.get())) };
        f()
    }

    pub(super) fn parent(&self) -> *mut c_void {
        self.state.hwnd.get()
    }

    pub(super) fn resize(&self, width: i32, height: i32) -> bool {
        let hwnd = self.state.hwnd.get();
        if hwnd.is_null() {
            return false;
        }

        // SAFETY: The parent is live on this UI thread. Matching its DPI context keeps the
        // requested client size in the same units as a legacy plug-in's HWND.
        unsafe {
            let _dpi = DpiContext::enter(GetWindowDpiAwarenessContext(hwnd));
            let Some((outer_width, outer_height)) =
                outer_size(width, height, GetDpiForWindow(hwnd))
            else {
                return false;
            };
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                outer_width,
                outer_height,
                SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
            ) != 0
        }
    }

    pub(super) fn show(&self) {
        let hwnd = self.state.hwnd.get();
        if !hwnd.is_null() {
            // SAFETY: The parent is live and belongs to the calling UI thread.
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
            }
        }
    }

    pub(super) fn hide(&self) {
        let hwnd = self.state.hwnd.get();
        if !hwnd.is_null() {
            // SAFETY: The parent is live and belongs to the calling UI thread.
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    }

    pub(super) fn is_visible(&self) -> bool {
        let hwnd = self.state.hwnd.get();
        // SAFETY: The stored HWND is cleared when the window is destroyed.
        !hwnd.is_null() && unsafe { IsWindowVisible(hwnd) != 0 }
    }

    pub(super) fn focused(&self) -> bool {
        if !self.is_visible() {
            return false;
        }
        let hwnd = self.state.hwnd.get();
        // SAFETY: Both APIs query the window hierarchy without retaining the handles. The root
        // owner also covers popups opened by the plug-in, such as a preset browser.
        unsafe {
            let foreground = GetForegroundWindow();
            !foreground.is_null()
                && (foreground == hwnd || GetAncestor(foreground, GA_ROOTOWNER) == hwnd)
        }
    }
}

impl Drop for EditorWindow {
    fn drop(&mut self) {
        let hwnd = self.state.hwnd.get();
        if !hwnd.is_null() {
            // SAFETY: The owner detached the view. DestroyWindow synchronously clears the window
            // data in WM_NCDESTROY before the boxed state is released on this thread.
            unsafe { DestroyWindow(hwnd) };
        }
    }
}

struct WindowState {
    hwnd: Cell<HWND>,
    dpi: Cell<u32>,
    scale: Option<ComPtr<IPlugViewContentScaleSupport>>,
}

impl WindowState {
    fn report_dpi(&self, dpi: u32) {
        if dpi != 0
            && self.dpi.replace(dpi) != dpi
            && let Some(scale) = &self.scale
        {
            // SAFETY: The state owns the optional interface and Win32 delivers these calls on
            // the UI thread. The plug-in may synchronously request a client resize.
            unsafe { scale.setContentScaleFactor(dpi as f32 / BASE_DPI as f32) };
        }
    }
}

struct DpiContext(DPI_AWARENESS_CONTEXT);

impl DpiContext {
    fn enter(context: DPI_AWARENESS_CONTEXT) -> Option<Self> {
        // SAFETY: Win32 returns the prior UI-thread DPI context, or null upon failure.
        let previous = unsafe { SetThreadDpiAwarenessContext(context) };
        (!previous.is_null()).then(|| Self(previous))
    }
}

impl Drop for DpiContext {
    fn drop(&mut self) {
        // SAFETY: The handle was returned by SetThreadDpiAwarenessContext on this thread.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn register_class() -> Result<HINSTANCE, PluginError> {
    // SAFETY: A null module name selects the executable. The registered class uses a static
    // name and a window procedure with the Win32 ABI.
    unsafe {
        let module = GetModuleHandleW(null());
        if module.is_null() {
            return Err(last_error("GetModuleHandleW"));
        }
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&window_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(last_error("RegisterClassW"));
        }
        Ok(module)
    }
}

fn outer_size(width: i32, height: i32, dpi: u32) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 || dpi == 0 {
        return None;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: rect is a valid in/out buffer and the style matches the parent window.
    if unsafe { AdjustWindowRectExForDpi(&mut rect, STYLE, 0, EX_STYLE, dpi) } == 0 {
        return None;
    }
    Some((
        rect.right.checked_sub(rect.left)?,
        rect.bottom.checked_sub(rect.top)?,
    ))
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Win32 supplies CREATESTRUCTW for WM_NCCREATE and the suggested RECT for
    // WM_DPICHANGED. The owning window keeps the boxed state live until WM_NCDESTROY.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            let state = &*create.lpCreateParams.cast::<WindowState>();
            state.hwnd.set(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let state = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowState).as_ref();
        match message {
            WM_CLOSE => {
                // The shared editor lifecycle observes the hidden HWND and detaches the view.
                ShowWindow(hwnd, SW_HIDE);
                return 0;
            }
            WM_DPICHANGED => {
                if let Some(state) = state {
                    let dpi = (wparam & 0xffff) as u32;
                    let suggested = &*(lparam as *const RECT);
                    let mut client = RECT::default();
                    let size = if GetClientRect(hwnd, &mut client) != 0 {
                        outer_size(client.right, client.bottom, dpi)
                    } else {
                        None
                    };
                    let (width, height, flags) = match size {
                        Some((w, h)) => (w, h, 0),
                        None => (0, 0, SWP_NOSIZE),
                    };
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        suggested.left,
                        suggested.top,
                        width,
                        height,
                        flags | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                    // Use the plug-in's resizeView callback for any change to its client size.
                    state.report_dpi(dpi);
                    return 0;
                }
            }
            WM_NCDESTROY => {
                if let Some(state) = state {
                    state.hwnd.set(null_mut());
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn last_error(operation: &str) -> PluginError {
    PluginError::Vst3Host(format!("{operation}: {}", io::Error::last_os_error()))
}

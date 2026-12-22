//! Zero-UI OBS capture window (`ViewOnlyWindowView`).
//!
//! The only rendered child is the capture projection. Transport controls,
//! hover borders and menus remain in the control window.

use crate::controller::{AppController, DisplayTarget, ViewOnlyPreset};
use crate::visualizer::display_element;
use gpui::{
    Context, Entity, FocusHandle, IntoElement, Render, Subscription, Window, div, prelude::*,
};

/// Pure OBS capture-only window root view containing zero UI controls.
pub struct ViewOnlyWindowView {
    controller: Entity<AppController>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    size_request: Option<(ViewOnlyPreset, f32)>,
}

impl ViewOnlyWindowView {
    /// Creates a new [`ViewOnlyWindowView`] observing `controller` and wires close notification.
    pub fn new(
        controller: Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let sub = cx.observe(&controller, |_, _, cx| cx.notify());
        let bounds = cx.observe_window_bounds(window, Self::update_geometry);
        let display = cx.observe_window_display(window, Self::update_geometry);
        let controller_on_close = controller.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            controller_on_close.update(cx, |ctrl, cx| ctrl.clear_view_only_window_ref(cx));
            true
        });
        Self {
            controller,
            focus_handle,
            _subscriptions: vec![sub, bounds, display],
            size_request: None,
        }
    }

    fn update_geometry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preset = self.controller.read(cx).view_only_preset();
        self.apply_size(preset, window, cx);
        self.controller
            .update(cx, |ctrl, cx| ctrl.observe_capture(window, cx));
    }

    pub(crate) fn apply_size(
        &mut self,
        preset: ViewOnlyPreset,
        window: &mut Window,
        cx: &gpui::App,
    ) {
        let scale = window.scale_factor();
        // AppKit can round the content rect. Avoid a resize notification loop
        // and show the measured size in Control if the OS clips the request.
        if self.size_request != Some((preset, scale)) {
            self.size_request = Some((preset, scale));
            let target = preset.logical_size(scale);
            if window.viewport_size() != target {
                crate::macos_window::resize_capture(window, target, cx);
            }
        }
    }
}

impl Render for ViewOnlyWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|view, event, window, cx| {
                if window.is_window_active() && crate::control_view::is_save_recent(event, cx) {
                    view.controller.update(cx, AppController::save_recent);
                }
            }))
            .size_full()
            .child(display_element(
                self.controller.clone(),
                DisplayTarget::ViewOnly,
                false,
            ))
    }
}

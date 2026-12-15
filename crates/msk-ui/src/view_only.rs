//! Zero-UI OBS capture window (`ViewOnlyWindowView`).
//!
//! By construction (`docs/architecture.md` §7.1), this view holds ONLY a reference to
//! [`AppController`] and renders EXCLUSIVELY [`piano_visualizer_element`] — guaranteeing
//! zero buttons, seek bars, hover borders, or menus can ever appear in an OBS capture.

use crate::controller::AppController;
use crate::visualizer::piano_visualizer_element;
use gpui::{Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*};

/// Pure OBS capture-only window root view containing zero UI controls.
pub struct ViewOnlyWindowView {
    controller: Entity<AppController>,
    _subscriptions: Vec<Subscription>,
}

impl ViewOnlyWindowView {
    /// Creates a new [`ViewOnlyWindowView`] observing `controller` and wires close notification.
    pub fn new(
        controller: Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&controller, |_, _, cx| cx.notify());
        let controller_on_close = controller.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            controller_on_close.update(cx, |ctrl, cx| ctrl.clear_view_only_window_ref(cx));
            true
        });
        Self {
            controller,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for ViewOnlyWindowView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(piano_visualizer_element(self.controller.clone()))
    }
}

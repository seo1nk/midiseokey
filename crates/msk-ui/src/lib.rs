//! `gpui` 0.3 user interface, high-FPS GPU visualizer, and zero-UI OBS ViewOnly window for `midiseokey`.
//!
//! Provides:
//! - [`AppController`]: central `gpui` entity wiring `msk-audio`, `msk-midi`, `msk-plugin`, and `msk-scene`
//! - [`piano_visualizer_element`]: batched `canvas` / `paint_quad` / `paint_drop_shadows` /
//!   `paint_inset_shadows` renderer with 0% GPU idle scheduling
//! - [`ControlWindowView`]: sleek studio dark control window with minimap seekbar, FX rack, PDC warning,
//!   velocity curves, themes, and OBS presets
//! - [`ViewOnlyWindowView`]: separated zero-UI transparent OBS capture window with macOS
//!   `NSWindow.setHasShadow(false)` and `NSProcessInfo` App Nap guards
//! - [`Video`] and `VideoRenderer`: the same scene drawn at fixed times and sizes without a window
//! - [`launch_gui_app`]: top-level GUI startup entry point

mod audio_preferences;
mod capture;
pub mod control_view;
pub mod controller;
mod display_preferences;
pub mod error;
mod export_preferences;
mod export_remains;
mod input_preferences;
mod recording_preferences;
pub mod macos_window;
#[cfg(target_os = "macos")]
mod movie;
mod offscreen;
mod sound_file;
pub mod view_only;
pub mod visualizer;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod vst3_catalog;

pub use control_view::ControlWindowView;
pub use controller::{
    AppController, CrashRecoveryInfo, DEFAULT_KEYBOARD_HEIGHT_RATIO, InstrumentSelection,
    MANUAL_AV_OFFSET_MAX_MS, MANUAL_AV_OFFSET_MIN_MS, MINIMAP_BUCKET_COUNT,
    OBS_VISUAL_OFFSET_MAX_MS, OBS_VISUAL_OFFSET_MIN_MS, PLAYBACK_SPEED_PRESETS,
    VIDEO_FPS, Video, ViewOnlyPreset, clamp_manual_av_offset_ms, clamp_obs_visual_offset_ms, format_offset_ms,
    format_time_us, init_controller, pc_key_to_midi_pitch, recordings_dir, step_manual_av_offset_ms,
    step_obs_visual_offset_ms,
};
pub use error::UiError;
pub use macos_window::{AppNapGuard, configure_transparent_obs_window};
#[cfg(target_os = "macos")]
pub use offscreen::VideoRenderer;
pub use offscreen::{Picture, VideoSize};
pub use view_only::ViewOnlyWindowView;
pub use visualizer::{paint_visualizer_scene, piano_visualizer_element};

use gpui::{
    App, AppContext as _, Bounds, QuitMode, SharedString, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};
use gpui_platform::application;
use std::path::PathBuf;

/// Launches the `gpui` 0.3 desktop application, optionally loading `initial_midi_path` on startup.
pub fn launch_gui_app(initial_midi_path: Option<PathBuf>) {
    application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let controller = match init_controller(initial_midi_path, cx) {
                Ok(ctrl) => ctrl,
                Err(err) => {
                    eprintln!("midiseokey failed to initialize controller: {err}");
                    cx.quit();
                    return;
                }
            };

            let bounds = Bounds::centered(None, size(px(1360.0), px(840.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("midiseokey — Studio Piano Visualizer")),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                focus: true,
                show: true,
                is_movable: true,
                is_resizable: true,
                is_minimizable: true,
                window_min_size: Some(size(px(960.0), px(580.0))),
                window_background: WindowBackgroundAppearance::Opaque,
                // The player watches this window while OBS or another app is in
                // front. GPUI would drop it to 30 pictures per second.
                inactive_frame_interval: None,
                low_power_frame_interval: None,
                ..Default::default()
            };

            let opening = cx.open_window(options, move |window, cx| {
                cx.new(|cx| ControlWindowView::new(controller.clone(), window, cx))
            });
            cx.spawn(async move |_cx| {
                if let Err(err) = opening.await {
                    eprintln!("midiseokey failed to open main window: {err}");
                }
            })
            .detach();

            cx.activate(true);
        });
}

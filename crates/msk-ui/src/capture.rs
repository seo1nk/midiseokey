//! Persistent ViewOnly geometry. Sizes are physical pixels, origins are logical
//! coordinates relative to the display on macOS, as expected by GPUI.

use crate::controller::{ViewOnlyPreset, clamp_obs_visual_offset_ms};
use crate::macos_window::{obs_drawable_size, obs_window_position};
use async_channel::Sender;
use gpui::{App, AppContext as _, Pixels, Size, Window, px, size};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CaptureSettings {
    pub preset: ViewOnlyPreset,
    pub origin: [f32; 2],
    pub display: Option<String>,
    #[serde(default)]
    pub locked: bool,
    /// Picture delay behind the captured sound. Depends on the OBS setup.
    #[serde(default)]
    pub offset_ms: f32,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            preset: ViewOnlyPreset::default(),
            origin: [120.0, 120.0],
            display: None,
            locked: false,
            offset_ms: 0.,
        }
    }
}

impl CaptureSettings {
    fn read(path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let mut settings: Self = serde_json::from_slice(&bytes)?;
        settings.offset_ms = clamp_obs_visual_offset_ms(settings.offset_ms);
        if !settings.preset.valid() || !settings.origin.iter().all(|v| v.is_finite()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(settings)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut file, self)?;
        file.persist(path)?;
        Ok(())
    }

    pub fn record_position(&mut self, window: &Window, cx: &App) -> bool {
        let Some(origin) = obs_window_position(window) else {
            return false;
        };
        let origin = [origin.x.as_f32(), origin.y.as_f32()];
        let display = window
            .display(cx)
            .and_then(|d| d.uuid().ok())
            .map(|id| id.to_string());
        let changed = self.origin != origin || self.display != display;
        self.origin = origin;
        self.display = display;
        changed
    }

    // Only the most recent position matters during a drag. Serialize writes
    // on one worker, then flush the last update before the app exits.
    pub fn load(cx: &App) -> (Self, Option<Sender<Self>>) {
        let Some(path) = dirs::config_dir().map(|dir| dir.join("midiseokey/view-only.json")) else {
            return (Self::default(), None);
        };
        let settings = Self::read(&path).unwrap_or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot restore ViewOnly settings: {err}");
            }
            Self::default()
        });
        let (tx, rx) = async_channel::bounded::<Self>(1);
        let executor = cx.background_executor().clone();
        let writer = cx.background_spawn(async move {
            while let Ok(mut latest) = rx.recv().await {
                executor.timer(Duration::from_millis(100)).await;
                if let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                if let Err(err) = latest.save(&path) {
                    eprintln!("Cannot save ViewOnly settings: {err}");
                }
            }
        });
        let close = tx.clone();
        let mut writer = Some(writer);
        cx.on_app_quit(move |_| {
            close.close();
            let task = writer.take();
            async move {
                if let Some(task) = task {
                    task.await;
                }
            }
        })
        .detach();
        (settings, Some(tx))
    }
}

impl ViewOnlyPreset {
    pub(crate) fn valid(self) -> bool {
        let (w, h) = self.dimensions_px();
        (1.0..=16384.0).contains(&w) && (1.0..=16384.0).contains(&h)
    }

    pub(crate) fn logical_size(self, scale: f32) -> Size<Pixels> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let (w, h) = self.dimensions_px();
        size(px(w / scale), px(h / scale))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureSize {
    content: [u32; 2],
    drawable: Option<[u32; 2]>,
    outer: [u32; 2],
}

impl CaptureSize {
    pub fn measure(window: &Window) -> Self {
        let size = window.viewport_size();
        let scale = window.scale_factor();
        Self {
            content: [size.width, size.height].map(|v| (v.as_f32() * scale).round() as u32),
            drawable: obs_drawable_size(window),
            outer: [window.bounds().size.width, window.bounds().size.height]
                .map(|v| (v.as_f32() * scale).round() as u32),
        }
    }

    pub fn label(self, target: ViewOnlyPreset) -> String {
        let [w, h] = self.content;
        let (tw, th) = target.dimensions_px();
        let mut label = format!("{w}×{h} px");
        if (w, h) != (tw as u32, th as u32) {
            label.push_str(&format!(" (target {})", target.label()));
        }
        match self.drawable {
            Some([dw, dh]) if [dw, dh] != self.content => {
                label.push_str(&format!(" / Metal {dw}×{dh}"))
            }
            Some(_) => label.push_str(" · Metal"),
            None => label.push_str(" · content only"),
        }
        if self.outer != self.content {
            let [ow, oh] = self.outer;
            label.push_str(&format!(" · window {ow}×{oh}"));
        }
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_size_survives_scale_changes_and_non_integral_dimensions() {
        let preset = ViewOnlyPreset::Fhd1080;
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let logical = preset.logical_size(scale);
            assert_eq!(logical.width.as_f32() * scale, 1920.0);
            assert_eq!(logical.height.as_f32() * scale, 1080.0);
        }
        let custom = ViewOnlyPreset::Custom(1025, 511);
        assert_eq!(custom.logical_size(2.0), size(px(512.5), px(255.5)));
    }

    #[test]
    fn capture_size_reports_content_and_drawable_mismatches() {
        let actual = CaptureSize {
            content: [1280, 720],
            drawable: Some([2560, 1440]),
            outer: [1280, 720],
        };
        let label = actual.label(ViewOnlyPreset::Fhd1080);
        assert!(label.contains("target 1920×1080"));
        assert!(label.contains("Metal 2560×1440"));
    }

    #[test]
    fn odd_retina_dimensions_distinguish_metal_from_whole_window_capture() {
        let actual = CaptureSize {
            content: [1025, 511],
            drawable: Some([1025, 511]),
            outer: [1026, 512],
        };
        let label = actual.label(ViewOnlyPreset::Custom(1025, 511));
        assert!(label.contains("1025×511 px"));
        assert!(label.contains("window 1026×512"));
    }

    #[test]
    fn geometry_round_trips_and_rejects_bad_dimensions() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let mut settings = CaptureSettings {
            preset: ViewOnlyPreset::Custom(1350, 480),
            origin: [-33.5, 10.0],
            display: Some("external".into()),
            locked: true,
            offset_ms: 85.,
        };
        settings.save(&path)?;
        assert_eq!(CaptureSettings::read(&path)?, settings);
        settings.offset_ms = 9_000.;
        settings.save(&path)?;
        assert_eq!(CaptureSettings::read(&path)?.offset_ms, 300.);
        // Files from before the offset was saved.
        std::fs::write(
            &path,
            r#"{"preset":"Hd720","origin":[1.0,2.0],"display":null}"#,
        )?;
        assert_eq!(CaptureSettings::read(&path)?.offset_ms, 0.);
        settings.preset = ViewOnlyPreset::Custom(0, 123);
        settings.save(&path)?;
        assert!(CaptureSettings::read(&path).is_err());
        Ok(())
    }
}

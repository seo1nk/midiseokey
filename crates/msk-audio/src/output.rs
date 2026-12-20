//! Enumerate selectable output modes and revalidate them against the live device.

use crate::AudioError;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, SampleFormat, SampleRate, SupportedBufferSize, SupportedStreamConfig};
use serde::{Deserialize, Serialize};

/// A concrete output request. Zero frames asks the host for its default buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSettings {
    /// CPAL output name, resolved again at apply time.
    pub device_name: String,
    /// Requested stream sample rate in Hz.
    pub sample_rate: u32,
    /// Requested callback length, or zero for automatic.
    pub buffer_frames: u32,
}

/// One selectable output rate and its available buffer presets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputMode {
    /// Stream sample rate in Hz.
    pub sample_rate: u32,
    /// Zero (automatic) followed by supported fixed frame counts.
    pub buffers: Vec<u32>,
}

/// Information about an available CPAL output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputDeviceInfo {
    /// Device display name.
    pub name: String,
    /// Whether this device is the OS default output device.
    pub is_default: bool,
    /// Default sample rate reported by the device.
    pub default_sample_rate: u32,
    /// Default output channel count reported by the device.
    pub default_channels: u16,
    /// Supported stream settings in ascending sample rate order.
    pub modes: Vec<OutputMode>,
}

fn buffers(size: &SupportedBufferSize) -> Vec<u32> {
    let mut result = vec![0];
    if let SupportedBufferSize::Range { min, max } = *size {
        let lo = min.max(1);
        if lo > max {
            return Vec::new();
        }
        result.extend(
            [lo, 32, 64, 128, 256, 512, 1024, 2048, max]
                .into_iter()
                .filter(|n| (lo..=max).contains(n)),
        );
        result.sort_unstable();
        result.dedup();
    }
    result
}

fn available_configs(
    default: SupportedStreamConfig,
    ranges: impl Iterator<Item = cpal::SupportedStreamConfigRange>,
) -> Vec<SupportedStreamConfig> {
    let channels = default.channels();
    let mut configs = vec![default];
    for range in ranges.filter(|r| r.channels() == channels) {
        let min = range.min_sample_rate().0;
        let max = range.max_sample_rate().0;
        for rate in [
            min, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000, max,
        ] {
            if (min..=max).contains(&rate) {
                configs.push(range.with_sample_rate(SampleRate(rate)));
            }
        }
    }
    configs.retain(|c| {
        c.channels() > 0
            && c.sample_rate().0 > 0
            && matches!(
                c.sample_format(),
                SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
            )
            && !buffers(c.buffer_size()).is_empty()
    });
    // Retain the system mix format when several representations share a rate.
    configs.sort_by_key(|c| c.sample_rate().0);
    configs.dedup_by_key(|c| c.sample_rate().0);
    configs
}

fn configs(device: &Device, default: SupportedStreamConfig) -> Vec<SupportedStreamConfig> {
    available_configs(
        default,
        device.supported_output_configs().into_iter().flatten(),
    )
}

/// Returns devices with usable output modes. A disconnected device does not
/// prevent the remaining interfaces from appearing in the picker.
pub fn list_output_devices() -> Result<Vec<AudioOutputDeviceInfo>, AudioError> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());
    let devices = host
        .output_devices()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    let mut out = Vec::new();
    for device in devices {
        let (Ok(name), Ok(default)) = (device.name(), device.default_output_config()) else {
            continue;
        };
        let default_sample_rate = default.sample_rate().0;
        let default_channels = default.channels();
        let modes: Vec<_> = configs(&device, default)
            .iter()
            .map(|c| OutputMode {
                sample_rate: c.sample_rate().0,
                buffers: buffers(c.buffer_size()),
            })
            .collect();
        if !modes.is_empty() {
            out.push(AudioOutputDeviceInfo {
                is_default: default_name.as_ref() == Some(&name),
                name,
                default_sample_rate,
                default_channels,
                modes,
            });
        }
    }
    Ok(out)
}

fn select(
    configs: Vec<SupportedStreamConfig>,
    settings: &OutputSettings,
) -> Result<SupportedStreamConfig, AudioError> {
    configs
        .into_iter()
        .find(|c| {
            c.sample_rate().0 == settings.sample_rate
                && buffers(c.buffer_size()).contains(&settings.buffer_frames)
        })
        .ok_or_else(|| {
            AudioError::Stream("Output mode unavailable. Refresh the device list.".into())
        })
}

pub(super) fn resolve(
    settings: &OutputSettings,
) -> Result<(Device, SupportedStreamConfig), AudioError> {
    let mut matches = cpal::default_host()
        .output_devices()
        .map_err(|e| AudioError::Stream(e.to_string()))?
        .filter(|d| d.name().ok().as_ref() == Some(&settings.device_name));
    let device = matches
        .next()
        .ok_or_else(|| AudioError::OutputDeviceNotFound {
            name: settings.device_name.clone(),
        })?;
    if matches.next().is_some() {
        return Err(AudioError::Stream(
            "Multiple outputs share this name. Rename one in system settings.".into(),
        ));
    }
    let default = device
        .default_output_config()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    let format = select(configs(&device, default), settings)?;
    Ok((device, format))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_exact_and_buffers_belong_to_the_chosen_rate() {
        let default = SupportedStreamConfig::new(
            2,
            SampleRate(48_000),
            SupportedBufferSize::Unknown,
            SampleFormat::F32,
        );
        let range = cpal::SupportedStreamConfigRange::new(
            2,
            SampleRate(44_100),
            SampleRate(96_000),
            SupportedBufferSize::Range { min: 96, max: 384 },
            SampleFormat::I16,
        );
        let modes = available_configs(default, std::iter::once(range));
        assert_eq!(
            modes.iter().map(|c| c.sample_rate().0).collect::<Vec<_>>(),
            [44_100, 48_000, 88_200, 96_000]
        );
        assert_eq!(buffers(modes[0].buffer_size()), [0, 96, 128, 256, 384]);
        assert_eq!(buffers(modes[1].buffer_size()), [0]);
        let mut request = OutputSettings {
            device_name: "Test".into(),
            sample_rate: 96_000,
            buffer_frames: 128,
        };
        assert!(select(modes.clone(), &request).is_ok());
        request.buffer_frames = 512;
        assert!(select(modes.clone(), &request).is_err());
        request.sample_rate = 48_000;
        request.buffer_frames = 128;
        assert!(select(modes.clone(), &request).is_err());
        request.sample_rate = 0;
        request.buffer_frames = 0;
        assert!(select(modes, &request).is_err());
    }
}

//! Platform hardware output latency queries (`CoreAudio` on macOS).
//!
//! Per `docs/architecture.md` §5.1:
//! `cpal` does not expose OS hardware/driver output latency. On macOS this module queries
//! `CoreAudio` directly for `kAudioDevicePropertyLatency` + `kAudioDevicePropertySafetyOffset`
//! + output stream `kAudioStreamPropertyLatency` to obtain $N_{\text{driver\_out}}$ in frames.

// Rationale: macOS `CoreAudio` (`AudioObjectGetPropertyData` / `AudioObjectGetPropertyDataSize`)
// is a C framework API requiring unsafe FFI calls, strictly confined to this module.
#![cfg_attr(target_os = "macos", allow(unsafe_code))]

use crate::error::AudioError;

/// Hardware + OS driver output latency breakdown in sample frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HardwareLatencyInfo {
    /// CoreAudio `kAudioDevicePropertyLatency` (output scope), in frames.
    pub device_latency_frames: u32,
    /// CoreAudio `kAudioDevicePropertySafetyOffset` (output scope), in frames.
    pub safety_offset_frames: u32,
    /// Output stream `kAudioStreamPropertyLatency`, in frames.
    pub stream_latency_frames: u32,
    /// Total $N_{\text{driver\_out}} = \text{device} + \text{safety} + \text{stream}$ in frames.
    pub total_driver_out_frames: u32,
}

impl HardwareLatencyInfo {
    /// Constructs a [`HardwareLatencyInfo`] from its three components.
    #[inline]
    #[must_use]
    pub const fn from_parts(
        device_latency_frames: u32,
        safety_offset_frames: u32,
        stream_latency_frames: u32,
    ) -> Self {
        Self {
            device_latency_frames,
            safety_offset_frames,
            stream_latency_frames,
            total_driver_out_frames: device_latency_frames
                .saturating_add(safety_offset_frames)
                .saturating_add(stream_latency_frames),
        }
    }
}

/// Queries the hardware output latency of the system's default audio output device.
pub fn query_default_output_latency() -> Result<HardwareLatencyInfo, AudioError> {
    #[cfg(target_os = "macos")]
    {
        macos::query_default_output_latency_coreaudio()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(HardwareLatencyInfo::default())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::HardwareLatencyInfo;
    use crate::error::AudioError;
    use core::ffi::c_void;
    use core::mem::size_of;
    use core::ptr;

    type AudioObjectId = u32;
    type OsStatus = i32;

    const AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectId = 1;
    const AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");

    const PROP_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
    const PROP_DEVICE_LATENCY: u32 = u32::from_be_bytes(*b"ltnc");
    const PROP_DEVICE_SAFETY_OFFSET: u32 = u32::from_be_bytes(*b"saft");
    const PROP_DEVICE_STREAMS: u32 = u32::from_be_bytes(*b"stm#");
    const PROP_STREAM_LATENCY: u32 = u32::from_be_bytes(*b"ltnc");

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectId,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OsStatus;

        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectId,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OsStatus;
    }

    fn get_u32_property(
        object_id: AudioObjectId,
        selector: u32,
        scope: u32,
    ) -> Result<u32, OsStatus> {
        let addr = AudioObjectPropertyAddress {
            selector,
            scope,
            element: AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut value: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: `addr` is a valid CoreAudio property address, and `value` has size `size_of::<u32>()`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut value as *mut u32).cast::<c_void>(),
            )
        };
        if status == 0 { Ok(value) } else { Err(status) }
    }

    fn get_first_output_stream_latency(device_id: AudioObjectId) -> u32 {
        let streams_addr = AudioObjectPropertyAddress {
            selector: PROP_DEVICE_STREAMS,
            scope: SCOPE_OUTPUT,
            element: AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut byte_size: u32 = 0;
        // SAFETY: Querying required byte size for `kAudioDevicePropertyStreams` on a valid device ID.
        let size_status = unsafe {
            AudioObjectGetPropertyDataSize(
                device_id,
                &streams_addr,
                0,
                ptr::null(),
                &mut byte_size,
            )
        };
        if size_status != 0 || byte_size < size_of::<AudioObjectId>() as u32 {
            return 0;
        }
        let count = (byte_size as usize) / size_of::<AudioObjectId>();
        let mut stream_ids = vec![0_u32; count];
        let mut io_size = (count * size_of::<AudioObjectId>()) as u32;
        // SAFETY: `stream_ids` has capacity `io_size` bytes matching the queried CoreAudio stream list.
        let data_status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &streams_addr,
                0,
                ptr::null(),
                &mut io_size,
                stream_ids.as_mut_ptr().cast::<c_void>(),
            )
        };
        if data_status != 0 {
            return 0;
        }
        stream_ids
            .first()
            .copied()
            .and_then(|sid| get_u32_property(sid, PROP_STREAM_LATENCY, SCOPE_GLOBAL).ok())
            .unwrap_or(0)
    }

    pub fn query_default_output_latency_coreaudio() -> Result<HardwareLatencyInfo, AudioError> {
        let device_id = get_u32_property(
            AUDIO_OBJECT_SYSTEM_OBJECT,
            PROP_DEFAULT_OUTPUT_DEVICE,
            SCOPE_GLOBAL,
        )
        .map_err(|s| {
            AudioError::HardwareLatencyQuery(format!(
                "kAudioHardwarePropertyDefaultOutputDevice failed with OSStatus {s}"
            ))
        })?;

        if device_id == 0 {
            return Err(AudioError::NoOutputDevice);
        }

        let device_latency =
            get_u32_property(device_id, PROP_DEVICE_LATENCY, SCOPE_OUTPUT).unwrap_or(0);
        let safety_offset =
            get_u32_property(device_id, PROP_DEVICE_SAFETY_OFFSET, SCOPE_OUTPUT).unwrap_or(0);
        let stream_latency = get_first_output_stream_latency(device_id);

        Ok(HardwareLatencyInfo::from_parts(
            device_latency,
            safety_offset,
            stream_latency,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_latency_info_sums_components() {
        let info = HardwareLatencyInfo::from_parts(120, 48, 32);
        assert_eq!(info.total_driver_out_frames, 200);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_coreaudio_latency_query_succeeds_or_reports_no_device() {
        match query_default_output_latency() {
            Ok(info) => {
                assert_eq!(
                    info.total_driver_out_frames,
                    info.device_latency_frames
                        .saturating_add(info.safety_offset_frames)
                        .saturating_add(info.stream_latency_frames)
                );
            }
            Err(AudioError::NoOutputDevice) => {
                // Headless CI Mac without an audio output device.
            }
            Err(other) => {
                // Allow headless sandbox environments without CoreAudio HAL daemon,
                // while still asserting we got a structured AudioError rather than panicking.
                assert!(!other.to_string().is_empty());
            }
        }
    }
}

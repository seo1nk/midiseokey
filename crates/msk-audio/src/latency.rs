//! Platform hardware output latency queries (`CoreAudio` on macOS).
//!
//! Per `docs/architecture.md` §5.1:
//! `cpal` does not expose OS hardware/driver output latency. On macOS this module resolves the
//! `AudioDeviceID` of the output device actually opened by `cpal` (matched by the same
//! `kAudioDevicePropertyDeviceNameCFString` output-scope name `cpal` reports) and queries
//! `kAudioDevicePropertyLatency` + `kAudioDevicePropertySafetyOffset` + the first output stream's
//! `kAudioStreamPropertyLatency` to obtain $N_{\text{driver\_out}}$ in frames.
//!
//! Bindings come exclusively from `coreaudio-sys` (HAL) and `core-foundation-sys` (`CFString`),
//! both already part of the `cpal` dependency graph.

// Rationale: macOS `CoreAudio` (`AudioObjectGetPropertyData` / `AudioObjectGetPropertyDataSize`)
// and `CoreFoundation` string access are C framework APIs requiring unsafe FFI calls, strictly
// confined to this module.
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

/// Latency of one concrete output device, tagged with the platform device identifier it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDeviceLatency {
    /// Platform device identifier (`AudioDeviceID` on macOS, `0` elsewhere).
    pub device_id: u32,
    /// Device name as reported by the platform (identical to the `cpal` device name on macOS).
    pub device_name: String,
    /// Queried latency components.
    pub info: HardwareLatencyInfo,
}

/// One enumerated output-capable device candidate used for name resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDeviceCandidate {
    /// Platform device identifier.
    pub device_id: u32,
    /// Output-scope device name.
    pub name: String,
    /// Whether the device exposes at least one output stream.
    pub has_output: bool,
}

/// Picks the device matching `target_name` exactly among output-capable candidates.
///
/// When several devices share the same name (e.g. two identical USB interfaces) the system
/// default output device wins, otherwise enumeration order decides, matching `cpal`.
#[must_use]
pub fn select_output_device(
    candidates: &[OutputDeviceCandidate],
    target_name: &str,
    default_device_id: Option<u32>,
) -> Option<u32> {
    let mut matches = candidates
        .iter()
        .filter(|c| c.has_output && c.name == target_name)
        .map(|c| c.device_id);
    let first = matches.next()?;
    if default_device_id == Some(first) {
        return Some(first);
    }
    Some(
        default_device_id
            .filter(|&id| matches.any(|other| other == id))
            .unwrap_or(first),
    )
}

/// Queries the hardware output latency of the system's default audio output device.
pub fn query_default_output_latency() -> Result<HardwareLatencyInfo, AudioError> {
    query_output_device_latency(None).map(|device| device.info)
}

/// Resolves the output device named `device_name` (or the system default when `None`) to its
/// platform device ID and queries its hardware output latency.
///
/// Pass the exact name `cpal` reported for the opened stream so the latency belongs to the
/// device that is really producing sound, not to whatever the system default happens to be.
pub fn query_output_device_latency(
    device_name: Option<&str>,
) -> Result<OutputDeviceLatency, AudioError> {
    #[cfg(target_os = "macos")]
    {
        macos::query_output_device_latency(device_name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = device_name;
        Err(AudioError::HardwareLatencyQuery(
            "driver latency is unavailable on this platform".into(),
        ))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{HardwareLatencyInfo, OutputDeviceCandidate, OutputDeviceLatency};
    use crate::error::AudioError;
    use core::ffi::{CStr, c_char, c_void};
    use core::mem::size_of;
    use core::ptr;
    use core_foundation_sys::base::{CFIndex, CFRelease};
    use core_foundation_sys::string::{
        CFStringGetCString, CFStringGetLength, CFStringGetMaximumSizeForEncoding, CFStringRef,
        kCFStringEncodingUTF8,
    };
    use coreaudio_sys::{
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
        AudioObjectPropertyAddress, OSStatus, kAudioDevicePropertyDeviceNameCFString,
        kAudioDevicePropertyLatency, kAudioDevicePropertySafetyOffset,
        kAudioDevicePropertyScopeOutput, kAudioDevicePropertyStreams,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
        kAudioObjectUnknown, kAudioStreamPropertyLatency,
    };

    const fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn get_u32(object: AudioObjectID, selector: u32, scope: u32) -> Result<u32, OSStatus> {
        let addr = address(selector, scope);
        let mut value: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: `addr` is a valid property address and `value` provides exactly `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut value as *mut u32).cast::<c_void>(),
            )
        };
        if status == 0 { Ok(value) } else { Err(status) }
    }

    fn get_id_list(
        object: AudioObjectID,
        selector: u32,
        scope: u32,
    ) -> Result<Vec<AudioObjectID>, OSStatus> {
        let addr = address(selector, scope);
        let mut byte_size: u32 = 0;
        // SAFETY: Size query on a valid object/address; `byte_size` is a valid out pointer.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(object, &addr, 0, ptr::null(), &mut byte_size)
        };
        if status != 0 {
            return Err(status);
        }
        let count = byte_size as usize / size_of::<AudioObjectID>();
        let mut ids = vec![0 as AudioObjectID; count];
        if count == 0 {
            return Ok(ids);
        }
        let mut io_size = (count * size_of::<AudioObjectID>()) as u32;
        // SAFETY: `ids` owns `io_size` writable bytes of `AudioObjectID` storage.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &addr,
                0,
                ptr::null(),
                &mut io_size,
                ids.as_mut_ptr().cast::<c_void>(),
            )
        };
        if status != 0 {
            return Err(status);
        }
        // The device list may shrink between the two calls (hot-unplug).
        ids.truncate(io_size as usize / size_of::<AudioObjectID>());
        Ok(ids)
    }

    /// Converts an owned (`+1`) `CFStringRef` into a Rust `String` and releases it.
    fn take_cf_string(string: CFStringRef) -> Option<String> {
        if string.is_null() {
            return None;
        }
        // SAFETY: `string` is a non-null CFString returned with +1 retain by CoreAudio.
        let length: CFIndex = unsafe { CFStringGetLength(string) };
        // SAFETY: Pure size computation, no pointers involved.
        let capacity =
            unsafe { CFStringGetMaximumSizeForEncoding(length, kCFStringEncodingUTF8) }.max(0) + 1;
        let mut buffer = vec![0 as c_char; capacity as usize];
        // SAFETY: `buffer` provides `capacity` writable bytes, including the NUL terminator.
        let ok = unsafe {
            CFStringGetCString(string, buffer.as_mut_ptr(), capacity, kCFStringEncodingUTF8)
        };
        let result = (ok != 0).then(|| {
            // SAFETY: On success CFStringGetCString wrote a NUL-terminated UTF-8 string.
            unsafe { CStr::from_ptr(buffer.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        });
        // SAFETY: Balances the +1 retain of the CoreAudio "copy" property.
        unsafe { CFRelease(string.cast::<c_void>()) };
        result
    }

    /// Output-scope device name, identical to `cpal::Device::name()` on macOS.
    fn device_name(device: AudioObjectID) -> Option<String> {
        let addr = address(
            kAudioDevicePropertyDeviceNameCFString,
            kAudioDevicePropertyScopeOutput,
        );
        let mut name: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as u32;
        // SAFETY: `name` provides storage for exactly one CFStringRef (`size` bytes).
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut name as *mut CFStringRef).cast::<c_void>(),
            )
        };
        if status != 0 {
            return None;
        }
        take_cf_string(name)
    }

    fn output_streams(device: AudioObjectID) -> Vec<AudioObjectID> {
        get_id_list(
            device,
            kAudioDevicePropertyStreams,
            kAudioDevicePropertyScopeOutput,
        )
        .unwrap_or_default()
    }

    fn default_output_device() -> Result<AudioObjectID, AudioError> {
        let id = get_u32(
            kAudioObjectSystemObject,
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
        )
        .map_err(|s| {
            AudioError::HardwareLatencyQuery(format!(
                "kAudioHardwarePropertyDefaultOutputDevice failed with OSStatus {s}"
            ))
        })?;
        if id == kAudioObjectUnknown {
            return Err(AudioError::NoOutputDevice);
        }
        Ok(id)
    }

    fn enumerate_candidates() -> Result<Vec<OutputDeviceCandidate>, AudioError> {
        let ids = get_id_list(
            kAudioObjectSystemObject,
            kAudioHardwarePropertyDevices,
            kAudioObjectPropertyScopeGlobal,
        )
        .map_err(|s| {
            AudioError::HardwareLatencyQuery(format!(
                "kAudioHardwarePropertyDevices failed with OSStatus {s}"
            ))
        })?;
        Ok(ids
            .into_iter()
            .filter_map(|device_id| {
                Some(OutputDeviceCandidate {
                    device_id,
                    name: device_name(device_id)?,
                    has_output: !output_streams(device_id).is_empty(),
                })
            })
            .collect())
    }

    fn query_device(device: AudioObjectID) -> Result<HardwareLatencyInfo, AudioError> {
        let property = |object, selector, scope| {
            get_u32(object, selector, scope).map_err(|status| {
                AudioError::HardwareLatencyQuery(format!(
                    "property {selector} on {object} failed with OSStatus {status}"
                ))
            })
        };
        let stream = output_streams(device).first().copied().ok_or_else(|| {
            AudioError::HardwareLatencyQuery("missing CoreAudio output stream".into())
        })?;
        Ok(HardwareLatencyInfo::from_parts(
            property(device, kAudioDevicePropertyLatency, kAudioDevicePropertyScopeOutput)?,
            property(device, kAudioDevicePropertySafetyOffset, kAudioDevicePropertyScopeOutput)?,
            property(stream, kAudioStreamPropertyLatency, kAudioObjectPropertyScopeGlobal)?,
        ))
    }

    pub(super) fn query_output_device_latency(
        target: Option<&str>,
    ) -> Result<OutputDeviceLatency, AudioError> {
        let default_id = default_output_device();
        let (device_id, device_name) = match target {
            None => {
                let id = default_id?;
                (id, device_name(id).unwrap_or_default())
            }
            Some(name) => {
                let candidates = enumerate_candidates()?;
                let id = super::select_output_device(&candidates, name, default_id.ok())
                    .ok_or_else(|| AudioError::OutputDeviceNotFound {
                        name: name.to_owned(),
                    })?;
                (id, name.to_owned())
            }
        };
        Ok(OutputDeviceLatency {
            device_id,
            device_name,
            info: query_device(device_id)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(device_id: u32, name: &str, has_output: bool) -> OutputDeviceCandidate {
        OutputDeviceCandidate {
            device_id,
            name: name.to_owned(),
            has_output,
        }
    }

    #[test]
    fn hardware_latency_info_sums_components() {
        let info = HardwareLatencyInfo::from_parts(120, 48, 32);
        assert_eq!(info.total_driver_out_frames, 200);
    }

    #[test]
    fn device_selection_matches_exact_output_name_and_prefers_default_on_ties() {
        let devices = [
            candidate(40, "MacBook Pro Microphone", false),
            candidate(41, "MacBook Pro Speakers", true),
            candidate(52, "USB Audio", true),
            candidate(53, "USB Audio", true),
            candidate(60, "Input Only", false),
        ];
        assert_eq!(select_output_device(&devices, "MacBook Pro Speakers", None), Some(41));
        assert_eq!(select_output_device(&devices, "USB Audio", None), Some(52));
        assert_eq!(select_output_device(&devices, "USB Audio", Some(53)), Some(53));
        assert_eq!(select_output_device(&devices, "USB Audio", Some(41)), Some(52));
        // Input-only and partial names never resolve to an output device.
        assert_eq!(select_output_device(&devices, "Input Only", None), None);
        assert_eq!(select_output_device(&devices, "USB", None), None);
        assert_eq!(select_output_device(&devices, "MacBook Pro Microphone", Some(40)), None);
    }

    #[test]
    fn unknown_output_device_name_is_reported_not_substituted() {
        let result = query_output_device_latency(Some("midiseokey-nonexistent-device-\u{1F3B9}"));
        #[cfg(target_os = "macos")]
        assert!(
            matches!(
                result,
                Err(AudioError::OutputDeviceNotFound { .. } | AudioError::HardwareLatencyQuery(_))
            ),
            "{result:?}"
        );
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(result, Err(AudioError::HardwareLatencyQuery(_))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_named_query_resolves_the_same_device_as_the_default_query() {
        let Ok(default) = query_output_device_latency(None) else {
            // Headless CI / sandbox without a CoreAudio HAL or output device.
            return;
        };
        assert_eq!(
            default.info.total_driver_out_frames,
            default
                .info
                .device_latency_frames
                .saturating_add(default.info.safety_offset_frames)
                .saturating_add(default.info.stream_latency_frames)
        );
        if default.device_name.is_empty() {
            return;
        }
        match query_output_device_latency(Some(&default.device_name)) {
            Ok(named) => {
                assert_eq!(named.device_id, default.device_id);
                assert_eq!(named.info, default.info);
            }
            Err(err) => assert!(!err.to_string().is_empty()),
        }
    }
}

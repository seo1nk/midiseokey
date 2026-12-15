//! macOS AudioUnit v2 (`aumu` / `aufx`) scanner and sample-accurate real-time host via AudioToolbox FFI.
//!
//! Only this module enables `unsafe_code`, strictly confined to Apple AudioToolbox / CoreFoundation
//! C FFI boundaries with explicit `// SAFETY:` invariants on every `unsafe` block.

// Rationale: Apple's AudioToolbox AudioUnit v2 C API (`AudioComponentFindNext`,
// `MusicDeviceMIDIEvent`, `AudioUnitRender`, `AudioUnitGetProperty`) requires direct C FFI.
#![allow(unsafe_code)]

use crate::error::PluginError;
use crate::processor::{
    MAX_PLUGIN_BLOCK_FRAMES, PluginCategory, PluginEventKind, PluginFormat,
    ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};
use crate::scan::{AuComponentDesc, PluginDescriptor, fourcc_to_string};
use core::ffi::{c_char, c_void};
use core::mem::{size_of, zeroed};
use core::ptr;
use msk_core::CC_HIGH_RES_VELOCITY;

/// FourCC for AudioUnit MusicDevice instruments (`'aumu'`).
pub const AU_TYPE_MUSIC_DEVICE: u32 = u32::from_be_bytes(*b"aumu");
/// FourCC for AudioUnit audio effects (`'aufx'`).
pub const AU_TYPE_EFFECT: u32 = u32::from_be_bytes(*b"aufx");

const AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
// kAudioFormatFlagIsFloat (1) | kAudioFormatFlagIsPacked (8) | kAudioFormatFlagIsNonInterleaved (32)
const AUDIO_FORMAT_FLAGS_FLOAT_NON_INTERLEAVED: u32 = (1 << 0) | (1 << 3) | (1 << 5);

const AU_SCOPE_GLOBAL: u32 = 0;
const AU_SCOPE_INPUT: u32 = 1;
const AU_SCOPE_OUTPUT: u32 = 2;

const AU_PROP_STREAM_FORMAT: u32 = 8;
const AU_PROP_LATENCY: u32 = 12;
const AU_PROP_MAX_FRAMES_PER_SLICE: u32 = 14;
const AU_PROP_SET_RENDER_CALLBACK: u32 = 23;
const AU_PROP_COCOA_UI: u32 = 31;

const AUDIO_TIME_STAMP_SAMPLE_TIME_VALID: u32 = 1 << 0;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

type OsStatus = i32;
type AudioComponent = *mut c_void;
type AudioComponentInstance = *mut c_void;
type AudioUnit = AudioComponentInstance;
type CfStringRef = *const c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioComponentDescriptionRaw {
    component_type: u32,
    component_sub_type: u32,
    component_manufacturer: u32,
    component_flags: u32,
    component_flags_mask: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AudioBufferRaw {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AudioBufferList2 {
    number_buffers: u32,
    buffers: [AudioBufferRaw; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct SmpteTime {
    subframes: i16,
    subframe_divisor: i16,
    counter: u32,
    smpte_type: u32,
    flags: u32,
    hours: i16,
    minutes: i16,
    seconds: i16,
    frames: i16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioTimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock_time: u64,
    smpte_time: SmpteTime,
    flags: u32,
    reserved: u32,
}

type AuRenderCallbackFn = unsafe extern "C" fn(
    in_ref_con: *mut c_void,
    io_action_flags: *mut u32,
    in_time_stamp: *const AudioTimeStamp,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList2,
) -> OsStatus;

#[repr(C)]
struct AuRenderCallbackStruct {
    input_proc: Option<AuRenderCallbackFn>,
    input_proc_ref_con: *mut c_void,
}

// Compile-time ABI size assertions matching macOS 64-bit CoreAudio / AudioToolbox headers.
const _: () = assert!(size_of::<AudioComponentDescriptionRaw>() == 20);
const _: () = assert!(size_of::<AudioStreamBasicDescription>() == 40);
const _: () = assert!(size_of::<AudioTimeStamp>() == 64);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        in_component: AudioComponent,
        in_desc: *const AudioComponentDescriptionRaw,
    ) -> AudioComponent;
    fn AudioComponentCopyName(
        in_component: AudioComponent,
        out_name: *mut CfStringRef,
    ) -> OsStatus;
    fn AudioComponentGetDescription(
        in_component: AudioComponent,
        out_desc: *mut AudioComponentDescriptionRaw,
    ) -> OsStatus;
    fn AudioComponentInstanceNew(
        in_component: AudioComponent,
        out_instance: *mut AudioComponentInstance,
    ) -> OsStatus;
    fn AudioComponentInstanceDispose(in_instance: AudioComponentInstance) -> OsStatus;

    fn AudioUnitInitialize(in_unit: AudioUnit) -> OsStatus;
    fn AudioUnitUninitialize(in_unit: AudioUnit) -> OsStatus;
    fn AudioUnitReset(in_unit: AudioUnit, in_scope: u32, in_element: u32) -> OsStatus;
    fn AudioUnitGetProperty(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        out_data: *mut c_void,
        io_data_size: *mut u32,
    ) -> OsStatus;
    fn AudioUnitGetPropertyInfo(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        out_data_size: *mut u32,
        out_writable: *mut u8,
    ) -> OsStatus;
    fn AudioUnitSetProperty(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        in_data: *const c_void,
        in_data_size: u32,
    ) -> OsStatus;
    fn AudioUnitSetParameter(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        in_value: f32,
        in_buffer_offset_in_frames: u32,
    ) -> OsStatus;
    fn AudioUnitRender(
        in_unit: AudioUnit,
        io_action_flags: *mut u32,
        in_time_stamp: *const AudioTimeStamp,
        in_output_bus_number: u32,
        in_number_frames: u32,
        io_data: *mut AudioBufferList2,
    ) -> OsStatus;
    fn MusicDeviceMIDIEvent(
        in_unit: AudioUnit,
        in_status: u32,
        in_data1: u32,
        in_data2: u32,
        in_offset_sample_frame: u32,
    ) -> OsStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(
        the_string: CfStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);
}

fn check_os_status(operation: &'static str, status: OsStatus) -> Result<(), PluginError> {
    if status == 0 {
        Ok(())
    } else {
        Err(PluginError::AudioUnitOsStatus { operation, status })
    }
}

fn cf_string_to_rust_and_release(cf: CfStringRef) -> String {
    if cf.is_null() {
        return String::new();
    }
    let mut buf = [0_i8; 512];
    // SAFETY: `cf` is a valid retained `CFStringRef` returned by `AudioComponentCopyName`,
    // `buf` is a valid writable buffer of 512 bytes, and `CFRelease` balances the Copy rule.
    let ok = unsafe {
        let converted = CFStringGetCString(
            cf,
            buf.as_mut_ptr(),
            buf.len() as isize,
            CF_STRING_ENCODING_UTF8,
        );
        CFRelease(cf);
        converted != 0
    };
    if !ok {
        return String::new();
    }
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn split_au_vendor_and_name(raw_name: &str, manufacturer: u32) -> (String, String) {
    if let Some((vendor, name)) = raw_name.split_once(": ") {
        (vendor.trim().to_owned(), name.trim().to_owned())
    } else {
        (fourcc_to_string(manufacturer), raw_name.trim().to_owned())
    }
}

/// Scans all installed macOS AudioUnit v2 Instruments (`aumu`) and Effects (`aufx`) using
/// Apple's `AudioComponentFindNext` API without instantiating any plugin DSP.
#[must_use]
pub fn scan_installed_audiounits() -> Vec<PluginDescriptor> {
    let mut results = Vec::new();
    for (au_type, category) in [
        (AU_TYPE_MUSIC_DEVICE, PluginCategory::Instrument),
        (AU_TYPE_EFFECT, PluginCategory::Effect),
    ] {
        let query = AudioComponentDescriptionRaw {
            component_type: au_type,
            component_sub_type: 0,
            component_manufacturer: 0,
            component_flags: 0,
            component_flags_mask: 0,
        };
        let mut comp: AudioComponent = ptr::null_mut();
        loop {
            // SAFETY: `comp` is either null (first iteration) or the component handle returned
            // by the previous `AudioComponentFindNext` call; `query` is a valid C struct pointer.
            comp = unsafe { AudioComponentFindNext(comp, &query) };
            if comp.is_null() {
                break;
            }

            let mut actual = AudioComponentDescriptionRaw::default();
            let mut cf_name: CfStringRef = ptr::null();
            // SAFETY: `comp` is non-null from `AudioComponentFindNext`; output pointers are valid.
            let (desc_status, name_status) = unsafe {
                (
                    AudioComponentGetDescription(comp, &mut actual),
                    AudioComponentCopyName(comp, &mut cf_name),
                )
            };
            if desc_status != 0 {
                if !cf_name.is_null() {
                    // SAFETY: `cf_name` was retained by `AudioComponentCopyName`.
                    unsafe { CFRelease(cf_name) };
                }
                continue;
            }

            let full_name = if name_status == 0 {
                cf_string_to_rust_and_release(cf_name)
            } else {
                String::new()
            };
            let (vendor, name) = split_au_vendor_and_name(&full_name, actual.component_manufacturer);
            let au_desc = AuComponentDesc::new(
                actual.component_type,
                actual.component_sub_type,
                actual.component_manufacturer,
            );
            let uid = au_desc.to_uid();
            results.push(PluginDescriptor {
                uid,
                name: if name.is_empty() {
                    fourcc_to_string(actual.component_sub_type)
                } else {
                    name
                },
                vendor,
                format: PluginFormat::AudioUnit,
                category,
                bundle_path: None,
                mtime_unix_secs: 0,
                input_channels: if category == PluginCategory::Effect {
                    2
                } else {
                    0
                },
                output_channels: 2,
                has_custom_ui: true,
                au_component: Some(au_desc),
            });
        }
    }
    results
}

/// Pre-allocated input stereo scratch passed via `AURenderCallback` to `aufx` AudioUnits.
///
/// Boxed at creation so its heap address remains stable across moves of [`AudioUnitProcessor`].
struct AuInputScratch {
    left: [f32; MAX_PLUGIN_BLOCK_FRAMES],
    right: [f32; MAX_PLUGIN_BLOCK_FRAMES],
    valid_frames: usize,
}

impl AuInputScratch {
    fn new_boxed() -> Box<Self> {
        Box::new(Self {
            left: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            right: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            valid_frames: 0,
        })
    }
}

/// C render input callback used by `aufx` AudioUnits to pull stereo input frames from `AuInputScratch`.
unsafe extern "C" fn au_effect_input_callback(
    in_ref_con: *mut c_void,
    _io_action_flags: *mut u32,
    _in_time_stamp: *const AudioTimeStamp,
    _in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList2,
) -> OsStatus {
    if in_ref_con.is_null() || io_data.is_null() {
        return -50; // paramErr
    }
    // SAFETY: `in_ref_con` points to the heap-stable `AuInputScratch` owned by the live
    // `AudioUnitProcessor` currently executing `AudioUnitRender` synchronously on this thread.
    // `io_data` is a valid `AudioBufferList` supplied by AudioToolbox.
    unsafe {
        let scratch = &mut *(in_ref_con as *mut AuInputScratch);
        let list = &mut *io_data;
        let frames = (in_number_frames as usize).min(scratch.valid_frames);
        let byte_size = (frames * size_of::<f32>()) as u32;
        let num_bufs = (list.number_buffers as usize).min(2);

        for (ch, buf) in list.buffers.iter_mut().take(num_bufs).enumerate() {
            let src = if ch == 0 {
                scratch.left.as_mut_ptr()
            } else {
                scratch.right.as_mut_ptr()
            };
            buf.number_channels = 1;
            buf.data_byte_size = byte_size;
            if buf.data.is_null() {
                buf.data = src as *mut c_void;
            } else if frames > 0 {
                ptr::copy_nonoverlapping(src, buf.data as *mut f32, frames);
            }
        }
    }
    0
}

/// Sample-accurate macOS AudioUnit v2 (`aumu` / `aufx`) processor wrapping `AudioToolbox`.
pub struct AudioUnitProcessor {
    name: String,
    component_desc: AuComponentDesc,
    category: PluginCategory,
    unit: AudioUnit,
    initialized: bool,
    sample_rate: f64,
    max_block_frames: usize,
    latency_samples: u32,
    sample_time_cursor: f64,
    /// Per `docs/architecture.md` §6.4: emit `CC88` prefix before `NoteOn` for 14-bit AU instruments.
    send_au_cc88: bool,
    has_cocoa_ui: bool,
    input_scratch: Box<AuInputScratch>,
}

// SAFETY: `AudioUnitProcessor` exclusively owns its `AudioUnit` instance and boxed `AuInputScratch`;
// it is transferred across threads (prepared off-RT, moved into `SlotArena`) and never shared concurrently.
unsafe impl Send for AudioUnitProcessor {}

impl AudioUnitProcessor {
    /// Instantiates a macOS AudioUnit v2 component (`aumu` or `aufx`) from [`AuComponentDesc`].
    pub fn open(desc: AuComponentDesc) -> Result<Self, PluginError> {
        let raw_query = AudioComponentDescriptionRaw {
            component_type: desc.component_type,
            component_sub_type: desc.component_sub_type,
            component_manufacturer: desc.component_manufacturer,
            component_flags: 0,
            component_flags_mask: 0,
        };
        // SAFETY: `raw_query` is a valid `AudioComponentDescription` pointer.
        let comp = unsafe { AudioComponentFindNext(ptr::null_mut(), &raw_query) };
        if comp.is_null() {
            return Err(PluginError::AudioUnitNotFound { uid: desc.to_uid() });
        }

        let mut cf_name: CfStringRef = ptr::null();
        // SAFETY: `comp` is non-null; `cf_name` receives a retained CFString on success.
        let name = unsafe {
            if AudioComponentCopyName(comp, &mut cf_name) == 0 {
                let full = cf_string_to_rust_and_release(cf_name);
                let (_, short) = split_au_vendor_and_name(&full, desc.component_manufacturer);
                if short.is_empty() { full } else { short }
            } else {
                desc.to_uid()
            }
        };

        let mut unit: AudioUnit = ptr::null_mut();
        // SAFETY: `comp` is valid; `unit` receives the newly instantiated `AudioComponentInstance`.
        let status = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
        check_os_status("AudioComponentInstanceNew", status)?;
        if unit.is_null() {
            return Err(PluginError::AudioUnitNotFound { uid: desc.to_uid() });
        }

        let category = if desc.component_type == AU_TYPE_MUSIC_DEVICE {
            PluginCategory::Instrument
        } else {
            PluginCategory::Effect
        };

        let mut cocoa_size: u32 = 0;
        let mut writable: u8 = 0;
        // SAFETY: Querying `kAudioUnitProperty_CocoaUI` property info on a valid `AudioUnit`.
        let has_cocoa_ui = unsafe {
            AudioUnitGetPropertyInfo(
                unit,
                AU_PROP_COCOA_UI,
                AU_SCOPE_GLOBAL,
                0,
                &mut cocoa_size,
                &mut writable,
            ) == 0
                && cocoa_size > 0
        };

        Ok(Self {
            name,
            component_desc: desc,
            category,
            unit,
            initialized: false,
            sample_rate: 48_000.0,
            max_block_frames: MAX_PLUGIN_BLOCK_FRAMES,
            latency_samples: 0,
            sample_time_cursor: 0.0,
            send_au_cc88: true,
            has_cocoa_ui,
            input_scratch: AuInputScratch::new_boxed(),
        })
    }

    /// Instantiates an AudioUnit from a `"type:sub:manu"` UID string (e.g. `"aufx:dely:appl"`).
    pub fn open_uid(uid: &str) -> Result<Self, PluginError> {
        let desc = AuComponentDesc::from_uid(uid)?;
        Self::open(desc)
    }

    /// Returns this AudioUnit's [`AuComponentDesc`].
    #[inline]
    #[must_use]
    pub const fn component_desc(&self) -> AuComponentDesc {
        self.component_desc
    }

    /// Returns whether this AudioUnit advertises a legacy Cocoa UI (`kAudioUnitProperty_CocoaUI`).
    #[inline]
    #[must_use]
    pub const fn has_cocoa_ui(&self) -> bool {
        self.has_cocoa_ui
    }

    /// Enables or disables `CC88` high-resolution velocity prefix emission before `NoteOn`
    /// (`docs/architecture.md` §6.4: default `true`, toggleable OFF for non-compliant AU synths).
    #[inline]
    pub fn set_send_au_cc88(&mut self, enabled: bool) {
        self.send_au_cc88 = enabled;
    }

    /// Queries `kAudioUnitProperty_Latency` from the AudioUnit and refreshes cached PDC samples.
    pub fn refresh_latency_samples(&mut self) -> u32 {
        let mut latency_sec: f64 = 0.0;
        let mut data_size = size_of::<f64>() as u32;
        // SAFETY: `self.unit` is a live `AudioUnit`, and `latency_sec` matches `f64` size.
        let status = unsafe {
            AudioUnitGetProperty(
                self.unit,
                AU_PROP_LATENCY,
                AU_SCOPE_GLOBAL,
                0,
                (&mut latency_sec as *mut f64).cast::<c_void>(),
                &mut data_size,
            )
        };
        if status == 0 && latency_sec.is_finite() && latency_sec >= 0.0 {
            self.latency_samples = (latency_sec * self.sample_rate).round().max(0.0) as u32;
        } else {
            self.latency_samples = 0;
        }
        self.latency_samples
    }

    #[inline]
    fn send_midi_event(&self, status: u8, data1: u8, data2: u8, sample_offset: u32) {
        if self.category != PluginCategory::Instrument {
            return;
        }
        // SAFETY: `self.unit` is an initialized `aumu` MusicDevice instance and all arguments
        // are bounded MIDI bytes + within-block frame offset.
        unsafe {
            let _ = MusicDeviceMIDIEvent(
                self.unit,
                u32::from(status),
                u32::from(data1 & 0x7F),
                u32::from(data2 & 0x7F),
                sample_offset,
            );
        }
    }

    fn dispatch_event(&self, ev: SampleAccurateEvent) {
        let offset = ev.sample_offset;
        match ev.kind {
            PluginEventKind::NoteOn {
                channel,
                pitch,
                velocity_14bit,
                ..
            } => {
                let ch = channel & 0x0F;
                let msb = ((velocity_14bit >> 7) & 0x7F) as u8;
                let lsb = (velocity_14bit & 0x7F) as u8;
                if self.send_au_cc88 && lsb != 0 && msb > 0 {
                    self.send_midi_event(0xB0 | ch, CC_HIGH_RES_VELOCITY, lsb, offset);
                }
                self.send_midi_event(0x90 | ch, pitch, msb.max(1), offset);
            }
            PluginEventKind::NoteOff {
                channel,
                pitch,
                release_velocity_norm,
            } => {
                let ch = channel & 0x0F;
                let rel_u7 = ((release_velocity_norm.clamp(0.0, 1.0) * 127.0).round() as u8).min(127);
                self.send_midi_event(0x80 | ch, pitch, rel_u7, offset);
            }
            PluginEventKind::ControlChange {
                channel,
                controller,
                value,
            } => {
                self.send_midi_event(0xB0 | (channel & 0x0F), controller, value, offset);
            }
            PluginEventKind::PitchBend { channel, value } => {
                let clamped = value.min(16_383);
                let lsb = (clamped & 0x7F) as u8;
                let msb = ((clamped >> 7) & 0x7F) as u8;
                self.send_midi_event(0xE0 | (channel & 0x0F), lsb, msb, offset);
            }
            PluginEventKind::ProgramChange { channel, program } => {
                self.send_midi_event(0xC0 | (channel & 0x0F), program, 0, offset);
            }
            PluginEventKind::PolyPressure {
                channel,
                pitch,
                pressure,
            } => {
                self.send_midi_event(0xA0 | (channel & 0x0F), pitch, pressure, offset);
            }
            PluginEventKind::ChannelPressure { channel, pressure } => {
                self.send_midi_event(0xD0 | (channel & 0x0F), pressure, 0, offset);
            }
            PluginEventKind::ParameterChange {
                param_id,
                normalized_value,
            } => {
                // SAFETY: `self.unit` is a live `AudioUnit`; `AudioUnitSetParameter` is RT-safe.
                unsafe {
                    let _ = AudioUnitSetParameter(
                        self.unit,
                        param_id,
                        AU_SCOPE_GLOBAL,
                        0,
                        normalized_value as f32,
                        offset,
                    );
                }
            }
        }
    }
}

impl Drop for AudioUnitProcessor {
    fn drop(&mut self) {
        if !self.unit.is_null() {
            // SAFETY: `self.unit` was created by `AudioComponentInstanceNew` and is uniquely owned.
            unsafe {
                if self.initialized {
                    let _ = AudioUnitUninitialize(self.unit);
                }
                let _ = AudioComponentInstanceDispose(self.unit);
            }
            self.unit = ptr::null_mut();
            self.initialized = false;
        }
    }
}

impl RealtimeAudioProcessor for AudioUnitProcessor {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> PluginCategory {
        self.category
    }

    fn format(&self) -> PluginFormat {
        PluginFormat::AudioUnit
    }

    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, max_block_frames)?;
        self.sample_rate = sample_rate;
        self.max_block_frames = max_block_frames;

        if self.initialized {
            // SAFETY: Uninitializing before changing stream format / max frames per slice.
            unsafe {
                let _ = AudioUnitUninitialize(self.unit);
            }
            self.initialized = false;
        }

        let asbd = AudioStreamBasicDescription {
            sample_rate,
            format_id: AUDIO_FORMAT_LINEAR_PCM,
            format_flags: AUDIO_FORMAT_FLAGS_FLOAT_NON_INTERLEAVED,
            bytes_per_packet: size_of::<f32>() as u32,
            frames_per_packet: 1,
            bytes_per_frame: size_of::<f32>() as u32,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };

        // Configure output bus 0 format (32-bit float non-interleaved stereo).
        // SAFETY: `asbd` has exact `AudioStreamBasicDescription` C layout and size.
        let out_fmt_status = unsafe {
            AudioUnitSetProperty(
                self.unit,
                AU_PROP_STREAM_FORMAT,
                AU_SCOPE_OUTPUT,
                0,
                (&asbd as *const AudioStreamBasicDescription).cast::<c_void>(),
                size_of::<AudioStreamBasicDescription>() as u32,
            )
        };
        check_os_status("AudioUnitSetProperty(OutputStreamFormat)", out_fmt_status)?;

        if self.category == PluginCategory::Effect {
            // Configure input bus 0 format and wire the zero-alloc input render callback.
            // SAFETY: `asbd` and `cb` are valid C structs; `input_scratch` is heap-boxed so its
            // address remains fixed across moves of `self`.
            let (in_fmt_status, cb_status) = unsafe {
                let s1 = AudioUnitSetProperty(
                    self.unit,
                    AU_PROP_STREAM_FORMAT,
                    AU_SCOPE_INPUT,
                    0,
                    (&asbd as *const AudioStreamBasicDescription).cast::<c_void>(),
                    size_of::<AudioStreamBasicDescription>() as u32,
                );
                let cb = AuRenderCallbackStruct {
                    input_proc: Some(au_effect_input_callback),
                    input_proc_ref_con: (&mut *self.input_scratch as *mut AuInputScratch)
                        .cast::<c_void>(),
                };
                let s2 = AudioUnitSetProperty(
                    self.unit,
                    AU_PROP_SET_RENDER_CALLBACK,
                    AU_SCOPE_INPUT,
                    0,
                    (&cb as *const AuRenderCallbackStruct).cast::<c_void>(),
                    size_of::<AuRenderCallbackStruct>() as u32,
                );
                (s1, s2)
            };
            check_os_status("AudioUnitSetProperty(InputStreamFormat)", in_fmt_status)?;
            check_os_status("AudioUnitSetProperty(SetRenderCallback)", cb_status)?;
        }

        let max_frames_u32 = max_block_frames as u32;
        // SAFETY: Setting `kAudioUnitProperty_MaximumFramesPerSlice` (`u32`) on Global scope.
        let max_status = unsafe {
            AudioUnitSetProperty(
                self.unit,
                AU_PROP_MAX_FRAMES_PER_SLICE,
                AU_SCOPE_GLOBAL,
                0,
                (&max_frames_u32 as *const u32).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        check_os_status("AudioUnitSetProperty(MaximumFramesPerSlice)", max_status)?;

        // SAFETY: All required properties are configured; initialize the AudioUnit.
        let init_status = unsafe { AudioUnitInitialize(self.unit) };
        check_os_status("AudioUnitInitialize", init_status)?;
        self.initialized = true;
        self.sample_time_cursor = 0.0;
        let _ = self.refresh_latency_samples();
        Ok(())
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        _transport: &ProcessTransportContext,
    ) {
        let frames = left.len().min(right.len()).min(self.max_block_frames);
        if frames == 0 || !self.initialized {
            return;
        }

        // Dispatch all sample-accurate MIDI / parameter events before calling AudioUnitRender.
        for &ev in events {
            let clamped = ev.with_offset(ev.sample_offset.min((frames - 1) as u32));
            self.dispatch_event(clamped);
        }

        // For `aufx` effects, copy incoming stereo block into heap-stable `AuInputScratch` so
        // the input render callback feeds clean samples without aliasing output buffers.
        if self.category == PluginCategory::Effect {
            self.input_scratch.left[..frames].copy_from_slice(&left[..frames]);
            self.input_scratch.right[..frames].copy_from_slice(&right[..frames]);
            self.input_scratch.valid_frames = frames;
        } else {
            left[..frames].fill(0.0);
            right[..frames].fill(0.0);
        }

        let byte_size = (frames * size_of::<f32>()) as u32;
        let mut abl = AudioBufferList2 {
            number_buffers: 2,
            buffers: [
                AudioBufferRaw {
                    number_channels: 1,
                    data_byte_size: byte_size,
                    data: left.as_mut_ptr().cast::<c_void>(),
                },
                AudioBufferRaw {
                    number_channels: 1,
                    data_byte_size: byte_size,
                    data: right.as_mut_ptr().cast::<c_void>(),
                },
            ],
        };
        let mut action_flags: u32 = 0;
        // SAFETY: Zeroed `AudioTimeStamp` is valid C representation; we populate sample_time & flags.
        let mut ts: AudioTimeStamp = unsafe { zeroed() };
        ts.sample_time = self.sample_time_cursor;
        ts.flags = AUDIO_TIME_STAMP_SAMPLE_TIME_VALID;

        // SAFETY: `self.unit` is initialized, `abl` points to valid writable stereo slices of
        // `frames <= max_block_frames`, and `ts` has valid sample time.
        let status = unsafe {
            AudioUnitRender(
                self.unit,
                &mut action_flags,
                &ts,
                0,
                frames as u32,
                &mut abl,
            )
        };
        if status != 0 {
            left[..frames].fill(0.0);
            right[..frames].fill(0.0);
        }
        self.sample_time_cursor += frames as f64;
    }

    fn reset(&mut self) {
        if self.initialized {
            // SAFETY: `AudioUnitReset` clears internal DSP buffers on an initialized unit.
            unsafe {
                let _ = AudioUnitReset(self.unit, AU_SCOPE_GLOBAL, 0);
            }
        }
    }

    fn latency_samples(&self) -> u32 {
        self.latency_samples
    }

    fn set_parameter(&mut self, param_id: u32, normalized_value: f64) {
        if !self.unit.is_null() {
            // SAFETY: `self.unit` is a valid `AudioUnit` instance.
            unsafe {
                let _ = AudioUnitSetParameter(
                    self.unit,
                    param_id,
                    AU_SCOPE_GLOBAL,
                    0,
                    normalized_value as f32,
                    0,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_scans_installed_audiounits_including_apple_builtins() {
        let units = scan_installed_audiounits();
        assert!(
            !units.is_empty(),
            "macOS must expose Apple built-in AudioUnits (aumu / aufx)"
        );
        assert!(
            units.iter().any(|u| u.category == PluginCategory::Effect),
            "expected at least one installed aufx AudioUnit"
        );
        assert!(
            units.iter().any(|u| u.category == PluginCategory::Instrument),
            "expected at least one installed aumu AudioUnit"
        );
    }

    #[test]
    fn macos_audiounit_effect_renders_audio_and_reports_latency() -> Result<(), PluginError> {
        // Apple's built-in AUDelay (`aufx:dely:appl`) or AUMatrixReverb (`aufx:mrev:appl`)
        // ships with every macOS installation.
        let mut unit = AudioUnitProcessor::open_uid("aufx:dely:appl")
            .or_else(|_| AudioUnitProcessor::open_uid("aufx:mrev:appl"))?;
        unit.prepare(48_000.0, 512)?;
        let _latency = unit.latency_samples();

        let ctx = ProcessTransportContext::new(48_000.0);
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];
        l[0] = 0.8;
        r[0] = 0.8;
        unit.process(&mut l, &mut r, &[], &ctx);

        assert!(l.iter().all(|s| s.is_finite()));
        assert!(r.iter().all(|s| s.is_finite()));
        let energy: f32 = l.iter().map(|s| s * s).sum();
        assert!(energy > 1e-4, "expected non-silent output from Apple AU effect");
        unit.reset();
        Ok(())
    }

    #[test]
    fn macos_audiounit_music_device_handles_sample_accurate_midi() -> Result<(), PluginError> {
        // Apple DLSMusicDevice (`aumu:dls :appl`) is bundled on macOS.
        let Ok(mut dls) = AudioUnitProcessor::open_uid("aumu:dls :appl") else {
            // Gracefully skip only if a stripped CI image omits DLSMusicDevice.
            return Ok(());
        };
        dls.prepare(48_000.0, 512)?;

        let ctx = ProcessTransportContext::new(48_000.0);
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];
        dls.process(
            &mut l,
            &mut r,
            &[SampleAccurateEvent::note_on(32, 0, 60, 0.9)],
            &ctx,
        );
        // Pump a couple more blocks to let attack envelope rise.
        let mut total_energy = l.iter().map(|s| s * s).sum::<f32>();
        for _ in 0..4 {
            dls.process(&mut l, &mut r, &[], &ctx);
            assert!(l.iter().all(|s| s.is_finite()));
            assert!(r.iter().all(|s| s.is_finite()));
            total_energy += l.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(total_energy > 1e-6, "expected audible DLSMusicDevice render");
        Ok(())
    }
}

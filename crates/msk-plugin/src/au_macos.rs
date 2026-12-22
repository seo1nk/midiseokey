//! macOS AudioUnit v2 (`aumu` / `aufx`) scanner and sample-accurate real-time host via AudioToolbox FFI.
//!
//! Only this module enables `unsafe_code`, strictly confined to Apple AudioToolbox / CoreFoundation
//! C FFI boundaries with explicit `// SAFETY:` invariants on every `unsafe` block.

// Rationale: Apple's AudioToolbox AudioUnit v2 C API (`AudioComponentFindNext`,
// `MusicDeviceMIDIEvent`, `AudioUnitRender`, `AudioUnitGetProperty`) requires direct C FFI.
#![allow(unsafe_code)]

use crate::error::PluginError;
use crate::state::PluginState;
use crate::processor::{
    MAX_PLUGIN_BLOCK_FRAMES, PluginCategory, PluginEventKind, PluginFormat,
    ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};
use crate::scan::{AuComponentDesc, PluginDescriptor, fourcc_to_string};
use crate::au_editor::AuEditor;
use core::cell::{RefCell, UnsafeCell};
use core::ffi::{c_char, c_void};
use core::mem::{size_of, zeroed};
use core::ptr;
use core_foundation::base::TCFType;
use core_foundation::data::CFData;
use core_foundation::propertylist::{
    self, kCFPropertyListBinaryFormat_v1_0, kCFPropertyListImmutable,
};
use core_foundation::url::CFURL;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use msk_core::{CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, CC_HIGH_RES_VELOCITY, CC_SUSTAIN};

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

const AU_PROP_CLASS_INFO: u32 = 0;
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
pub(crate) type AudioUnit = AudioComponentInstance;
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
    #[cfg(test)]
    fn AudioUnitGetParameter(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        out_value: *mut f32,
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
    sample_time: f64,
}

impl AuInputScratch {
    fn new() -> Self {
        Self {
            left: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            right: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            valid_frames: 0,
            sample_time: 0.0,
        }
    }
}

const PARAM_ERR: OsStatus = -50;

fn overlaps(a: usize, len_a: usize, b: usize, len_b: usize) -> bool {
    a < b.saturating_add(len_b) && b < a.saturating_add(len_a)
}

/// Only a single full-block pull from input bus zero is supported.
///
/// # Safety
/// AudioToolbox must supply live storage for the timestamp, the list header and its
/// advertised descriptors, and writable storage for advertised data capacities.
/// The refcon is owned by the processor for the duration of synchronous AudioUnitRender.
unsafe extern "C" fn au_effect_input_callback(
    in_ref_con: *mut c_void,
    _io_action_flags: *mut u32,
    in_time_stamp: *const AudioTimeStamp,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList2,
) -> OsStatus {
    let scratch = in_ref_con.cast::<AuInputScratch>();
    let frames = in_number_frames as usize;
    if scratch.is_null()
        || !scratch.is_aligned()
        || io_data.is_null()
        || !io_data.is_aligned()
        || in_time_stamp.is_null()
        || !in_time_stamp.is_aligned()
        || in_bus_number != 0
        || !(1..=MAX_PLUGIN_BLOCK_FRAMES).contains(&frames)
    {
        return PARAM_ERR;
    }

    // SAFETY: Only the header is known to exist. Do not form an AudioBufferList2
    // reference or project its array until the variable-length list has two entries.
    if unsafe { io_data.cast::<u32>().read() } != 2 {
        return PARAM_ERR;
    }
    // SAFETY: The synchronous caller owns the aligned timestamp and scratch.
    unsafe {
        if (*scratch).valid_frames != frames
            || (*in_time_stamp).flags & AUDIO_TIME_STAMP_SAMPLE_TIME_VALID == 0
            || !(*in_time_stamp).sample_time.is_finite()
            || (*in_time_stamp).sample_time != (*scratch).sample_time
        {
            return PARAM_ERR;
        }
    }
    let bytes = frames * size_of::<f32>();
    // SAFETY: The count and alignment above establish two complete C descriptors.
    let descriptors = unsafe { (&raw const (*io_data).buffers).read() };
    for buf in descriptors {
        let dst = buf.data.cast::<f32>();
        if buf.number_channels != 1
            || dst.is_null()
            || !dst.is_aligned()
            || (buf.data_byte_size as usize) < bytes
            || dst.addr().checked_add(bytes).is_none()
            || overlaps(
                dst.addr(),
                bytes,
                scratch.addr(),
                size_of::<AuInputScratch>(),
            )
            || overlaps(
                dst.addr(),
                bytes,
                io_data.addr(),
                size_of::<AudioBufferList2>(),
            )
            || overlaps(
                dst.addr(),
                bytes,
                in_time_stamp.addr(),
                size_of::<AudioTimeStamp>(),
            )
        {
            return PARAM_ERR;
        }
    }
    let [left, right] = descriptors.map(|buf| buf.data.cast::<f32>());
    if overlaps(left.addr(), bytes, right.addr(), bytes) {
        return PARAM_ERR;
    }
    // SAFETY: Both mono destinations were checked before the first write. Each
    // covers the entire pull and is disjoint from the source, metadata and peer.
    unsafe {
        ptr::copy_nonoverlapping((&raw const (*scratch).left).cast::<f32>(), left, frames);
        ptr::copy_nonoverlapping((&raw const (*scratch).right).cast::<f32>(), right, frames);
        (*io_data).buffers[0].data_byte_size = bytes as u32;
        (*io_data).buffers[1].data_byte_size = bytes as u32;
        (*scratch).valid_frames = 0;
    }
    0
}

/// The native instance. It outlives both the audio side and the window.
struct Unit {
    raw: AudioUnit,
    /// Reported delay in samples at the prepared rate.
    latency: AtomicU32,
}

// SAFETY: The AudioUnit API allows property calls on the main thread while
// another thread renders. Rendering itself needs `&mut AudioUnitProcessor`.
unsafe impl Send for Unit {}
// SAFETY: See above.
unsafe impl Sync for Unit {}

impl Drop for Unit {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `AudioComponentInstanceNew`. No owner is left.
        unsafe {
            let _ = AudioComponentInstanceDispose(self.raw);
        }
    }
}

impl Unit {
    /// Reads the delay again. Returns whether it changed.
    fn refresh_latency(&self, sample_rate: f64) -> bool {
        let mut seconds = 0.0_f64;
        let mut size = size_of::<f64>() as u32;
        // SAFETY: The unit is live, and `seconds` matches the property's `f64`.
        let status = unsafe {
            AudioUnitGetProperty(
                self.raw,
                AU_PROP_LATENCY,
                AU_SCOPE_GLOBAL,
                0,
                (&mut seconds as *mut f64).cast::<c_void>(),
                &mut size,
            )
        };
        let samples = if status == 0 && seconds.is_finite() && seconds >= 0.0 {
            (seconds * sample_rate).round() as u32
        } else {
            0
        };
        self.latency.swap(samples, Ordering::AcqRel) != samples
    }

    fn state(&self) -> Result<PluginState, PluginError> {
        let mut list: *const c_void = ptr::null();
        let mut size = size_of::<*const c_void>() as u32;
        // SAFETY: The unit is live. The property hands over a retained property
        // list, which is released after it has been copied into bytes.
        unsafe {
            let status = AudioUnitGetProperty(
                self.raw,
                AU_PROP_CLASS_INFO,
                AU_SCOPE_GLOBAL,
                0,
                (&mut list as *mut *const c_void).cast::<c_void>(),
                &mut size,
            );
            check_os_status("AudioUnitGetProperty(ClassInfo)", status)?;
            if list.is_null() {
                return Ok(PluginState::default());
            }
            let data = propertylist::create_data(list, kCFPropertyListBinaryFormat_v1_0);
            CFRelease(list);
            let data = data.map_err(|err| PluginError::InvalidState(err.to_string()))?;
            Ok(PluginState {
                component: data.bytes().to_vec(),
                controller: Vec::new(),
            })
        }
    }

    fn restore(&self, state: &PluginState) -> Result<(), PluginError> {
        if state.component.is_empty() {
            return Ok(());
        }
        let data = CFData::from_buffer(&state.component);
        let (list, _) = propertylist::create_with_data(data, kCFPropertyListImmutable)
            .map_err(|err| PluginError::InvalidState(err.to_string()))?;
        // SAFETY: The unit is live and copies or retains the list during the call.
        let status = unsafe {
            let status = AudioUnitSetProperty(
                self.raw,
                AU_PROP_CLASS_INFO,
                AU_SCOPE_GLOBAL,
                0,
                (&list as *const *const c_void).cast::<c_void>(),
                size_of::<*const c_void>() as u32,
            );
            CFRelease(list);
            status
        };
        check_os_status("AudioUnitSetProperty(ClassInfo)", status)
    }
}

/// Bundle path and class name of the unit's view factory.
///
/// # Safety
///
/// `unit` must be live.
pub(crate) unsafe fn cocoa_view_class(unit: AudioUnit) -> Option<(PathBuf, String)> {
    let mut size = 0;
    let mut writable = 0;
    // SAFETY: The unit is live. The property is one URL and at least one class
    // name, all retained for the caller. The buffer holds the reported size.
    unsafe {
        let status = AudioUnitGetPropertyInfo(
            unit,
            AU_PROP_COCOA_UI,
            AU_SCOPE_GLOBAL,
            0,
            &mut size,
            &mut writable,
        );
        let words = size as usize / size_of::<*const c_void>();
        if status != 0 || size as usize != words * size_of::<*const c_void>() {
            return None;
        }
        if !(2..=64).contains(&words) {
            return None;
        }
        let mut values = vec![ptr::null::<c_void>(); words];
        let status = AudioUnitGetProperty(
            unit,
            AU_PROP_COCOA_UI,
            AU_SCOPE_GLOBAL,
            0,
            values.as_mut_ptr().cast::<c_void>(),
            &mut size,
        );
        if status != 0 {
            return None;
        }
        for extra in &values[2..] {
            if !extra.is_null() {
                CFRelease(*extra);
            }
        }
        let url = (!values[0].is_null())
            .then(|| CFURL::wrap_under_create_rule(values[0].cast()));
        let class = (!values[1].is_null()).then(|| cf_string_to_rust_and_release(values[1]));
        Some((url?.to_path()?, class?)).filter(|(_, class)| !class.is_empty())
    }
}

/// Main-thread controls of one loaded AudioUnit.
pub struct AudioUnitHandle {
    // Closed before the unit goes away.
    editor: RefCell<Option<AuEditor>>,
    unit: Arc<Unit>,
    title: String,
    sample_rate: f64,
}

impl AudioUnitHandle {
    /// Every unit has at least the system's list of parameters.
    #[must_use]
    pub fn has_editor(&self) -> bool {
        true
    }

    /// Shows the unit's own view, or the system's list of its parameters.
    pub fn open(&self) -> Result<(), PluginError> {
        if self.poll() {
            return Ok(());
        }
        // SAFETY: This handle owns the unit and drops the editor first.
        let editor = unsafe { AuEditor::open(self.unit.raw, &self.title) }?;
        self.editor.replace(Some(editor));
        Ok(())
    }

    /// Follows the open window. Returns false once it is closed.
    pub fn poll(&self) -> bool {
        // Never hold the borrow across AppKit calls, which could re-enter the host.
        let Some(mut editor) = self.editor.take() else {
            return false;
        };
        let open = editor.poll();
        if open {
            self.editor.replace(Some(editor));
        }
        open
    }

    /// Closes the window. The sound goes on.
    pub fn close(&self) {
        drop(self.editor.take());
    }

    /// Delay in samples that the unit last reported.
    #[must_use]
    pub fn latency_samples(&self) -> u32 {
        self.unit.latency.load(Ordering::Acquire)
    }

    /// Asks for the delay again. Returns whether it changed.
    pub fn refresh_latency(&self) -> bool {
        self.unit.refresh_latency(self.sample_rate)
    }

    /// Copies the current settings while the unit keeps playing.
    pub fn state(&self) -> Result<PluginState, PluginError> {
        self.unit.state()
    }
}

/// Sample-accurate macOS AudioUnit v2 (`aumu` / `aufx`) processor wrapping `AudioToolbox`.
pub struct AudioUnitProcessor {
    name: String,
    component_desc: AuComponentDesc,
    category: PluginCategory,
    unit: Arc<Unit>,
    initialized: bool,
    sample_rate: f64,
    max_block_frames: usize,
    sample_time_cursor: f64,
    /// Per `docs/architecture.md` §6.4: emit `CC88` prefix before `NoteOn` for 14-bit AU instruments.
    send_au_cc88: bool,
    has_cocoa_ui: bool,
    input_scratch: Box<UnsafeCell<AuInputScratch>>,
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

        let unit = Arc::new(Unit {
            raw: unit,
            latency: AtomicU32::new(0),
        });
        let mut cocoa_size: u32 = 0;
        let mut writable: u8 = 0;
        // SAFETY: Querying `kAudioUnitProperty_CocoaUI` property info on a valid `AudioUnit`.
        let has_cocoa_ui = unsafe {
            AudioUnitGetPropertyInfo(
                unit.raw,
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
            sample_time_cursor: 0.0,
            send_au_cc88: true,
            has_cocoa_ui,
            input_scratch: Box::new(UnsafeCell::new(AuInputScratch::new())),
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

    /// Applies settings that [`AudioUnitHandle::state`] copied before. Call it
    /// before `prepare`.
    pub fn restore(&mut self, state: &PluginState) -> Result<(), PluginError> {
        self.unit.restore(state)
    }

    /// Main-thread controls. Take them after `prepare` has set the sample rate.
    #[must_use]
    pub fn handle(&self) -> AudioUnitHandle {
        AudioUnitHandle {
            editor: RefCell::new(None),
            unit: Arc::clone(&self.unit),
            title: format!("{} — midiseokey", self.name),
            sample_rate: self.sample_rate,
        }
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
                self.unit.raw,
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
                        self.unit.raw,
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
        if self.initialized {
            // SAFETY: Rendering has ended with this exclusive owner. The unit is
            // disposed of once its handle is gone too.
            unsafe {
                let _ = AudioUnitUninitialize(self.unit.raw);
            }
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
                let _ = AudioUnitUninitialize(self.unit.raw);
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
                self.unit.raw,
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
                    self.unit.raw,
                    AU_PROP_STREAM_FORMAT,
                    AU_SCOPE_INPUT,
                    0,
                    (&asbd as *const AudioStreamBasicDescription).cast::<c_void>(),
                    size_of::<AudioStreamBasicDescription>() as u32,
                );
                let cb = AuRenderCallbackStruct {
                    input_proc: Some(au_effect_input_callback),
                    input_proc_ref_con: self.input_scratch.get().cast::<c_void>(),
                };
                let s2 = AudioUnitSetProperty(
                    self.unit.raw,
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
                self.unit.raw,
                AU_PROP_MAX_FRAMES_PER_SLICE,
                AU_SCOPE_GLOBAL,
                0,
                (&max_frames_u32 as *const u32).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        check_os_status("AudioUnitSetProperty(MaximumFramesPerSlice)", max_status)?;

        // SAFETY: All required properties are configured; initialize the AudioUnit.
        let init_status = unsafe { AudioUnitInitialize(self.unit.raw) };
        check_os_status("AudioUnitInitialize", init_status)?;
        self.initialized = true;
        self.sample_time_cursor = 0.0;
        self.unit.refresh_latency(sample_rate);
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
            let scratch = self.input_scratch.get_mut();
            scratch.left[..frames].copy_from_slice(&left[..frames]);
            scratch.right[..frames].copy_from_slice(&right[..frames]);
            scratch.valid_frames = frames;
            scratch.sample_time = self.sample_time_cursor;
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
                self.unit.raw,
                &mut action_flags,
                &ts,
                0,
                frames as u32,
                &mut abl,
            )
        };
        self.input_scratch.get_mut().valid_frames = 0;
        if status != 0 {
            left[..frames].fill(0.0);
            right[..frames].fill(0.0);
        }
        self.sample_time_cursor += frames as f64;
    }

    fn reset(&mut self) {
        // Called on the audio thread. Avoid AudioUnitReset and its unbounded DSP work.
        if self.initialized && self.category == PluginCategory::Instrument {
            for channel in 0..16 {
                for cc in [CC_SUSTAIN, CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF] {
                    self.send_midi_event(0xB0 | channel, cc, 0, 0);
                }
            }
        }
    }

    fn latency_samples(&self) -> u32 {
        self.unit.latency.load(Ordering::Acquire)
    }

    fn set_parameter(&mut self, param_id: u32, normalized_value: f64) {
        if !self.unit.raw.is_null() {
            // SAFETY: `self.unit` is a valid `AudioUnit` instance.
            unsafe {
                let _ = AudioUnitSetParameter(
                    self.unit.raw,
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
    fn effect_input_rejects_malformed_lists_and_split_pulls_before_writing() {
        let mut scratch = AuInputScratch::new();
        scratch.valid_frames = 4;
        scratch.sample_time = 512.0;
        scratch.left[..4].fill(1.0);
        scratch.right[..4].fill(2.0);
        let mut left = [0.0_f32; 5];
        let mut right = [0.0_f32; 5];
        let timestamp = AudioTimeStamp {
            sample_time: 512.0,
            flags: AUDIO_TIME_STAMP_SAMPLE_TIME_VALID,
            ..Default::default()
        };
        let mut list = AudioBufferList2 {
            number_buffers: 2,
            buffers: [left.as_mut_ptr(), right.as_mut_ptr()].map(|data| AudioBufferRaw {
                number_channels: 1,
                data_byte_size: 20,
                data: data.cast(),
            }),
        };
        let context = (&raw mut scratch).cast::<c_void>();
        // SAFETY: Valid inputs point into the stack objects above. Null, misaligned and
        // short inputs exercise checks that must precede any corresponding dereference.
        let pull = |ctx, ts, bus, frames, data| unsafe {
            au_effect_input_callback(ctx, ptr::null_mut(), ts, bus, frames, data)
        };
        let invalid = |data| {
            assert_eq!(pull(context, &timestamp, 0, 4, data), PARAM_ERR);
        };
        invalid(ptr::null_mut());
        invalid((&raw mut list).wrapping_byte_add(1));
        // No descriptor storage exists. Even a reference to AudioBufferList2 would be invalid.
        for count in [0_u64, 1, 3] {
            let mut header = count;
            invalid((&raw mut header).cast());
        }
        for ctx in [ptr::null_mut(), context.wrapping_byte_add(1)] {
            assert_eq!(pull(ctx, &timestamp, 0, 4, &mut list), PARAM_ERR);
        }
        for frames in [0, 2, 5, MAX_PLUGIN_BLOCK_FRAMES as u32 + 1, u32::MAX] {
            assert_eq!(pull(context, &timestamp, 0, frames, &mut list), PARAM_ERR);
        }
        assert_eq!(pull(context, &timestamp, 1, 4, &mut list), PARAM_ERR);
        assert_eq!(pull(context, ptr::null(), 0, 4, &mut list), PARAM_ERR);
        for ts in [
            AudioTimeStamp {
                sample_time: 514.0,
                ..timestamp
            },
            AudioTimeStamp {
                flags: 0,
                ..timestamp
            },
            AudioTimeStamp {
                sample_time: f64::NAN,
                ..timestamp
            },
        ] {
            assert_eq!(pull(context, &ts, 0, 4, &mut list), PARAM_ERR);
        }
        for index in 0..2 {
            let buf = list.buffers[index];
            for bad in [
                AudioBufferRaw {
                    number_channels: 2,
                    ..buf
                },
                AudioBufferRaw {
                    data_byte_size: 15,
                    ..buf
                },
                AudioBufferRaw {
                    data: ptr::null_mut(),
                    ..buf
                },
                AudioBufferRaw {
                    data: buf.data.wrapping_byte_add(1),
                    ..buf
                },
                AudioBufferRaw {
                    data: list.buffers[1 - index].data,
                    ..buf
                },
                AudioBufferRaw {
                    data: context,
                    ..buf
                },
            ] {
                let mut malformed = list;
                malformed.buffers[index] = bad;
                invalid(&mut malformed);
                assert_eq!(malformed.buffers[1 - index].data_byte_size, 20);
            }
        }
        assert_eq!(left, [0.0; 5]);
        assert_eq!(right, [0.0; 5]);
        assert_eq!(pull(context, &timestamp, 0, 4, &mut list), 0);
        assert_eq!(left, [1.0, 1.0, 1.0, 1.0, 0.0]);
        assert_eq!(right, [2.0, 2.0, 2.0, 2.0, 0.0]);
        assert_eq!(list.buffers.map(|buf| buf.data_byte_size), [16, 16]);
        invalid(&mut list);
    }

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
    fn settings_return_to_a_new_unit_and_its_delay_follows() -> Result<(), PluginError> {
        let open = |state: Option<&PluginState>| -> Result<_, PluginError> {
            let mut unit = AudioUnitProcessor::open_uid("aufx:dely:appl")?;
            if let Some(state) = state {
                unit.restore(state)?;
            }
            unit.prepare(48_000.0, 512)?;
            Ok(unit)
        };
        let parameter = |unit: &AudioUnitProcessor| {
            let mut value = 0.0_f32;
            // SAFETY: Reads one parameter of a live unit into a matching f32.
            let status = unsafe { AudioUnitGetParameter(unit.unit.raw, 1, 0, 0, &mut value) };
            (status, value)
        };
        let mut unit = open(None)?;
        let default = parameter(&unit).1;
        // Delay time in seconds.
        unit.set_parameter(1, 0.25);
        assert_ne!(default, 0.25);
        let handle = unit.handle();
        let state = handle.state()?;
        assert!(state.component.starts_with(b"bplist00"));
        assert_eq!(parameter(&open(Some(&state))?), (0, 0.25));
        // The handle keeps the unit alive after its audio side is gone.
        drop(unit);
        assert!(!handle.state()?.component.is_empty());
        assert!(!handle.refresh_latency());
        let broken = PluginState {
            component: b"no list".to_vec(),
            controller: Vec::new(),
        };
        assert!(open(Some(&broken)).is_err());
        Ok(())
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

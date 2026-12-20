//! VST3 instrument lifetime and audio-thread processing.
#![allow(unsafe_code)] // Native COM calls and SDK buffer layouts are isolated in this adapter.

use crate::vst3_editor::NativeEditor;
use crate::vst3_events::{BlockEvents, BlockOutputs};
use crate::vst3_scan::native::{
    Initialized, Module, ScannerHost, check, class_uid, create_instance, initialize,
};
use crate::{
    DEFAULT_VST3_PARAM_QUEUE_CAPACITY, PluginCategory, PluginDescriptor, PluginError, PluginFormat,
    ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent, Vst3AudioParamEndpoint,
    Vst3MidiMappingCache, Vst3UiParamEndpoint, create_vst3_param_bridge, path_mtime_unix_secs,
    validate_prepare_params,
};
use std::cell::RefCell;
use std::ptr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use vst3::{Class, ComPtr, ComRef, ComWrapper, Steinberg::Vst::*, Steinberg::*};

const INPUT: BusDirection = BusDirections_::kInput as _;
const OUTPUT: BusDirection = BusDirections_::kOutput as _;
const AUDIO: MediaType = MediaTypes_::kAudio as _;
const EVENT: MediaType = MediaTypes_::kEvent as _;
const F32: i32 = SymbolicSampleSizes_::kSample32 as _;
const REALTIME: i32 = ProcessModes_::kRealtime as _;

fn error(reason: &str) -> PluginError {
    PluginError::Vst3Host(reason.to_owned())
}

struct Handler {
    ui: Mutex<Vst3UiParamEndpoint>,
    latency_changed: AtomicBool,
}

impl Class for Handler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for Handler {
    unsafe fn beginEdit(&self, _: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn endEdit(&self, _: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn performEdit(&self, id: ParamID, value: f64) -> tresult {
        if value.is_finite()
            && self
                .ui
                .try_lock()
                .is_ok_and(|mut ui| ui.perform_edit(id, value))
        {
            kResultOk
        } else {
            kResultFalse
        }
    }
    unsafe fn restartComponent(&self, flags: i32) -> tresult {
        if flags & RestartFlags_::kLatencyChanged != 0 {
            self.latency_changed.store(true, Ordering::Release);
        }
        if let Ok(ui) = self.ui.try_lock() {
            ui.notify_restart_component(flags as u32);
        }
        kResultOk
    }
}

#[derive(Default)]
struct Signals {
    latency: AtomicU32,
    retired: AtomicBool,
    processing: AtomicBool,
}

// Only the opening thread owns COM references. Field order releases both
// controllers and the component before the factory, host and native module.
struct Instance {
    active: bool,
    editor: Option<NativeEditor>,
    feedback: Vec<crate::Vst3ParamEdit>,
    connections: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    _controller_guard: Option<Initialized>,
    controller: Option<ComPtr<IEditController>>,
    _component_guard: Initialized,
    processor: ComPtr<IAudioProcessor>,
    component: ComPtr<IComponent>,
    handler: ComWrapper<Handler>,
    _factory: ComPtr<IPluginFactory>,
    _host: ComWrapper<ScannerHost>,
    _module: Module,
    signals: Arc<Signals>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        drop(self.editor.take());
        // SAFETY: All references remain alive, and the audio endpoint has
        // retired or setup failed before ownership was published.
        unsafe {
            if self.signals.processing.load(Ordering::Acquire) {
                self.processor.setProcessing(0);
            }
            if self.active {
                self.component.setActive(0);
            }
            if let Some((a, b)) = self.connections.take() {
                b.disconnect(a.as_ptr());
                a.disconnect(b.as_ptr());
            }
            if let Some(controller) = &self.controller {
                controller.setComponentHandler(ptr::null_mut());
            }
        }
    }
}

struct Resident(Option<Instance>);

impl Drop for Resident {
    fn drop(&mut self) {
        // If the owner thread exits before a device callback stops, unloading
        // the module would invalidate native code still executing on that device.
        if let Some(instance) = self.0.take()
            && !instance.signals.retired.load(Ordering::Acquire)
        {
            std::mem::forget(instance);
        }
    }
}

thread_local! {
    static INSTANCES: RefCell<Vec<Resident>> = const { RefCell::new(Vec::new()) };
}

/// Runs on the same UI thread as [`Vst3Instrument::open`]. Poll from the
/// maintenance timer and once more after closing the audio stream.
/// Returns whether the instrument slot should refresh its cached latency.
pub fn service_vst3_instances() -> bool {
    let mut changed = false;
    INSTANCES.with(|registry| {
        // Never hold a RefCell borrow across native code that could re-enter the host.
        let mut instances = registry.take();
        instances.retain_mut(|entry| {
            let Some(instance) = &mut entry.0 else {
                return false;
            };
            if instance.signals.retired.load(Ordering::Acquire) {
                return false;
            }
            instance.sync_parameters();
            if instance
                .handler
                .latency_changed
                .swap(false, Ordering::AcqRel)
            {
                // SAFETY: VST3 queries latency on the UI thread after a restart notification.
                let latency = unsafe { instance.processor.getLatencySamples() };
                changed |= instance.signals.latency.swap(latency, Ordering::AcqRel) != latency;
            }
            true
        });
        instances.append(&mut registry.borrow_mut());
        registry.replace(instances);
    });
    changed
}

fn find_class(factory: &ComPtr<IPluginFactory>, uid: &str) -> Result<TUID, PluginError> {
    // SAFETY: The factory is live. Every output struct has the SDK layout.
    unsafe {
        let count = factory.countClasses();
        if !(1..=4096).contains(&count) {
            return Err(error("invalid factory class count"));
        }
        for i in 0..count {
            let mut info: PClassInfo = std::mem::zeroed();
            check(factory.getClassInfo(i, &mut info), "getClassInfo")?;
            if class_uid(info.cid) == uid {
                return Ok(info.cid);
            }
        }
    }
    Err(error("scanned class missing, scan VST3 again"))
}

fn midi_mappings(controller: &ComPtr<IEditController>) -> Vst3MidiMappingCache {
    let mut cache = Vst3MidiMappingCache::new();
    let Some(mapping) = controller.cast::<IMidiMapping>() else {
        return cache;
    };
    for channel in 0..16_u8 {
        for number in 0..=129_i16 {
            let mut id = kNoParamId;
            // SAFETY: Event bus 0 is present and id is a writable SDK ParamID.
            let result = unsafe {
                mapping.getMidiControllerAssignment(0, i16::from(channel), number, &mut id)
            };
            if result == kResultOk && id != kNoParamId {
                match number {
                    128 => cache.set_aftertouch_param(channel, id),
                    129 => cache.set_pitch_bend_param(channel, id),
                    _ => cache.set_cc_param(channel, number as u8, id),
                }
            }
        }
    }
    cache
}

impl Instance {
    fn sync_parameters(&mut self) {
        let Some(controller) = &self.controller else {
            return;
        };
        self.feedback.clear();
        if let Ok(mut ui) = self.handler.ui.try_lock() {
            ui.drain_audio_updates(&mut self.feedback);
        }
        // Never hold the endpoint lock while entering vendor code. A controller
        // may immediately call performEdit from setParamNormalized.
        for edit in &self.feedback {
            // SAFETY: The controller stays initialized on this UI thread.
            unsafe {
                controller.setParamNormalized(edit.param_id, edit.normalized_value);
            }
        }
    }

    fn open(desc: &PluginDescriptor, ui: Vst3UiParamEndpoint) -> Result<Self, PluginError> {
        if desc.format != PluginFormat::Vst3 || desc.category != PluginCategory::Instrument {
            return Err(error("select a VST3 instrument"));
        }
        let path = desc
            .bundle_path
            .as_deref()
            .ok_or_else(|| error("missing bundle path"))?;
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("vst3"))
            || desc.mtime_unix_secs == 0
            || path_mtime_unix_secs(path) != desc.mtime_unix_secs
        {
            return Err(error("bundle changed, scan VST3 again"));
        }
        let module = Module::load(path)?;
        let host = ComWrapper::new(ScannerHost);
        let context = host
            .as_com_ref::<IHostApplication>()
            .ok_or_else(|| error("host unavailable"))?
            .upcast::<FUnknown>()
            .as_ptr();
        // SAFETY: The module and context outlive all objects created here.
        unsafe {
            let factory = module.factory()?;
            if let Some(factory3) = factory.cast::<IPluginFactory3>() {
                factory3.setHostContext(context);
            }
            let cid = find_class(&factory, &desc.uid)?;
            let component = create_instance::<IComponent>(&factory, &cid)?;
            let processor = component
                .cast::<IAudioProcessor>()
                .ok_or_else(|| error("missing audio processor"))?;
            let component_guard = initialize(component.clone().upcast(), context)?;
            let mut controller_guard = None;
            let controller = if let Some(c) = component.cast::<IEditController>() {
                Some(c)
            } else {
                let mut id = [0; 16];
                if component.getControllerClassId(&mut id) == kResultOk && id != [0; 16] {
                    let c = create_instance::<IEditController>(&factory, &id)?;
                    controller_guard = Some(initialize(c.clone().upcast(), context)?);
                    Some(c)
                } else {
                    None
                }
            };
            let handler = ComWrapper::new(Handler {
                ui: Mutex::new(ui),
                latency_changed: AtomicBool::new(false),
            });
            let mut connections = None;
            if let Some(c) = &controller {
                let callback = handler
                    .as_com_ref::<IComponentHandler>()
                    .ok_or_else(|| error("handler unavailable"))?;
                c.setComponentHandler(callback.as_ptr());
                if controller_guard.is_some()
                    && let (Some(a), Some(b)) = (
                        component.cast::<IConnectionPoint>(),
                        c.cast::<IConnectionPoint>(),
                    )
                    && a.connect(b.as_ptr()) == kResultOk
                {
                    if b.connect(a.as_ptr()) == kResultOk {
                        connections = Some((a, b));
                    } else {
                        a.disconnect(b.as_ptr());
                    }
                }
                // Some instruments decline initial state transfer. Keep their
                // controller usable and let the plug-in supply its own defaults.
                if controller_guard.is_some()
                    && let Err(err) = crate::vst3_stream::sync_controller(&component, c)
                {
                    eprintln!("{} controller state sync: {err}", desc.name);
                }
            }
            Ok(Self {
                active: false,
                editor: None,
                feedback: Vec::with_capacity(DEFAULT_VST3_PARAM_QUEUE_CAPACITY),
                connections,
                _controller_guard: controller_guard,
                controller,
                _component_guard: component_guard,
                processor,
                component,
                handler,
                _factory: factory,
                _host: host,
                _module: module,
                signals: Arc::default(),
            })
        }
    }
}

// Inactive buses keep their bus index and channel layout. Some instruments
// write to those buses anyway, so provide real, independent scratch channels.
struct Buses {
    buffers: Vec<AudioBusBuffers>,
    channels: Vec<Box<[f32]>>,
    pointers: Vec<*mut f32>,
    main: Option<(usize, usize)>,
}

impl Buses {
    fn new(
        component: &ComPtr<IComponent>,
        direction: BusDirection,
        frames: usize,
    ) -> Result<Self, PluginError> {
        // SAFETY: The initialized component owns the queried buses. Every channel
        // has an independent allocation which is never resized after setup.
        unsafe {
            let count = component.getBusCount(AUDIO, direction);
            if !(0..=256).contains(&count) {
                return Err(error("invalid audio bus count"));
            }
            let mut buses = Self {
                buffers: Vec::new(),
                channels: Vec::new(),
                pointers: Vec::new(),
                main: None,
            };
            for index in 0..count {
                let mut info: BusInfo = std::mem::zeroed();
                check(
                    component.getBusInfo(AUDIO, direction, index, &mut info),
                    "getBusInfo",
                )?;
                if !(1..=64).contains(&info.channelCount)
                    || buses.channels.len() + info.channelCount as usize > 1024
                {
                    return Err(error("unsupported audio channel count"));
                }
                let main = direction == OUTPUT
                    && buses.main.is_none()
                    && info.busType == BusTypes_::kMain as BusType;
                let result = component.activateBus(AUDIO, direction, index, u8::from(main));
                if main {
                    check(result, "activate main output")?;
                    buses.main = Some((buses.channels.len(), info.channelCount as usize));
                }
                buses.buffers.push(AudioBusBuffers {
                    numChannels: info.channelCount,
                    silenceFlags: 0,
                    __field0: AudioBusBuffers__type0 {
                        channelBuffers32: ptr::null_mut(),
                    },
                });
                for _ in 0..info.channelCount {
                    let mut samples = vec![0.0; frames].into_boxed_slice();
                    buses.pointers.push(samples.as_mut_ptr());
                    buses.channels.push(samples);
                }
            }
            Ok(buses)
        }
    }

    fn clear(&mut self, frames: usize, input: bool) -> *mut AudioBusBuffers {
        if self.buffers.is_empty() {
            return ptr::null_mut();
        }
        for (channel, pointer) in self.channels.iter_mut().zip(&mut self.pointers) {
            channel[..frames].fill(0.0);
            *pointer = channel.as_mut_ptr();
        }
        let mut start = 0;
        for bus in &mut self.buffers {
            bus.silenceFlags = if input { u64::MAX } else { 0 };
            bus.__field0.channelBuffers32 = self.pointers[start..].as_mut_ptr();
            start += bus.numChannels as usize;
        }
        self.buffers.as_mut_ptr()
    }
}

// The SDK bindings use signed enum constants on Windows and unsigned
// constants on macOS. ProcessContext.state is always an unsigned bitfield.
fn state_bits(flags: ProcessContext_::StatesAndFlags) -> u32 {
    u32::from_ne_bytes(flags.to_ne_bytes())
}

fn process_context(t: &ProcessTransportContext) -> ProcessContext {
    use ProcessContext_::StatesAndFlags_ as flags;
    let mut state = flags::kTempoValid | flags::kTimeSigValid | flags::kContTimeValid;
    if t.is_playing {
        state |= flags::kPlaying;
    }
    if t.song_beats.is_some() {
        state |= flags::kProjectTimeMusicValid;
    }
    ProcessContext {
        state: state_bits(state),
        sampleRate: t.sample_rate,
        tempo: t.tempo_bpm,
        projectTimeSamples: t.project_time_samples,
        continousTimeSamples: t.continuous_time_samples,
        projectTimeMusic: t.song_beats.unwrap_or_default(),
        timeSigNumerator: i32::from(t.time_sig_numerator),
        timeSigDenominator: i32::from(t.time_sig_denominator),
        // SAFETY: Remaining SDK fields are plain numbers with validity flags unset.
        ..unsafe { std::mem::zeroed() }
    }
}

/// A verified VST3 instrument prepared for a single real-time audio endpoint.
/// Create it on the UI thread and call [`service_vst3_instances`] there periodically.
pub struct Vst3Instrument {
    name: String,
    has_controller: bool,
    processor: *mut IAudioProcessor,
    signals: Arc<Signals>,
    inputs: Buses,
    outputs: Buses,
    setup: ProcessSetup,
    events: BlockEvents,
    feedback: BlockOutputs,
    mapping: Box<Vst3MidiMappingCache>,
    edits: Vst3AudioParamEndpoint,
    gui: Box<[SampleAccurateEvent]>,
}

// SAFETY: Only this endpoint calls process/setProcessing, via exclusive &mut
// access. COM references stay on the UI thread until retirement. The other
// pointers refer to stable, owned audio allocations only used in process().
unsafe impl Send for Vst3Instrument {}

/// Main-thread controls for the specific loaded instrument. A handle never
/// retains native plug-in code and cannot target a replacement instance.
pub struct Vst3EditorHandle {
    signals: Arc<Signals>,
    title: String,
}

impl Vst3EditorHandle {
    fn with_instance<T>(&self, f: impl FnOnce(&mut Instance) -> T) -> Option<T> {
        INSTANCES.with(|registry| {
            // Release the registry borrow before sending AppKit/Win32 messages.
            let mut entry = {
                let mut instances = registry.borrow_mut();
                let index = instances.iter().position(|entry| {
                    entry
                        .0
                        .as_ref()
                        .is_some_and(|i| Arc::ptr_eq(&i.signals, &self.signals))
                })?;
                instances.swap_remove(index)
            };
            let result = entry.0.as_mut().map(f);
            registry.borrow_mut().push(entry);
            result
        })
    }

    /// Shows the controller's native editor without creating another instrument.
    pub fn open(&self) -> Result<(), PluginError> {
        self.with_instance(|instance| {
            if instance.signals.retired.load(Ordering::Acquire) {
                return Err(error("instrument has retired"));
            }
            if instance.editor.as_mut().is_some_and(NativeEditor::poll) {
                return Ok(());
            }
            drop(instance.editor.take());
            instance.sync_parameters();
            let controller = instance
                .controller
                .as_ref()
                .ok_or_else(|| error("no edit controller"))?;
            instance.editor = Some(NativeEditor::open(controller, &self.title)?);
            Ok(())
        })
        .unwrap_or_else(|| Err(error("editor unavailable on this thread")))
    }

    /// Applies processor feedback and tracks native close and focus changes.
    /// Returns true while the window remains open.
    pub fn poll(&self) -> bool {
        self.with_instance(|instance| {
            if instance.signals.retired.load(Ordering::Acquire)
                || !instance.editor.as_mut().is_some_and(NativeEditor::poll)
            {
                drop(instance.editor.take());
                return false;
            }
            instance.sync_parameters();
            true
        })
        .unwrap_or(false)
    }

    /// Detaches the editor and leaves the audio processor running.
    pub fn close(&self) {
        self.with_instance(|instance| drop(instance.editor.take()));
    }
}

impl Vst3Instrument {
    /// Save this handle on the UI thread before moving the instrument to audio.
    #[must_use]
    pub fn editor_handle(&self) -> Option<Vst3EditorHandle> {
        // The isolated scanner may run without a window server or an active
        // component. Only the connected controller can answer createView reliably.
        self.has_controller.then(|| Vst3EditorHandle {
            signals: Arc::clone(&self.signals),
            title: format!("{} — midiseokey", self.name),
        })
    }

    /// Opens the exact class identified by a successful quarantine scan.
    pub fn open(
        desc: &PluginDescriptor,
        sample_rate: u32,
        max_block_frames: usize,
    ) -> Result<Self, PluginError> {
        #[cfg(target_os = "macos")]
        if objc2::MainThreadMarker::new().is_none() {
            return Err(error("open VST3 instruments on the main thread"));
        }
        validate_prepare_params(f64::from(sample_rate), max_block_frames)?;
        let (ui, edits) = create_vst3_param_bridge(DEFAULT_VST3_PARAM_QUEUE_CAPACITY);
        let mut instance = Instance::open(desc, ui)?;
        let mut setup = ProcessSetup {
            processMode: REALTIME,
            symbolicSampleSize: F32,
            maxSamplesPerBlock: max_block_frames as i32,
            sampleRate: f64::from(sample_rate),
        };
        // SAFETY: All calls occur during setup on the owner thread. Use the
        // instrument's native default arrangements and activate its first main output.
        let (inputs, outputs) = unsafe {
            check(
                instance.processor.canProcessSampleSize(F32),
                "32-bit audio support",
            )?;
            let events = instance.component.getBusCount(EVENT, INPUT);
            if !(1..=256).contains(&events) {
                return Err(error("no usable event input bus"));
            }
            check(
                instance.processor.setupProcessing(&mut setup),
                "setupProcessing",
            )?;
            let inputs = Buses::new(&instance.component, INPUT, max_block_frames)?;
            let outputs = Buses::new(&instance.component, OUTPUT, max_block_frames)?;
            if outputs.main.is_none() {
                return Err(error("no main audio output"));
            }
            check(
                instance.component.activateBus(EVENT, INPUT, 0, 1),
                "activate MIDI input",
            )?;
            check(instance.component.setActive(1), "setActive")?;
            instance.active = true;
            instance
                .signals
                .latency
                .store(instance.processor.getLatencySamples(), Ordering::Release);
            (inputs, outputs)
        };
        let mapping = instance
            .controller
            .as_ref()
            .map(midi_mappings)
            .unwrap_or_default();
        let endpoint = Self {
            name: desc.name.clone(),
            has_controller: instance.controller.is_some(),
            processor: instance.processor.as_ptr(),
            signals: instance.signals.clone(),
            inputs,
            outputs,
            setup,
            events: BlockEvents::new(),
            feedback: BlockOutputs::new(),
            mapping: Box::new(mapping),
            edits,
            gui: vec![
                SampleAccurateEvent::control_change(0, 0, 0, 0);
                DEFAULT_VST3_PARAM_QUEUE_CAPACITY
            ]
            .into_boxed_slice(),
        };
        INSTANCES.with(|instances| instances.borrow_mut().push(Resident(Some(instance))));
        Ok(endpoint)
    }
}

impl Drop for Vst3Instrument {
    fn drop(&mut self) {
        self.signals.retired.store(true, Ordering::Release);
    }
}

impl RealtimeAudioProcessor for Vst3Instrument {
    fn name(&self) -> &str {
        &self.name
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn format(&self) -> PluginFormat {
        PluginFormat::Vst3
    }
    fn latency_samples(&self) -> u32 {
        self.signals.latency.load(Ordering::Acquire)
    }

    fn prepare(&mut self, sample_rate: f64, frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, frames)?;
        if sample_rate != self.setup.sampleRate || frames > self.setup.maxSamplesPerBlock as usize {
            return Err(error("reopen VST3 with the new device configuration"));
        }
        Ok(())
    }

    fn reset(&mut self) {
        if self.signals.processing.swap(false, Ordering::AcqRel) {
            // SAFETY: Resident retains the processor until this endpoint retires.
            if let Some(p) = unsafe { ComRef::from_raw(self.processor) } {
                unsafe {
                    p.setProcessing(0);
                }
            }
        }
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        t: &ProcessTransportContext,
    ) {
        left.fill(0.0);
        right.fill(0.0);
        let frames = left.len().min(right.len());
        if frames == 0 || frames > self.setup.maxSamplesPerBlock as usize {
            return;
        }
        let edits = self.edits.drain_gui_edits_into(&mut self.gui);
        if !self
            .events
            .fill(events, &self.mapping, t, &self.gui[..edits])
        {
            self.reset();
            return;
        }
        let mut context = process_context(t);
        let mut data = ProcessData {
            processMode: REALTIME,
            symbolicSampleSize: F32,
            numSamples: frames as i32,
            numInputs: self.inputs.buffers.len() as i32,
            numOutputs: self.outputs.buffers.len() as i32,
            inputs: self.inputs.clear(frames, true),
            outputs: self.outputs.clear(frames, false),
            inputEvents: self.events.event_ptr(),
            inputParameterChanges: self.events.params_ptr(),
            outputEvents: ptr::null_mut(),
            outputParameterChanges: self.feedback.begin(),
            processContext: &mut context,
        };
        // SAFETY: The UI retains the processor until Drop. All channel buffers
        // and event/parameter lists are exclusively lent for this synchronous block.
        unsafe {
            let Some(p) = ComRef::from_raw(self.processor) else {
                return;
            };
            if !self.signals.processing.load(Ordering::Relaxed) {
                let result = p.setProcessing(1);
                if result != kResultOk && result != kNotImplemented {
                    return;
                }
                self.signals.processing.store(true, Ordering::Release);
            }
            if p.process(&mut data) != kResultOk {
                self.reset();
                return;
            }
        }
        self.feedback.finish(&mut self.edits);
        if let Some((main, count)) = self.outputs.main {
            left[..frames].copy_from_slice(&self.outputs.channels[main][..frames]);
            let r = main + usize::from(count > 1);
            right[..frames].copy_from_slice(&self.outputs.channels[r][..frames]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_flags_follow_the_sample_clock_and_tempo_map() {
        use ProcessContext_::StatesAndFlags_ as flags;
        let mut transport = ProcessTransportContext::new(44_100.0);
        let idle = process_context(&transport);
        assert_eq!(
            idle.state & state_bits(flags::kPlaying | flags::kProjectTimeMusicValid),
            0
        );
        transport.is_playing = true;
        transport.project_time_samples = 501;
        transport.continuous_time_samples = 9001;
        transport.song_beats = Some(4.25);
        transport.tempo_bpm = 72.0;
        transport.time_sig_numerator = 3;
        let block = process_context(&transport);
        assert_eq!(block.sampleRate, 44_100.0);
        assert_eq!(block.tempo, 72.0);
        assert_eq!(block.timeSigNumerator, 3);
        assert_eq!(block.projectTimeSamples, 501);
        assert_eq!(block.continousTimeSamples, 9001);
        assert_eq!(block.projectTimeMusic, 4.25);
        for flag in [
            flags::kPlaying,
            flags::kTempoValid,
            flags::kContTimeValid,
            flags::kTimeSigValid,
            flags::kProjectTimeMusicValid,
        ] {
            assert_ne!(block.state & state_bits(flag), 0);
        }
    }

    #[test]
    fn controller_edits_reach_audio_and_latency_refresh_is_signalled() -> Result<(), PluginError> {
        let (ui, mut audio) = create_vst3_param_bridge(16);
        let handler = ComWrapper::new(Handler {
            ui: Mutex::new(ui),
            latency_changed: AtomicBool::new(false),
        });
        let callback = handler
            .as_com_ref::<IComponentHandler>()
            .ok_or_else(|| error("no handler"))?;
        // SAFETY: Exercise the actual SDK vtable while its wrapper is alive.
        unsafe {
            assert_eq!(callback.performEdit(34, 0.625), kResultOk);
            assert_eq!(callback.performEdit(21, f64::NAN), kResultFalse);
            assert_eq!(
                callback.restartComponent(RestartFlags_::kLatencyChanged),
                kResultOk
            );
        }
        let mut edits = [SampleAccurateEvent::control_change(0, 0, 0, 0); 2];
        assert_eq!(audio.drain_gui_edits_into(&mut edits), 1);
        assert_eq!(
            edits[0],
            SampleAccurateEvent::parameter_change(0, 34, 0.625)
        );
        assert!(handler.latency_changed.load(Ordering::Acquire));
        assert!(audio.take_latency_changed());
        Ok(())
    }
}

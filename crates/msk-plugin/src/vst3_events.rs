//! Reusable VST3 event and parameter lists for a single process block.

#![allow(unsafe_code)]

mod held;
mod output_parameters;
pub(crate) use held::{HeldKeys, RELEASE_CAPACITY};
pub(crate) use output_parameters::BlockOutputs;

use std::cell::UnsafeCell;
use std::ops::Range;
use std::ptr;
use std::sync::Arc;

use vst3::Steinberg::Vst::ControllerNumbers_::{kAfterTouch, kCtrlProgramChange, kPitchBend};
use vst3::Steinberg::Vst::Event_::EventTypes_::{
    kLegacyMIDICCOutEvent, kNoteOffEvent, kNoteOnEvent, kPolyPressureEvent,
};
use vst3::Steinberg::Vst::{
    Event, Event__type0, IEventList, IEventListTrait, IParamValueQueue, IParamValueQueueTrait,
    IParameterChanges, IParameterChangesTrait, LegacyMIDICCOutEvent, NoteOffEvent, NoteOnEvent,
    ParamID, ParamValue, PolyPressureEvent, kNoParamId,
};
use vst3::Steinberg::{kInvalidArgument, kNotImplemented, kResultOk, tresult};
use vst3::{Class, ComWrapper};

use crate::processor::{PluginEventKind, ProcessTransportContext, SampleAccurateEvent};
use crate::vst3_bridge::{Vst3MidiMappingCache, Vst3ParamEdit};

// The audio engine supplies at most 1024 MIDI events per block. Allow a separate
// reserve for GUI automation and for the releases after a reset. Queue wrappers
// and point storage are allocated once.
const EVENT_CAPACITY: usize = 1024 + RELEASE_CAPACITY;
const PARAM_CAPACITY: usize = 2048;

struct EventEntry {
    event: Event,
    order: usize,
}

struct ParameterPoint {
    id: ParamID,
    sample_offset: i32,
    value: ParamValue,
    order: usize,
}

struct ParameterRange {
    id: ParamID,
    points: Range<usize>,
}

struct BlockData {
    events: Vec<EventEntry>,
    points: Vec<ParameterPoint>,
    ranges: Vec<ParameterRange>,
}

struct SharedBlock(UnsafeCell<BlockData>);

// SAFETY: The host exclusively fills this storage before process(). All COM
// interfaces only read it, and VST3 process buffers may be accessed only during
// the synchronous call. The owning BlockEvents and COM wrappers keep it alive.
unsafe impl Sync for SharedBlock {}

impl SharedBlock {
    fn read(&self) -> &BlockData {
        // SAFETY: The VST3 host has finished filling the block before exposure to the plugin.
        unsafe { &*self.0.get() }
    }
}

struct ParameterQueue {
    data: Arc<SharedBlock>,
    slot: usize,
}

impl Class for ParameterQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParameterQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.data
            .read()
            .ranges
            .get(self.slot)
            .map_or(kNoParamId, |r| r.id)
    }

    unsafe fn getPointCount(&self) -> i32 {
        self.data
            .read()
            .ranges
            .get(self.slot)
            .map_or(0, |r| r.points.len() as i32)
    }

    unsafe fn getPoint(&self, index: i32, offset: *mut i32, value: *mut ParamValue) -> tresult {
        let data = self.data.read();
        let Some(point) = data
            .ranges
            .get(self.slot)
            .and_then(|range| data.points[range.points.clone()].get(index as usize))
        else {
            return kInvalidArgument;
        };
        if offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: VST3 supplies writable out pointers. Reject null pointers before writing.
        unsafe {
            offset.write(point.sample_offset);
            value.write(point.value);
        }
        kResultOk
    }

    unsafe fn addPoint(&self, _: i32, _: ParamValue, _: *mut i32) -> tresult {
        kNotImplemented
    }
}

struct InputLists {
    queues: Vec<ComWrapper<ParameterQueue>>,
    data: Arc<SharedBlock>,
}

impl Class for InputLists {
    type Interfaces = (IEventList, IParameterChanges);
}

impl IEventListTrait for InputLists {
    unsafe fn getEventCount(&self) -> i32 {
        self.data.read().events.len() as i32
    }

    unsafe fn getEvent(&self, index: i32, output: *mut Event) -> tresult {
        let Some(entry) = self.data.read().events.get(index as usize) else {
            return kInvalidArgument;
        };
        if output.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: VST3 supplies a writable event out pointer, checked for null above.
        unsafe { output.write(entry.event) };
        kResultOk
    }

    unsafe fn addEvent(&self, _: *mut Event) -> tresult {
        kNotImplemented
    }
}

impl IParameterChangesTrait for InputLists {
    unsafe fn getParameterCount(&self) -> i32 {
        self.data.read().ranges.len() as i32
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        if index as usize >= self.data.read().ranges.len() {
            return ptr::null_mut();
        }
        self.queues[index as usize]
            .as_com_ref::<IParamValueQueue>()
            .map_or(ptr::null_mut(), |queue| queue.as_ptr())
    }

    unsafe fn addParameterData(&self, _: *const ParamID, _: *mut i32) -> *mut IParamValueQueue {
        ptr::null_mut()
    }
}

/// Owns the read-only VST3 COM lists for one processor.
pub(crate) struct BlockEvents {
    lists: ComWrapper<InputLists>,
}

impl BlockEvents {
    pub(crate) fn new() -> Self {
        let data = Arc::new(SharedBlock(UnsafeCell::new(BlockData {
            events: Vec::with_capacity(EVENT_CAPACITY),
            points: Vec::with_capacity(PARAM_CAPACITY),
            ranges: Vec::with_capacity(PARAM_CAPACITY),
        })));
        let queues = (0..PARAM_CAPACITY)
            .map(|slot| {
                ComWrapper::new(ParameterQueue {
                    data: Arc::clone(&data),
                    slot,
                })
            })
            .collect();
        Self {
            lists: ComWrapper::new(InputLists { queues, data }),
        }
    }

    /// Rebuilds input lists without allocating. `first` holds
    /// GUI edits and releases, which precede the events at the same sample.
    /// Returns false if any input exceeds capacity.
    pub(crate) fn fill(
        &mut self,
        events: &[SampleAccurateEvent],
        mapping: &Vst3MidiMappingCache,
        context: &ProcessTransportContext,
        first: &[SampleAccurateEvent],
    ) -> bool {
        // SAFETY: The host only calls fill before the synchronous process call,
        // when neither the component nor its workers may access the previous lists.
        let data = unsafe { &mut *self.lists.data.0.get() };
        data.events.clear();
        data.points.clear();
        data.ranges.clear();

        let beats_per_sample = context.tempo_bpm / (60.0 * context.sample_rate);
        let block_beats = context
            .song_beats
            .unwrap_or(context.project_time_samples as f64 * beats_per_sample);
        let mut complete = true;
        for (order, event) in first.iter().chain(events).enumerate() {
            let Ok(sample_offset) = i32::try_from(event.sample_offset) else {
                complete = false;
                continue;
            };
            match encode(event, mapping) {
                Input::Event(kind, payload) => {
                    if data.events.len() == EVENT_CAPACITY {
                        complete = false;
                        continue;
                    }
                    let ppq_position = if context.is_playing {
                        block_beats + f64::from(sample_offset) * beats_per_sample
                    } else {
                        block_beats
                    };
                    data.events.push(EventEntry {
                        order,
                        event: Event {
                            busIndex: 0,
                            sampleOffset: sample_offset,
                            ppqPosition: ppq_position,
                            flags: 0,
                            r#type: kind,
                            __field0: payload,
                        },
                    });
                }
                Input::Parameter(edit) => {
                    if data.points.len() == PARAM_CAPACITY {
                        complete = false;
                        continue;
                    }
                    data.points.push(ParameterPoint {
                        order,
                        id: edit.param_id,
                        sample_offset,
                        value: edit.normalized_value,
                    });
                }
            }
        }
        data.events
            .sort_unstable_by_key(|entry| (entry.event.sampleOffset, entry.order));
        data.points
            .sort_unstable_by_key(|point| (point.id, point.sample_offset, point.order));
        data.points.dedup_by(|later, earlier| {
            let duplicate = (later.id, later.sample_offset) == (earlier.id, earlier.sample_offset);
            if duplicate {
                earlier.value = later.value;
            }
            duplicate
        });

        let mut start = 0;
        for points in data.points.chunk_by(|left, right| left.id == right.id) {
            let end = start + points.len();
            data.ranges.push(ParameterRange {
                id: points[0].id,
                points: start..end,
            });
            start = end;
        }
        complete
    }

    /// Borrowed for the duration of the next synchronous VST3 process call.
    pub(crate) fn event_ptr(&self) -> *mut IEventList {
        self.lists
            .as_com_ref::<IEventList>()
            .map_or(ptr::null_mut(), |list| list.as_ptr())
    }

    /// Borrowed for the duration of the next synchronous VST3 process call.
    pub(crate) fn params_ptr(&self) -> *mut IParameterChanges {
        self.lists
            .as_com_ref::<IParameterChanges>()
            .map_or(ptr::null_mut(), |list| list.as_ptr())
    }
}

enum Input {
    Event(u16, Event__type0),
    Parameter(Vst3ParamEdit),
}

fn encode(event: &SampleAccurateEvent, mapping: &Vst3MidiMappingCache) -> Input {
    use PluginEventKind::*;

    let offset = event.sample_offset;
    match event.kind {
        NoteOn {
            channel,
            pitch,
            velocity_norm,
            ..
        } => Input::Event(
            kNoteOnEvent as u16,
            Event__type0 {
                noteOn: NoteOnEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(pitch),
                    tuning: 0.0,
                    velocity: velocity_norm,
                    length: 0,
                    noteId: -1,
                },
            },
        ),
        NoteOff {
            channel,
            pitch,
            release_velocity_norm,
        } => Input::Event(
            kNoteOffEvent as u16,
            Event__type0 {
                noteOff: NoteOffEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(pitch),
                    velocity: release_velocity_norm,
                    noteId: -1,
                    tuning: 0.0,
                },
            },
        ),
        PolyPressure {
            channel,
            pitch,
            pressure,
        } => Input::Event(
            kPolyPressureEvent as u16,
            Event__type0 {
                polyPressure: PolyPressureEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(pitch),
                    pressure: f32::from(pressure) / 127.0,
                    noteId: -1,
                },
            },
        ),
        ControlChange {
            channel,
            controller,
            value,
        } => mapping
            .map_cc(channel, controller, value, offset)
            .map_or_else(|| legacy(controller, channel, value, 0), Input::Parameter),
        PitchBend { channel, value } => mapping.map_pitch_bend(channel, value, offset).map_or_else(
            || {
                legacy(
                    kPitchBend as u8,
                    channel,
                    (value & 127) as u8,
                    (value >> 7) as u8,
                )
            },
            Input::Parameter,
        ),
        ChannelPressure { channel, pressure } => mapping
            .map_aftertouch(channel, pressure, offset)
            .map_or_else(
                || legacy(kAfterTouch as u8, channel, pressure, 0),
                Input::Parameter,
            ),
        ProgramChange { channel, program } => legacy(kCtrlProgramChange as u8, channel, program, 0),
        ParameterChange {
            param_id,
            normalized_value,
        } => Input::Parameter(Vst3ParamEdit::new(param_id, normalized_value, offset)),
    }
}

// The SDK reserves this event for output. Some plugins also accept it as input
// for MIDI controls that the controller could not map to a VST3 parameter.
fn legacy(control: u8, channel: u8, value: u8, value2: u8) -> Input {
    Input::Event(
        kLegacyMIDICCOutEvent as u16,
        Event__type0 {
            midiCCOut: LegacyMIDICCOutEvent {
                controlNumber: control,
                channel: (channel & 15) as i8,
                value: (value & 127) as i8,
                value2: (value2 & 127) as i8,
            },
        },
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::mem::MaybeUninit;
    use vst3::ComRef;

    // SAFETY: The supplied COM list borrows a BlockEvents that is alive and filled.
    unsafe fn read_event(list: ComRef<'_, IEventList>, index: i32) -> Event {
        let mut result = MaybeUninit::uninit();
        assert_eq!(
            unsafe { list.getEvent(index, result.as_mut_ptr()) },
            kResultOk
        );
        // SAFETY: A successful COM call initialized the output event.
        unsafe { result.assume_init() }
    }

    #[test]
    fn event_list_preserves_velocity_and_sample_offsets() {
        let mut block = BlockEvents::new();
        let context = ProcessTransportContext {
            is_playing: true,
            song_beats: Some(8.0),
            ..ProcessTransportContext::default()
        };
        let velocity = 8_193.0 / 16_383.0;
        let events = [
            SampleAccurateEvent::note_off(48, 3, 61, 0.25),
            SampleAccurateEvent::note_on_14bit(24, 3, 61, velocity, 8_193),
            SampleAccurateEvent::new(
                32,
                PluginEventKind::PolyPressure {
                    channel: 3,
                    pitch: 61,
                    pressure: 53,
                },
            ),
        ];
        assert!(block.fill(&events, &Vst3MidiMappingCache::new(), &context, &[]));
        // SAFETY: All pointers reference the live, unchanged block COM lists.
        unsafe {
            let list = ComRef::from_raw(block.event_ptr()).unwrap();
            assert_eq!(list.getEventCount(), 3);

            let onset = read_event(list, 0);
            assert_eq!(onset.r#type, kNoteOnEvent as u16);
            assert_eq!(onset.sampleOffset, 24);
            assert_eq!(onset.ppqPosition, 8.001);
            let note = onset.__field0.noteOn;
            assert_eq!((note.channel, note.pitch, note.velocity), (3, 61, velocity));

            let aftertouch = read_event(list, 1);
            assert_eq!(aftertouch.r#type, kPolyPressureEvent as u16);
            assert_eq!(aftertouch.sampleOffset, 32);
            assert_eq!(aftertouch.__field0.polyPressure.pressure, 53.0 / 127.0);

            let release = read_event(list, 2);
            assert_eq!(release.r#type, kNoteOffEvent as u16);
            assert_eq!(release.sampleOffset, 48);
            assert_eq!(release.__field0.noteOff.velocity, 0.25);
        }
    }

    #[test]
    fn parameter_list_groups_mapped_controls_and_automation_by_id() {
        let mut block = BlockEvents::new();
        let mut mapping = Vst3MidiMappingCache::new();
        mapping.set_cc_param(2, 64, 5);
        mapping.set_pitch_bend_param(2, 7);
        mapping.set_aftertouch_param(2, 9);
        let events = [
            SampleAccurateEvent::parameter_change(17, 5, 0.75),
            SampleAccurateEvent::parameter_change(0, 5, 0.5),
            SampleAccurateEvent::parameter_change(0, 5, 0.25),
            SampleAccurateEvent::control_change(10, 2, 64, 64),
            SampleAccurateEvent::pitch_bend(20, 2, 8_193),
            SampleAccurateEvent::new(
                30,
                PluginEventKind::ChannelPressure {
                    channel: 2,
                    pressure: 75,
                },
            ),
            SampleAccurateEvent::control_change(50, 1, 64, 127),
        ];
        let gui = [SampleAccurateEvent::parameter_change(0, 5, 0.125)];
        assert!(block.fill(&events, &mapping, &ProcessTransportContext::default(), &gui));
        // SAFETY: All pointers reference the live, unchanged block COM lists.
        unsafe {
            let params = ComRef::from_raw(block.params_ptr()).unwrap();
            assert_eq!(params.getParameterCount(), 3);
            for (index, expected_id, points) in [
                (0, 5, &[(0, 0.25), (10, 64.0 / 127.0), (17, 0.75)][..]),
                (1, 7, &[(20, 8_193.0 / 16_383.0)][..]),
                (2, 9, &[(30, 75.0 / 127.0)][..]),
            ] {
                let queue = ComRef::from_raw(params.getParameterData(index)).unwrap();
                assert_eq!(queue.getParameterId(), expected_id);
                assert_eq!(queue.getPointCount(), points.len() as i32);
                for (point_index, &expected) in points.iter().enumerate() {
                    let mut offset = -1;
                    let mut value = -1.0;
                    assert_eq!(
                        queue.getPoint(point_index as i32, &mut offset, &mut value),
                        kResultOk
                    );
                    assert_eq!((offset, value), expected);
                }
            }
            assert!(params.getParameterData(3).is_null());

            let list = ComRef::from_raw(block.event_ptr()).unwrap();
            assert_eq!(list.getEventCount(), 1);
            let fallback = read_event(list, 0);
            assert_eq!(
                (fallback.r#type, fallback.sampleOffset),
                (kLegacyMIDICCOutEvent as u16, 50)
            );
            let cc = fallback.__field0.midiCCOut;
            assert_eq!((cc.channel, cc.controlNumber, cc.value), (1, 64, 127));
        }
    }

    #[test]
    fn full_lists_keep_their_capacity_and_clear_between_blocks() {
        let mut block = BlockEvents::new();
        let mapping = Vst3MidiMappingCache::new();
        let context = ProcessTransportContext::default();
        let mut inputs = vec![SampleAccurateEvent::note_on(8, 0, 60, 0.5); EVENT_CAPACITY + 1];
        inputs.extend(
            (0..=PARAM_CAPACITY).map(|id| SampleAccurateEvent::parameter_change(0, id as u32, 0.5)),
        );

        let events = block.event_ptr();
        let params = block.params_ptr();
        assert!(!block.fill(&inputs, &mapping, &context, &[]));
        // SAFETY: Both pointers are borrowed from the live block and no write is in progress.
        unsafe {
            assert_eq!(
                ComRef::from_raw(events).unwrap().getEventCount(),
                EVENT_CAPACITY as i32
            );
            assert_eq!(
                ComRef::from_raw(params).unwrap().getParameterCount(),
                PARAM_CAPACITY as i32
            );
        }

        assert!(block.fill(&[], &mapping, &context, &[]));
        assert_eq!(events, block.event_ptr());
        assert_eq!(params, block.params_ptr());
        // SAFETY: The same block still owns both interfaces.
        unsafe {
            assert_eq!(ComRef::from_raw(events).unwrap().getEventCount(), 0);
            assert_eq!(ComRef::from_raw(params).unwrap().getParameterCount(), 0);
        }
    }
}

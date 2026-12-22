//! FX-01 one instrument per Part. The player hears each at once, Master gets
//! them aligned, and no change elsewhere reloads any of them.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEngineKernel, MasterOutput, PluginSlot, RackEdit,
    RoutingPlan, SlotArena, create_audio_engine,
};
use msk_core::TimestampedMidiEvent;
use msk_midi::stamp_raw_midi_message;
use msk_plugin::{
    PluginCategory, PluginError, PluginEventKind, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, SimulatedHighPdcFxProcessor as Delay,
};
use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Keyboard = Box<dyn FnMut(TimestampedMidiEvent) + Send>;
const BLOCK: usize = 128;

#[derive(Debug, PartialEq)]
enum Seen {
    Event(&'static str, PluginEventKind),
    Dropped(&'static str),
}

/// Sounds one sample of its own level per key and reports what reaches it.
struct Voice {
    name: &'static str,
    level: f32,
    seen: Sender<Seen>,
}

impl Drop for Voice {
    fn drop(&mut self) {
        let _ = self.seen.send(Seen::Dropped(self.name));
    }
}

impl RealtimeAudioProcessor for Voice {
    fn name(&self) -> &str {
        self.name
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        l.fill(0.);
        r.fill(0.);
        for event in events {
            if let PluginEventKind::NoteOn { .. } = event.kind {
                l[event.sample_offset as usize] += self.level;
                r[event.sample_offset as usize] += self.level;
            }
            let _ = self.seen.send(Seen::Event(self.name, event.kind));
        }
    }
}

/// Two effects whose order can be heard.
enum Shape {
    Half,
    Clip,
}

impl RealtimeAudioProcessor for Shape {
    fn name(&self) -> &str {
        "Shape"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Effect
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        assert!(events.is_empty());
        for sample in l.iter_mut().chain(r) {
            *sample = match self {
                Self::Half => *sample * 0.5,
                Self::Clip => sample.min(0.3),
            };
        }
    }
}

struct Rig {
    handle: AudioEngineHandle,
    audio: AudioEngineKernel,
    master: MasterOutput,
    keys: Vec<Keyboard>,
    tx: Sender<Seen>,
    seen: Receiver<Seen>,
    frame: u64,
}

impl Rig {
    /// Seven keyboards on a shared instrument behind an effect.
    fn new(shared_latency: u32) -> TestResult<Self> {
        let (mut handle, audio) = create_audio_engine(AudioEngineConfig::default())?;
        let (tx, seen) = mpsc::channel();
        let voice = Voice {
            name: "shared",
            level: 0.125,
            seen: tx.clone(),
        };
        handle.insert_processor(0, Box::new(voice), None)?;
        handle.insert_processor(1, Box::new(Delay::new(shared_latency)), None)?;
        let master = handle.take_master_output().ok_or("missing master")?;
        let mut keys: Vec<Keyboard> = Vec::new();
        for slot in 0..7 {
            keys.push(Box::new(handle.connect_hardware_midi_at(slot)?));
        }
        Ok(Self {
            handle,
            audio,
            master,
            keys,
            tx,
            seen,
            frame: 0,
        })
    }

    fn rack(&self, name: &'static str, level: f32, latency: u32) -> TestResult<SlotArena> {
        let mut rack = SlotArena::new(48_000, 10.);
        let voice = Voice {
            name,
            level,
            seen: self.tx.clone(),
        };
        rack.insert_slot(0, Box::new(PluginSlot::new(Box::new(voice))), None)?;
        let mut delay = Delay::new(latency);
        delay.prepare(48_000., 512)?;
        rack.insert_slot(1, Box::new(PluginSlot::new(Box::new(delay))), None)?;
        Ok(rack)
    }

    fn send(&mut self, slot: usize, message: [u8; 3]) -> TestResult {
        let now = self.frame * 1_000_000 / 48_000;
        let event = stamp_raw_midi_message(&message, now, slot as u16 + 1).ok_or("message")?;
        self.keys[slot](event);
        Ok(())
    }

    fn strike(&mut self, slot: usize) -> TestResult {
        self.send(slot, [0x90 | slot as u8, 60, 100])
    }

    /// What the player hears and what Master sends, as (frame, level).
    fn render(&mut self, blocks: usize) -> TestResult<[Vec<(usize, f32)>; 2]> {
        let mut out = [Vec::new(), Vec::new()];
        for block in 0..blocks {
            let (mut l, mut r) = ([0.; BLOCK], [0.; BLOCK]);
            self.audio
                .process_stereo(&mut l, &mut r, self.frame * 1_000_000 / 48_000);
            let deadline = Instant::now() + Duration::from_secs(5);
            let sent = loop {
                if let Some(sent) = self.master.try_read() {
                    break sent;
                }
                assert!(Instant::now() < deadline, "missing master block");
                thread::yield_now();
            };
            assert_eq!(sent.start_frame, self.frame);
            for (out, sound) in out.iter_mut().zip([&l[..], sent.left()]) {
                out.extend(
                    sound
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| **s != 0.)
                        .map(|(i, s)| (block * BLOCK + i, *s)),
                );
            }
            self.frame += BLOCK as u64;
            self.handle.collect_garbage();
        }
        Ok(out)
    }

    fn split(&mut self, on: bool) -> TestResult {
        self.handle.set_split_monitor(on, 0.)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.handle.monitor_status().split != on || self.handle.monitor_status().pending {
            assert!(Instant::now() < deadline, "no switch");
            let (mut l, mut r) = ([0.; BLOCK], [0.; BLOCK]);
            self.audio
                .process_stereo(&mut l, &mut r, self.frame * 1_000_000 / 48_000);
            self.frame += BLOCK as u64;
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(20));
        while self.master.try_read().is_some() {}
        self.handle.collect_garbage();
        Ok(())
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.try_iter().collect()
    }

    /// Instruments that got a key since the last call, all on channel one.
    /// Low latency runs them at the same time, so their order means nothing.
    fn played(&self) -> Vec<&'static str> {
        let mut played: Vec<_> = self
            .seen()
            .into_iter()
            .filter_map(|seen| match seen {
                Seen::Event(name, PluginEventKind::NoteOn { channel, .. }) => {
                    assert!(channel == 0 || name == "shared", "{name} on {channel}");
                    Some(name)
                }
                Seen::Event(..) => None,
                Seen::Dropped(name) => panic_on_drop(name),
            })
            .collect();
        played.sort_unstable();
        played
    }
}

#[allow(clippy::panic)]
fn panic_on_drop(name: &str) -> ! {
    panic!("{name} was reloaded")
}

#[test]
fn direct_answers_each_part_at_once_and_aligns_only_master() -> TestResult {
    let mut rig = Rig::new(703)?;
    for (channel, name, level, latency) in [(1, "slow", 0.25, 61), (2, "fast", 0.5, 0)] {
        let rack = rig.rack(name, level, latency)?;
        rig.handle.set_part_instrument(channel, Some(rack))?;
    }
    rig.render(1)?;
    for slot in 0..3 {
        rig.strike(slot)?;
    }
    let [heard, master] = rig.render(8)?;
    assert_eq!(heard, [(0, 0.5), (61, 0.25), (703, 0.125)]);
    assert_eq!(master, [(703, 0.875)]);
    let status = rig.handle.monitor_status();
    assert!(!status.split && (status.master_effective_ms - 703. / 48.).abs() < 0.001);
    // The hand display follows the fastest answer.
    assert_eq!(rig.handle.telemetry_snapshot().effective_pdc_samples, 0);

    // The same instruments in Low latency reach only Master, just as aligned.
    rig.split(true)?;
    for slot in 0..3 {
        rig.strike(slot)?;
    }
    let [heard, master] = rig.render(8)?;
    assert_eq!((heard, master), (vec![], vec![(703, 0.875)]));

    // Without its own instrument a part returns to the shared one.
    rig.split(false)?;
    rig.handle.set_part_instrument(1, None)?;
    rig.handle.set_part_instrument(2, None)?;
    rig.render(8)?;
    rig.strike(1)?;
    let [heard, master] = rig.render(8)?;
    assert_eq!((&heard, &master), (&vec![(703, 0.125)], &heard));
    Ok(())
}

#[test]
fn nothing_else_reloads_a_part_instrument() -> TestResult {
    let mut rig = Rig::new(0)?;
    let left = rig.rack("left", 0.25, 0)?;
    rig.handle.set_part_instrument(0, Some(left))?;
    rig.render(1)?;
    for split in [true, false, true] {
        rig.split(split)?;
        // Another part gets an instrument, and only that one is replaced.
        let other = rig.rack("other", 0.5, 0)?;
        rig.handle.set_part_instrument(1, Some(other))?;
        rig.render(1)?;
        assert!(!rig.seen().contains(&Seen::Dropped("left")));
        for slot in 0..3 {
            rig.strike(slot)?;
        }
        rig.render(1)?;
        assert_eq!(rig.played(), ["left", "other", "shared"]);

        // The two parts trade places, there and back.
        let mut to: [u8; 16] = std::array::from_fn(|i| i as u8);
        to.swap(0, 1);
        for order in [["left", "shared"], ["other", "shared"]] {
            rig.handle.move_part_instruments(to)?;
            rig.strike(1)?;
            rig.strike(2)?;
            rig.render(1)?;
            assert_eq!(rig.played(), order);
        }
    }
    Ok(())
}

#[test]
fn a_key_held_across_the_change_does_not_hang_on_the_shared_instrument() -> TestResult {
    let mut rig = Rig::new(0)?;
    rig.strike(0)?;
    rig.strike(1)?;
    rig.send(1, [0xb1, 64, 127])?;
    rig.render(1)?;
    rig.seen();
    let rack = rig.rack("own", 0.25, 0)?;
    rig.handle.set_part_instrument(1, Some(rack))?;
    rig.render(1)?;
    let shared: Vec<_> = rig
        .seen()
        .into_iter()
        .filter_map(|seen| match seen {
            Seen::Event("shared", kind) => Some(kind),
            _ => None,
        })
        .collect();
    let off = |kind: &PluginEventKind, ch| matches!(kind, PluginEventKind::NoteOff { channel, pitch: 60, .. } if *channel == ch);
    assert_eq!(shared.iter().filter(|k| off(k, 1)).count(), 1);
    assert!(shared.contains(&PluginEventKind::ControlChange {
        channel: 1,
        controller: 64,
        value: 0,
    }));
    assert!(!shared.iter().any(|k| off(k, 0)), "part one still holds it");
    // Only once.
    rig.render(1)?;
    assert_eq!(rig.seen(), []);
    Ok(())
}

#[test]
fn the_mixer_sets_any_instrument_in_direct_but_not_the_low_latency_master() -> TestResult {
    let mut rig = Rig::new(0)?;
    let rack = rig.rack("own", 0.5, 0)?;
    rig.handle.set_part_instrument(1, Some(rack))?;
    let mut gains = [[1.; 2]; 16];
    gains[1] = [0.5, 0.];
    rig.handle.set_hardware_mix(gains);
    rig.render(2)?;
    rig.strike(1)?;
    let [heard, master] = rig.render(1)?;
    assert_eq!((&heard, &master), (&vec![(0, 0.25)], &heard));
    rig.split(true)?;
    rig.render(2)?;
    rig.strike(1)?;
    assert_eq!(rig.render(1)?[1], [(0, 0.5)]);
    Ok(())
}

#[test]
fn more_parts_than_helper_threads_stay_aligned_in_both_monitors() -> TestResult {
    let mut rig = Rig::new(61)?;
    // Binary levels, so the sum shows each instrument exactly once.
    let names = ["a", "b", "c", "d", "e", "f"];
    for (i, name) in names.into_iter().enumerate() {
        let level = 1. / f32::from(1u16 << (i + 4));
        let rack = rig.rack(name, level, 100 * i as u32)?;
        rig.handle.set_part_instrument(i as u8 + 1, Some(rack))?;
    }
    rig.render(1)?;
    let all = 0.125 + (4..10).map(|i| 1. / f32::from(1u16 << i)).sum::<f32>();
    for split in [false, true] {
        if split {
            rig.split(true)?;
        }
        for _ in 0..50 {
            for slot in 0..7 {
                rig.strike(slot)?;
            }
            assert_eq!(rig.render(8)?[1], [(500, all)], "split {split}");
            assert_eq!(rig.played(), ["a", "b", "c", "d", "e", "f", "shared"]);
        }
    }
    Ok(())
}

#[test]
fn a_part_changes_its_effects_around_its_instrument_in_both_monitors() -> TestResult {
    for split in [false, true] {
        let mut rig = Rig::new(0)?;
        assert!(
            rig.handle
                .edit_part(1, RackEdit::Remove { slot_id: 1 })
                .is_err()
        );
        let own = rig.rack("own", 0.5, 0)?;
        rig.handle.set_part_instrument(1, Some(own))?;
        rig.render(1)?;
        if split {
            rig.split(true)?;
        }
        let half = || Box::new(Shape::Half);
        assert!(
            rig.handle
                .edit_part(1, RackEdit::insert(0, half(), None))
                .is_err(),
            "an effect cannot replace the instrument"
        );
        let order = |slots: &[u8]| RoutingPlan::from_order(slots);
        let bypass = |bypassed| RackEdit::Bypass {
            slot_id: 2,
            bypassed,
        };
        for (edit, level) in [
            (RackEdit::insert(2, half(), Some(order(&[0, 2])?)), 0.25),
            (
                RackEdit::insert(3, Box::new(Shape::Clip), Some(order(&[0, 2, 3])?)),
                0.25,
            ),
            (RackEdit::Reorder(order(&[0, 3, 2])?), 0.15),
            (bypass(true), 0.3),
            (RackEdit::Remove { slot_id: 3 }, 0.5),
            (bypass(false), 0.25),
        ] {
            rig.handle.edit_part(1, edit)?;
            // Let the effect fade in or out.
            rig.render(4)?;
            rig.strike(0)?;
            rig.strike(1)?;
            let [heard, master] = rig.render(1)?;
            assert_eq!(master, [(0, level + 0.125)], "split {split}");
            assert_eq!(heard, if split { vec![] } else { master });
            assert_eq!(rig.played(), ["own", "shared"]);
        }
        // A new instrument keeps the effects.
        let next = Voice {
            name: "next",
            level: 0.25,
            seen: rig.tx.clone(),
        };
        rig.handle
            .edit_part(1, RackEdit::insert(0, Box::new(next), None))?;
        rig.render(1)?;
        assert_eq!(rig.seen(), [Seen::Dropped("own")]);
        rig.strike(1)?;
        assert_eq!(rig.render(1)?[1], [(0, 0.125)]);
    }
    Ok(())
}

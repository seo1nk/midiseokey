//! Instruments and effects that belong to one Part. They live beside the shared
//! rack and move with it, so neither a monitor switch nor a change to another
//! Part reloads them. All storage is prepared on the control thread.
use super::{SHARED_STEM, State, Stem, Tap, TapSwitch, crew::Crew};
use crate::{
    AudioCommand, AudioError, AudioGarbage, RackEdit, SlotArena,
    arena::PdcStatus,
    slicer::{hardware_channel, on_channel},
};
use msk_core::{CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN};
use msk_plugin::{
    MAX_PLUGIN_BLOCK_FRAMES, PluginEventKind, ProcessTransportContext, SampleAccurateEvent,
};

// Bound memory even if a plug-in reports a bogus latency. One MiB per path,
// only when there is a second chain to align.
const MAX_DIFFERENCE: usize = 131_072;

#[derive(Default)]
struct Delay {
    ring: Vec<[f32; 2]>,
    frames: usize,
    cursor: usize,
    valid: usize,
}

impl Delay {
    fn new() -> Self {
        Self {
            ring: vec![[0.; 2]; MAX_DIFFERENCE],
            ..Self::default()
        }
    }

    fn reset(&mut self) {
        self.cursor = 0;
        self.valid = 0;
    }

    fn set(&mut self, frames: usize) {
        if self.frames != frames {
            self.frames = frames;
            self.reset();
        }
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.frames == 0 {
            return;
        }
        for (l, r) in left.iter_mut().zip(right) {
            let saved = std::mem::replace(&mut self.ring[self.cursor], [*l, *r]);
            [*l, *r] = if self.valid == self.frames {
                saved
            } else {
                self.valid += 1;
                [0.; 2]
            };
            self.cursor += 1;
            if self.cursor == self.frames {
                self.cursor = 0;
            }
        }
    }
}

/// The aligned sound of one chain, kept until its block is known to be current.
struct ChainSend {
    pcm: [[f32; MAX_PLUGIN_BLOCK_FRAMES]; 2],
    tap: Tap,
}

impl ChainSend {
    fn new(id: u64, switch: &TapSwitch) -> (Self, Stem) {
        let (tap, output) = Tap::new(switch.clone());
        (
            Self {
                pcm: [[0.; MAX_PLUGIN_BLOCK_FRAMES]; 2],
                tap,
            },
            Stem { id, output },
        )
    }

    fn keep(&mut self, left: &[f32], right: &[f32]) {
        // Always. A recording may open the tap before this block is published.
        self.pcm[0][..left.len()].copy_from_slice(left);
        self.pcm[1][..right.len()].copy_from_slice(right);
    }

    fn publish(&mut self, state: &State, start: u64, sound: Result<usize, &[f32]>) {
        let (left, right) = match sound {
            Ok(frames) => (&self.pcm[0][..frames], &self.pcm[1][..frames]),
            Err(silence) => (silence, silence),
        };
        self.tap.push(state, start, left, right);
    }
}

pub(super) struct Branch {
    arena: SlotArena,
    /// Its share of the current slice, and the sound of it.
    events: Vec<SampleAccurateEvent>,
    pcm: [[f32; MAX_PLUGIN_BLOCK_FRAMES]; 2],
    delay: Delay,
    send: ChainSend,
    gain: [f32; 2],
}

/// What the shared rack needs once other chains play beside it.
struct Common {
    delay: Delay,
    send: ChainSend,
    filtered: Vec<SampleAccurateEvent>,
}

/// A Part's instrument on its way in, and the previous one on its way out.
pub struct NewPart {
    channel: u8,
    branch: Option<Box<Branch>>,
    common: Option<Box<Common>>,
}

impl NewPart {
    /// `None` returns the Part to the shared rack. Hand the readers to the
    /// recorder only after the command was accepted.
    pub(super) fn prepare(
        rate: u32,
        channel: u8,
        arena: Option<SlotArena>,
        last_stem: u64,
        switch: &TapSwitch,
    ) -> Result<(Box<Self>, Vec<Stem>), AudioError> {
        if channel >= 16 {
            return Err(AudioError::InvalidRoutingPlan(
                "A Part needs a routed channel in 0..16".into(),
            ));
        }
        let mut stems = Vec::new();
        let mut part = Box::new(Self {
            channel,
            branch: None,
            common: None,
        });
        let Some(mut arena) = arena else {
            return Ok((part, stems));
        };
        if arena.sample_rate() != rate || !arena.has_instrument() {
            return Err(AudioError::InvalidRoutingPlan(
                "A Part needs a prepared instrument at the engine sample rate".into(),
            ));
        }
        // Its level is set after its effects, whatever the instrument.
        arena.set_hardware_mix(&[[1.; 2]; 16]);
        if last_stem == 0 {
            let (send, stem) = ChainSend::new(SHARED_STEM, switch);
            stems.push(stem);
            part.common = Some(Box::new(Common {
                delay: Delay::new(),
                send,
                filtered: Vec::with_capacity(crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY * 2),
            }));
        }
        let (send, stem) = ChainSend::new(last_stem.max(SHARED_STEM) + 1, switch);
        stems.push(stem);
        part.branch = Some(Box::new(Branch {
            arena,
            events: Vec::with_capacity(crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY),
            pcm: [[0.; MAX_PLUGIN_BLOCK_FRAMES]; 2],
            delay: Delay::new(),
            send,
            gain: [1.; 2],
        }));
        Ok((part, stems))
    }
}

/// One slice of the callback and the level of each Part in it.
pub(super) struct Slice<'a> {
    pub events: &'a [SampleAccurateEvent],
    pub transport: &'a ProcessTransportContext,
    pub gains: [[f32; 2]; 16],
}

#[derive(Default)]
pub(super) struct Parts {
    branches: [Option<Box<Branch>>; 16],
    common: Option<Box<Common>>,
    /// Keys the hardware holds on the shared instrument, by routed channel.
    held: [u128; 16],
    /// Channels that left the shared instrument since the last slice.
    left: u16,
    limited: bool,
}

impl Parts {
    pub fn any(&self) -> bool {
        self.branches.iter().any(Option::is_some)
    }

    pub fn reset(&mut self) {
        self.held = [0; 16];
        self.left = 0;
        if let Some(common) = &mut self.common {
            common.delay.reset();
        }
        for branch in self.branches.iter_mut().flatten() {
            branch.delay.reset();
            branch.arena.reset_all();
        }
    }

    pub fn clear(&mut self) {
        self.branches = Default::default();
        self.reset();
    }

    /// Applies a rack command and returns what must be freed elsewhere.
    pub fn command(
        &mut self,
        shared: &mut SlotArena,
        cmd: AudioCommand,
        state: &State,
    ) -> Option<AudioGarbage> {
        let retired = match cmd {
            AudioCommand::SetPart(mut part) => {
                if self.common.is_none() {
                    self.common = part.common.take();
                }
                if let Some(branch) = &mut part.branch {
                    let bypass = shared.pdc_status().live_bypass_active;
                    branch.arena.set_live_bypass_high_pdc(bypass);
                }
                let slot = &mut self.branches[usize::from(part.channel)];
                let bit = 1 << part.channel;
                if part.branch.is_none() {
                    self.left &= !bit;
                } else if slot.is_none() {
                    self.left |= bit;
                }
                std::mem::swap(slot, &mut part.branch);
                Some(AudioGarbage::Part(part))
            }
            AudioCommand::EditPart(channel, edit) => {
                match &mut self.branches[usize::from(channel & 15)] {
                    Some(branch) => {
                        let retired = branch.arena.apply_command(edit.into());
                        // A new built-in piano too leaves its level to the Part.
                        branch.arena.set_hardware_mix(&[[1.; 2]; 16]);
                        retired.map(AudioGarbage::Slot)
                    }
                    // The Part gave up its instrument in the meantime.
                    None => match edit {
                        RackEdit::Insert { slot, .. } => Some(AudioGarbage::Slot(slot)),
                        _ => None,
                    },
                }
            }
            AudioCommand::MoveParts(to) => {
                self.reorder(&to);
                None
            }
            cmd => {
                // Chain edits address the shared rack. Global policy and host
                // latency notifications also apply to every Part.
                for part in self.branches.iter_mut().flatten() {
                    match &cmd {
                        AudioCommand::SetLiveBypassHighPdc(on) => {
                            part.arena.set_live_bypass_high_pdc(*on)
                        }
                        AudioCommand::SetPdcWarningThresholdMs(ms) => {
                            part.arena.set_pdc_warning_threshold_ms(*ms)
                        }
                        AudioCommand::RefreshLatencies => part.arena.refresh_latencies(),
                        _ => {}
                    }
                }
                shared.apply_command(cmd).map(AudioGarbage::Slot)
            }
        };
        self.update(shared, state);
        retired
    }

    /// Follows Parts to new channels. `to` must be a permutation.
    fn reorder(&mut self, to: &[u8; 16]) {
        let mut moved: [Option<Box<Branch>>; 16] = Default::default();
        for (from, slot) in self.branches.iter_mut().enumerate() {
            let target = usize::from(to[from] & 15);
            if let Some(mut branch) = slot.take() {
                if target != from {
                    // The release of a held key will arrive on the old channel.
                    branch.arena.reset_all();
                    branch.delay.reset();
                }
                moved[target] = Some(branch);
            }
        }
        for (channel, branch) in moved.iter().enumerate() {
            if branch.is_some() && to[channel] != channel as u8 {
                self.left |= 1 << channel;
            }
        }
        self.branches = moved;
    }

    pub fn update(&mut self, shared: &mut SlotArena, state: &State) {
        let base = shared.pdc_status();
        let mut max = base.effective_pdc_samples;
        let mut min = max;
        let mut raw_ms = base.raw_pdc_ms;
        let mut warning = base.warning_active;
        for part in self.branches.iter().flatten() {
            let status = part.arena.pdc_status();
            min = min.min(status.effective_pdc_samples);
            max = max.max(status.effective_pdc_samples);
            raw_ms = raw_ms.max(status.raw_pdc_ms);
            warning |= status.warning_active;
        }
        let limited = (max - min) as usize > MAX_DIFFERENCE;
        if self.limited != limited {
            if let Some(common) = &mut self.common {
                common.delay.reset();
            }
            for branch in self.branches.iter_mut().flatten() {
                branch.delay.reset();
            }
            self.limited = limited;
        }
        if !limited {
            if let Some(common) = &mut self.common {
                common
                    .delay
                    .set((max - base.effective_pdc_samples) as usize);
            }
            for branch in self.branches.iter_mut().flatten() {
                branch
                    .delay
                    .set((max - branch.arena.pdc_status().effective_pdc_samples) as usize);
            }
        }
        state.update_pdc(
            raw_ms,
            max as f32 * 1000. / shared.sample_rate() as f32,
            warning,
            limited,
        );
        state.set_parts(self.any());
    }

    /// Delay of the chain that answers a key first. The player's display must
    /// never wait for a slower one.
    pub fn fastest(&self, shared: &SlotArena) -> PdcStatus {
        self.branches
            .iter()
            .flatten()
            .map(|part| part.arena.pdc_status())
            .fold(shared.pdc_status(), |best, next| {
                if next.effective_pdc_samples < best.effective_pdc_samples {
                    next
                } else {
                    best
                }
            })
    }

    fn sends(&mut self) -> impl Iterator<Item = &mut ChainSend> {
        self.common
            .as_deref_mut()
            .map(|common| &mut common.send)
            .into_iter()
            .chain(self.branches.iter_mut().flatten().map(|b| &mut b.send))
    }

    /// Hand the rendered chains of a current block, or silence in the place of
    /// a cancelled one, to their recorders.
    pub fn publish(&mut self, state: &State, start: u64, sound: Result<usize, &[f32]>) {
        for send in self.sends() {
            send.publish(state, start, sound);
        }
    }

    /// Remembers the keys that sound on the shared instrument.
    pub fn track(&mut self, events: &[SampleAccurateEvent]) {
        for event in events {
            let Some(channel) = hardware_channel(event) else {
                continue;
            };
            let held = &mut self.held[usize::from(channel)];
            match event.kind {
                PluginEventKind::NoteOn { pitch, .. } => *held |= 1 << (pitch & 127),
                PluginEventKind::NoteOff { pitch, .. } => *held &= !(1 << (pitch & 127)),
                _ => {}
            }
        }
    }

    fn release_left(&mut self) {
        let Some(common) = &mut self.common else {
            return;
        };
        let mut push = |event| {
            if common.filtered.len() < common.filtered.capacity() {
                common.filtered.push(SampleAccurateEvent {
                    hardware_input: true,
                    ..event
                });
            }
        };
        for channel in (0..16u8).filter(|ch| self.left & (1 << ch) != 0) {
            let held = std::mem::take(&mut self.held[usize::from(channel)]);
            for pitch in (0..128u8).filter(|p| held & (1 << p) != 0) {
                push(SampleAccurateEvent::note_off(0, channel, pitch, 0.));
            }
            for pedal in [CC_SUSTAIN, CC_SOSTENUTO, CC_SOFT] {
                push(SampleAccurateEvent::control_change(0, channel, pedal, 0));
            }
        }
        self.left = 0;
    }

    /// Mixes all chains, aligned, into `left` and `right`. `heard` receives
    /// them as soon as each is ready, for the player's own ears. A `crew`
    /// renders the Parts at the same time. It blocks, so never pass one from
    /// the callback.
    pub fn render(
        &mut self,
        crew: Option<&Crew>,
        shared: &mut SlotArena,
        slice: &Slice,
        mut heard: Option<[&mut [f32]; 2]>,
        left: &mut [f32],
        right: &mut [f32],
    ) {
        let frames = left.len();
        if !self.any() {
            self.track(slice.events);
            shared.process_subblock(left, right, slice.events, slice.transport);
            if let Some([l, r]) = &mut heard {
                l.copy_from_slice(left);
                r.copy_from_slice(right);
            }
            if let Some(common) = &mut self.common {
                common.send.keep(left, right);
            }
            return;
        }
        if self.limited && heard.is_none() {
            left.fill(0.);
            right.fill(0.);
            for send in self.sends() {
                send.keep(left, right);
            }
            return;
        }
        if let Some(common) = &mut self.common {
            common.filtered.clear();
        }
        self.release_left();
        let Some(common) = &mut self.common else {
            return;
        };
        let own = |ch: u8| self.branches[usize::from(ch)].is_some();
        common.filtered.extend(
            slice
                .events
                .iter()
                .copied()
                .filter(|e| hardware_channel(e).is_none_or(|ch| !own(ch))),
        );
        for (channel, branch) in self.branches.iter_mut().enumerate() {
            let Some(branch) = branch else { continue };
            branch.events.clear();
            // An instrument of its own listens like one, on the first channel.
            branch.events.extend(
                slice
                    .events
                    .iter()
                    .filter(|e| hardware_channel(e) == Some(channel as u8))
                    .map(|e| on_channel(*e, 0)),
            );
        }
        let mut away = 0u16;
        if let Some(crew) = crew {
            let owned = self.branches.iter_mut().enumerate();
            for (index, (channel, slot)) in owned.filter(|(_, b)| b.is_some()).enumerate() {
                if let Some(branch) = slot.take() {
                    *slot = crew.start(index, branch, frames, slice.transport);
                    if slot.is_none() {
                        away |= 1 << channel;
                    }
                }
            }
        }
        shared.process_subblock(left, right, &common.filtered, slice.transport);
        if let Some([l, r]) = &mut heard {
            l.copy_from_slice(left);
            r.copy_from_slice(right);
        }
        common.delay.process(left, right);
        common.send.keep(left, right);

        let mut index = 0;
        for (channel, slot) in self.branches.iter_mut().enumerate() {
            let rendered = away & (1 << channel) != 0;
            if let Some(crew) = crew.filter(|_| rendered) {
                *slot = crew.finish(index);
            }
            index += usize::from(rendered || slot.is_some());
            let Some(branch) = slot else { continue };
            // Process silent slices as well, so tails and delay lines advance.
            if !rendered {
                branch.process(frames, slice.transport);
            }
            branch.fade(slice.gains[channel], frames);
            let [l, r] = &mut branch.pcm;
            let (l, r) = (&mut l[..frames], &mut r[..frames]);
            if let Some(heard) = &mut heard {
                add(heard, l, r);
            }
            branch.delay.process(l, r);
            branch.send.keep(l, r);
            add(&mut [&mut *left, &mut *right], l, r);
        }
        self.track_shared(slice.events);
        if self.limited {
            left.fill(0.);
            right.fill(0.);
            for send in self.sends() {
                send.keep(left, right);
            }
        }
    }

    fn track_shared(&mut self, events: &[SampleAccurateEvent]) {
        let before = self.held;
        self.track(events);
        for (channel, branch) in self.branches.iter().enumerate() {
            if branch.is_some() {
                self.held[channel] = before[channel];
            }
        }
    }
}

fn add(into: &mut [&mut [f32]; 2], left: &[f32], right: &[f32]) {
    for (sum, chain) in into.iter_mut().zip([left, right]) {
        for (sum, sample) in sum.iter_mut().zip(chain) {
            *sum += sample;
        }
    }
}

impl Branch {
    pub fn process(&mut self, frames: usize, transport: &ProcessTransportContext) {
        let [l, r] = &mut self.pcm;
        self.arena
            .process_subblock(&mut l[..frames], &mut r[..frames], &self.events, transport);
    }

    fn fade(&mut self, target: [f32; 2], frames: usize) {
        // A full fade takes 64 frames, like the built-in piano's.
        const STEP: f32 = 1. / 64.;
        for ((gain, target), channel) in self.gain.iter_mut().zip(target).zip(&mut self.pcm) {
            for sample in &mut channel[..frames] {
                *gain += (target - *gain).clamp(-STEP, STEP);
                *sample *= *gain;
            }
        }
    }
}

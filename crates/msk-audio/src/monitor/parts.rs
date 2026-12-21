//! Independent post-FX branches of the split Master. All storage is prepared
//! before the handoff. Nothing here runs on the device callback.
use super::{Header, State};
use crate::{AudioCommand, AudioError, SlotArena, slicer::hardware_channel};
use msk_plugin::{MAX_PLUGIN_BLOCK_FRAMES, SampleAccurateEvent};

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

struct Branch {
    channel: u8,
    arena: SlotArena,
    delay: Delay,
}

#[derive(Default)]
pub(super) struct Parts {
    branches: Vec<Branch>,
    claimed: u16,
    shared: Delay,
    filtered: Vec<SampleAccurateEvent>,
    limited: bool,
}

impl Parts {
    pub fn new(rate: u32, parts: Vec<(u8, SlotArena)>) -> Result<Self, AudioError> {
        if parts.is_empty() {
            return Ok(Self::default());
        }
        let mut claimed = 0u16;
        for (channel, arena) in &parts {
            if *channel >= 16 || claimed & (1 << channel) != 0 {
                return Err(AudioError::InvalidRoutingPlan(
                    "Master parts must have distinct routed channels in 0..16".into(),
                ));
            }
            if arena.sample_rate() != rate || !arena.has_instrument() {
                return Err(AudioError::InvalidRoutingPlan(
                    "Each Master part needs a prepared instrument at the engine sample rate".into(),
                ));
            }
            claimed |= 1 << channel;
        }
        Ok(Self {
            branches: parts
                .into_iter()
                .map(|(channel, arena)| Branch {
                    channel,
                    arena,
                    delay: Delay::new(),
                })
                .collect(),
            claimed,
            shared: Delay::new(),
            filtered: Vec::with_capacity(crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY),
            limited: false,
        })
    }

    pub fn begin(&mut self, shared: &mut SlotArena, state: &State) {
        if !self.branches.is_empty() {
            // A held hardware note may now have a different destination for its NoteOff.
            shared.reset_all();
            shared.set_hardware_mix(&[[1.; 2]; 16]);
            for branch in &mut self.branches {
                branch
                    .arena
                    .set_live_bypass_high_pdc(shared.pdc_status().live_bypass_active);
            }
        }
        self.update(shared, state);
    }

    pub fn reset(&mut self) {
        self.shared.reset();
        for branch in &mut self.branches {
            branch.delay.reset();
            branch.arena.reset_all();
        }
    }

    pub fn command(&mut self, shared: &mut SlotArena, cmd: AudioCommand, state: &State) {
        // Chain edits address the shared rack. Global policy and host latency
        // notifications also apply to the independent chains.
        for part in &mut self.branches {
            match &cmd {
                AudioCommand::SetLiveBypassHighPdc(on) => part.arena.set_live_bypass_high_pdc(*on),
                AudioCommand::SetPdcWarningThresholdMs(ms) => {
                    part.arena.set_pdc_warning_threshold_ms(*ms)
                }
                AudioCommand::RefreshSlotLatency { slot_id } => {
                    part.arena.refresh_slot_latency(*slot_id)
                }
                _ => {}
            }
        }
        shared.apply_command(cmd);
        self.update(shared, state);
    }

    fn update(&mut self, shared: &mut SlotArena, state: &State) {
        let base = shared.pdc_status();
        let mut max = base.effective_pdc_samples;
        let mut min = max;
        let mut raw_ms = base.raw_pdc_ms;
        let mut warning = base.warning_active;
        for part in &self.branches {
            let status = part.arena.pdc_status();
            min = min.min(status.effective_pdc_samples);
            max = max.max(status.effective_pdc_samples);
            raw_ms = raw_ms.max(status.raw_pdc_ms);
            warning |= status.warning_active;
        }
        let limited = (max - min) as usize > MAX_DIFFERENCE;
        if self.limited != limited {
            self.reset();
            shared.reset_all();
            self.limited = limited;
        }
        if !limited {
            self.shared.set((max - base.effective_pdc_samples) as usize);
            for branch in &mut self.branches {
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
    }

    pub fn render(
        &mut self,
        shared: &mut SlotArena,
        block: &Header,
        events: &[SampleAccurateEvent],
        left: &mut [f32],
        right: &mut [f32],
    ) {
        if self.limited {
            left.fill(0.);
            right.fill(0.);
            return;
        }
        if self.branches.is_empty() {
            shared.set_hardware_mix(&block.gains);
            shared.process_subblock(left, right, events, &block.transport);
            return;
        }
        self.filtered.clear();
        self.filtered.extend(
            events
                .iter()
                .copied()
                .filter(|e| hardware_channel(e).is_none_or(|ch| self.claimed & (1 << ch) == 0)),
        );
        shared.process_subblock(left, right, &self.filtered, &block.transport);
        self.shared.process(left, right);

        let mut l = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut r = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let l = &mut l[..block.frames];
        let r = &mut r[..block.frames];
        for branch in &mut self.branches {
            self.filtered.clear();
            self.filtered.extend(
                events
                    .iter()
                    .copied()
                    .filter(|e| hardware_channel(e) == Some(branch.channel)),
            );
            // Process silent slices as well, so tails and delay lines advance.
            branch
                .arena
                .process_subblock(l, r, &self.filtered, &block.transport);
            branch.delay.process(l, r);
            for i in 0..block.frames {
                left[i] += l[i];
                right[i] += r[i];
            }
        }
    }
}

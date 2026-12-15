//! Variable-length host buffer sub-block slicer (`SubBlockSlicer`).
//!
//! Per `docs/architecture.md` §4.3:
//! Host callbacks (`cpal` on CoreAudio / WASAPI / ASIO) may supply arbitrary or oversized frame
//! counts (e.g. `17`, `513`, `1056`, `2048` frames). [`SubBlockSlicer`] guarantees every
//! downstream [`msk_plugin::RealtimeAudioProcessor::process`] call receives at most
//! [`MAX_PLUGIN_BLOCK_FRAMES`] (`512`) frames, with all [`SampleAccurateEvent`] offsets
//! rebased relative to each sub-block (`0..sub_frames`) and zero heap allocation.

use crate::error::AudioError;
use msk_plugin::{MAX_PLUGIN_BLOCK_FRAMES, SampleAccurateEvent};

/// Default pre-allocated capacity for per-subblock event slicing scratch.
pub const DEFAULT_SUBBLOCK_EVENT_CAPACITY: usize = 512;

/// Zero-allocation host callback sub-block slicer.
#[derive(Debug, Clone)]
pub struct SubBlockSlicer {
    max_block_frames: usize,
    event_scratch: Vec<SampleAccurateEvent>,
}

impl Default for SubBlockSlicer {
    fn default() -> Self {
        Self {
            max_block_frames: MAX_PLUGIN_BLOCK_FRAMES,
            event_scratch: Vec::with_capacity(DEFAULT_SUBBLOCK_EVENT_CAPACITY),
        }
    }
}

impl SubBlockSlicer {
    /// Creates a slicer enforcing `1 <= max_block_frames <= MAX_PLUGIN_BLOCK_FRAMES`.
    pub fn new(max_block_frames: usize) -> Result<Self, AudioError> {
        if max_block_frames == 0 || max_block_frames > MAX_PLUGIN_BLOCK_FRAMES {
            return Err(AudioError::InvalidBlockSize {
                frames: max_block_frames,
                max_allowed: MAX_PLUGIN_BLOCK_FRAMES,
            });
        }
        Ok(Self {
            max_block_frames,
            event_scratch: Vec::with_capacity(DEFAULT_SUBBLOCK_EVENT_CAPACITY),
        })
    }

    /// Creates a slicer with a custom pre-allocated event scratch capacity (avoiding any RT reallocation).
    pub fn with_event_capacity(
        max_block_frames: usize,
        event_capacity: usize,
    ) -> Result<Self, AudioError> {
        let mut slicer = Self::new(max_block_frames)?;
        slicer.event_scratch = Vec::with_capacity(event_capacity.max(64));
        Ok(slicer)
    }

    /// Returns the configured hard upper bound per sub-block (`<= MAX_PLUGIN_BLOCK_FRAMES`).
    #[inline]
    #[must_use]
    pub const fn max_block_frames(&self) -> usize {
        self.max_block_frames
    }

    /// Splits `(left, right)` and chronologically sorted `events` into contiguous sub-blocks of
    /// length `<= self.max_block_frames`, rebasing each event's `sample_offset` to `0..sub_len`.
    ///
    /// - Events with `sample_offset >= total_frames` are clamped into the final sub-block's last
    ///   sample so no event is silently lost on fractional rounding boundaries.
    /// - Performs **zero heap allocations** as long as a single sub-block holds no more than
    ///   `event_scratch.capacity()` events (excess events beyond capacity are dropped rather than
    ///   allocating on the audio thread).
    pub fn slice_process<F>(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        mut f: F,
    ) where
        F: FnMut(usize, &mut [f32], &mut [f32], &[SampleAccurateEvent]),
    {
        let total_frames = left.len().min(right.len());
        if total_frames == 0 {
            return;
        }

        let max_cap = self.event_scratch.capacity();
        let mut event_idx = 0_usize;
        let mut sub_start = 0_usize;

        while sub_start < total_frames {
            let sub_len = (total_frames - sub_start).min(self.max_block_frames);
            let sub_end = sub_start + sub_len;
            let is_last = sub_end == total_frames;

            self.event_scratch.clear();
            while event_idx < events.len() {
                let ev = events[event_idx];
                let abs_off = ev.sample_offset as usize;
                if abs_off < sub_end || is_last {
                    let rel_off = abs_off.saturating_sub(sub_start).min(sub_len - 1) as u32;
                    if self.event_scratch.len() < max_cap {
                        self.event_scratch.push(ev.with_offset(rel_off));
                    }
                    event_idx += 1;
                } else {
                    break;
                }
            }

            f(
                sub_start,
                &mut left[sub_start..sub_end],
                &mut right[sub_start..sub_end],
                &self.event_scratch,
            );
            sub_start = sub_end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_plugin::PluginEventKind;

    #[test]
    fn slicer_handles_boundary_buffer_sizes_and_remaps_sample_offsets() -> Result<(), AudioError> {
        let mut slicer = SubBlockSlicer::new(MAX_PLUGIN_BLOCK_FRAMES)?;

        for &(total_frames, expected_chunks) in &[
            (0_usize, &[][..]),
            (1, &[1][..]),
            (17, &[17][..]),
            (511, &[511][..]),
            (512, &[512][..]),
            (513, &[512, 1][..]),
            (1024, &[512, 512][..]),
            (1056, &[512, 512, 32][..]),
            (2048, &[512, 512, 512, 512][..]),
        ] {
            let mut l = vec![0.0_f32; total_frames];
            let mut r = vec![0.0_f32; total_frames];
            let mut seen_chunks = Vec::new();
            let mut covered = 0_usize;

            slicer.slice_process(&mut l, &mut r, &[], |start, sl, sr, _| {
                assert_eq!(start, covered);
                assert_eq!(sl.len(), sr.len());
                assert!(sl.len() <= MAX_PLUGIN_BLOCK_FRAMES);
                seen_chunks.push(sl.len());
                covered += sl.len();
            });
            assert_eq!(seen_chunks, expected_chunks, "failed for total={total_frames}");
            assert_eq!(covered, total_frames);
        }

        // Verify exact sample_offset remapping across 1056-frame (512 + 512 + 32) and 513-frame (512 + 1) splits.
        let events = [
            SampleAccurateEvent::note_on(0, 0, 60, 0.8),
            SampleAccurateEvent::note_on(511, 0, 62, 0.8),
            SampleAccurateEvent::note_on(512, 0, 64, 0.8),
            SampleAccurateEvent::note_on(1023, 0, 65, 0.8),
            SampleAccurateEvent::note_on(1024, 0, 67, 0.8),
            SampleAccurateEvent::note_on(1055, 0, 69, 0.8),
        ];
        let mut l = vec![0.0_f32; 1056];
        let mut r = vec![0.0_f32; 1056];
        let mut observed: Vec<(usize, u32, u8)> = Vec::new();

        slicer.slice_process(&mut l, &mut r, &events, |sub_start, sl, _, sub_events| {
            for ev in sub_events {
                assert!((ev.sample_offset as usize) < sl.len());
                if let PluginEventKind::NoteOn { pitch, .. } = ev.kind {
                    observed.push((sub_start, ev.sample_offset, pitch));
                }
            }
        });

        assert_eq!(
            observed,
            vec![
                (0, 0, 60),
                (0, 511, 62),
                (512, 0, 64),
                (512, 511, 65),
                (1024, 0, 67),
                (1024, 31, 69),
            ]
        );

        // Specifically check 513 frames with event at offset 512 (the single trailing frame).
        let mut l513 = vec![0.0_f32; 513];
        let mut r513 = vec![0.0_f32; 513];
        let mut hit_512 = false;
        slicer.slice_process(
            &mut l513,
            &mut r513,
            &[SampleAccurateEvent::note_on(512, 0, 72, 0.9)],
            |sub_start, sl, _, sub_events| {
                if sub_start == 512 {
                    assert_eq!(sl.len(), 1);
                    assert_eq!(sub_events.len(), 1);
                    assert_eq!(sub_events[0].sample_offset, 0);
                    hit_512 = true;
                } else {
                    assert!(sub_events.is_empty());
                }
            },
        );
        assert!(hit_512);
        Ok(())
    }
}

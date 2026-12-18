//! Variable-tempo timeline mapping (`tick <-> us <-> sample`) with playback speed scaling.

use crate::error::CoreError;
use serde::{Deserialize, Serialize};

/// Default SMF tempo: 120 BPM (`500_000` microseconds per quarter note).
pub const DEFAULT_TEMPO_US_PER_QUARTER: u32 = 500_000;
/// Minimum supported playback speed multiplier (`0.25x`).
pub const MIN_PLAYBACK_SPEED: f64 = 0.25;
/// Maximum supported playback speed multiplier (`2.00x`).
pub const MAX_PLAYBACK_SPEED: f64 = 2.0;

/// Single tempo change event on a MIDI tick timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempoChange {
    /// Musical position in MIDI ticks.
    pub tick: u64,
    /// Tempo in microseconds per quarter note (e.g., `500_000` = 120 BPM).
    pub us_per_quarter: u32,
}

impl TempoChange {
    /// Returns the tempo in beats per minute (BPM).
    #[inline]
    #[must_use]
    pub fn bpm(self) -> f64 {
        60_000_000.0 / f64::from(self.us_per_quarter)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TempoSegment {
    tick: u64,
    start_us: f64,
    us_per_quarter: u32,
}

/// Piecewise-linear variable-tempo timeline supporting O(log N) bidirectional conversion
/// between MIDI ticks, song microseconds, scaled playback microseconds, and audio samples.
#[derive(Debug, Clone, PartialEq)]
pub struct TempoMap {
    ppqn: u16,
    segments: Vec<TempoSegment>,
}

impl TempoMap {
    /// Creates a constant-tempo map at `us_per_quarter` microseconds per quarter note.
    pub fn constant(ppqn: u16, us_per_quarter: u32) -> Result<Self, CoreError> {
        Self::new(
            ppqn,
            [TempoChange {
                tick: 0,
                us_per_quarter,
            }],
        )
    }

    /// Creates a variable-tempo map from arbitrary (possibly unsorted or duplicate-tick)
    /// tempo changes.
    ///
    /// If no tempo change exists at tick `0`, the SMF standard default (`500_000` us/quarter,
    /// 120 BPM) is prepended at tick `0`. When multiple changes share the same tick, the last
    /// one in input order wins.
    pub fn new(
        ppqn: u16,
        changes: impl IntoIterator<Item = TempoChange>,
    ) -> Result<Self, CoreError> {
        if ppqn == 0 {
            return Err(CoreError::ZeroPpqn);
        }

        let mut indexed: Vec<(TempoChange, usize)> = Vec::new();
        for (order, ch) in changes.into_iter().enumerate() {
            if ch.us_per_quarter == 0 {
                return Err(CoreError::ZeroTempo);
            }
            indexed.push((ch, order));
        }

        // Stable sort by tick, preserving input order for identical ticks so the last one wins.
        indexed.sort_by_key(|(ch, order)| (ch.tick, *order));

        let mut deduped: Vec<TempoChange> = Vec::with_capacity(indexed.len() + 1);
        for (ch, _) in indexed {
            if let Some(last) = deduped.last_mut()
                && last.tick == ch.tick
            {
                last.us_per_quarter = ch.us_per_quarter;
                continue;
            }
            deduped.push(ch);
        }

        if deduped.first().is_none_or(|c| c.tick != 0) {
            deduped.insert(
                0,
                TempoChange {
                    tick: 0,
                    us_per_quarter: DEFAULT_TEMPO_US_PER_QUARTER,
                },
            );
        }

        let ppqn_f = f64::from(ppqn);
        let mut segments = Vec::with_capacity(deduped.len());
        let mut accum_us = 0.0_f64;
        let mut prev_tick = 0_u64;
        let mut prev_tempo = deduped[0].us_per_quarter;

        for (i, ch) in deduped.iter().enumerate() {
            if i > 0 {
                let delta_ticks = ch.tick.saturating_sub(prev_tick) as f64;
                accum_us += (delta_ticks * f64::from(prev_tempo)) / ppqn_f;
            }
            segments.push(TempoSegment {
                tick: ch.tick,
                start_us: accum_us,
                us_per_quarter: ch.us_per_quarter,
            });
            prev_tick = ch.tick;
            prev_tempo = ch.us_per_quarter;
        }

        Ok(Self { ppqn, segments })
    }

    /// Returns the map's PPQN (ticks per quarter note).
    #[inline]
    #[must_use]
    pub const fn ppqn(&self) -> u16 {
        self.ppqn
    }

    /// Returns all canonicalized tempo changes in ascending tick order.
    #[must_use]
    pub fn changes(&self) -> Vec<TempoChange> {
        self.segments
            .iter()
            .map(|s| TempoChange {
                tick: s.tick,
                us_per_quarter: s.us_per_quarter,
            })
            .collect()
    }

    /// Validates a playback speed scale against `[0.25, 2.0]`.
    pub fn validate_speed(speed: f64) -> Result<f64, CoreError> {
        if !speed.is_finite() || !(MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED).contains(&speed) {
            return Err(CoreError::InvalidPlaybackSpeed {
                speed,
                min: MIN_PLAYBACK_SPEED,
                max: MAX_PLAYBACK_SPEED,
            });
        }
        Ok(speed)
    }

    /// Returns the active tempo (microseconds per quarter note) at `tick`.
    #[must_use]
    pub fn tempo_at_tick(&self, tick: u64) -> u32 {
        let idx = self.segment_index_for_tick(tick);
        self.segments[idx].us_per_quarter
    }

    /// Quarter-note position and nominal BPM at a fractional song timestamp.
    /// Selecting the segment before rounding avoids anticipating tempo changes.
    #[must_use]
    pub fn beats_and_bpm_at_us(&self, us: f64) -> (f64, f64) {
        let seg = self.segments[self.segment_index_for_us(us)];
        let quarter = f64::from(seg.us_per_quarter);
        let beats = seg.tick as f64 / f64::from(self.ppqn)
            + (us - seg.start_us).max(0.0) / quarter;
        (beats, 60_000_000.0 / quarter)
    }

    /// Returns the active BPM at `tick`.
    #[must_use]
    pub fn bpm_at_tick(&self, tick: u64) -> f64 {
        60_000_000.0 / f64::from(self.tempo_at_tick(tick))
    }

    /// Returns the effective BPM at `tick` when scaled by `speed`.
    pub fn effective_bpm_at_tick(&self, tick: u64, speed: f64) -> Result<f64, CoreError> {
        let s = Self::validate_speed(speed)?;
        Ok(self.bpm_at_tick(tick) * s)
    }

    /// Converts a MIDI `tick` into exact floating-point song microseconds.
    #[must_use]
    pub fn tick_to_us_f64(&self, tick: u64) -> f64 {
        let seg = self.segments[self.segment_index_for_tick(tick)];
        let delta_ticks = tick.saturating_sub(seg.tick) as f64;
        seg.start_us + (delta_ticks * f64::from(seg.us_per_quarter)) / f64::from(self.ppqn)
    }

    /// Converts a MIDI `tick` into rounded song microseconds (`1.0x` nominal speed).
    #[must_use]
    pub fn tick_to_us(&self, tick: u64) -> u64 {
        self.tick_to_us_f64(tick).round().max(0.0) as u64
    }

    /// Converts song microseconds (`1.0x` nominal speed) into exact floating-point MIDI ticks.
    #[must_use]
    pub fn us_to_tick_f64(&self, us: u64) -> f64 {
        let us_f = us as f64;
        let seg = self.segments[self.segment_index_for_us(us_f)];
        let delta_us = (us_f - seg.start_us).max(0.0);
        (seg.tick as f64) + (delta_us * f64::from(self.ppqn)) / f64::from(seg.us_per_quarter)
    }

    /// Converts song microseconds (`1.0x` nominal speed) into rounded MIDI ticks.
    #[must_use]
    pub fn us_to_tick(&self, us: u64) -> u64 {
        self.us_to_tick_f64(us).round().max(0.0) as u64
    }

    /// Converts song microseconds into wall-clock playback microseconds at `speed`.
    ///
    /// At `2.0x` speed, a song event at `1_000_000 us` occurs at `500_000 us` wall time.
    pub fn song_us_to_scaled_us(song_us: u64, speed: f64) -> Result<u64, CoreError> {
        let s = Self::validate_speed(speed)?;
        Ok(((song_us as f64) / s).round().max(0.0) as u64)
    }

    /// Converts wall-clock playback microseconds at `speed` back into song microseconds.
    pub fn scaled_us_to_song_us(scaled_us: u64, speed: f64) -> Result<u64, CoreError> {
        let s = Self::validate_speed(speed)?;
        Ok(((scaled_us as f64) * s).round().max(0.0) as u64)
    }

    /// Converts a MIDI `tick` into wall-clock playback microseconds at `speed`.
    pub fn tick_to_scaled_us(&self, tick: u64, speed: f64) -> Result<u64, CoreError> {
        let s = Self::validate_speed(speed)?;
        Ok((self.tick_to_us_f64(tick) / s).round().max(0.0) as u64)
    }

    /// Converts wall-clock playback microseconds at `speed` into MIDI ticks.
    pub fn scaled_us_to_tick(&self, scaled_us: u64, speed: f64) -> Result<u64, CoreError> {
        let s = Self::validate_speed(speed)?;
        let song_us = ((scaled_us as f64) * s).round().max(0.0) as u64;
        Ok(self.us_to_tick(song_us))
    }

    /// Converts microseconds into audio sample frames at `sample_rate` Hz.
    pub fn us_to_sample(us: u64, sample_rate: u32) -> Result<u64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::ZeroSampleRate);
        }
        let samples = ((us as f64) * f64::from(sample_rate)) / 1_000_000.0;
        Ok(samples.round().max(0.0) as u64)
    }

    /// Converts audio sample frames at `sample_rate` Hz into microseconds.
    pub fn sample_to_us(sample: u64, sample_rate: u32) -> Result<u64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::ZeroSampleRate);
        }
        let us = ((sample as f64) * 1_000_000.0) / f64::from(sample_rate);
        Ok(us.round().max(0.0) as u64)
    }

    /// Converts a MIDI `tick` directly into audio samples at `sample_rate` Hz (`1.0x` speed).
    pub fn tick_to_sample(&self, tick: u64, sample_rate: u32) -> Result<u64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::ZeroSampleRate);
        }
        let samples = (self.tick_to_us_f64(tick) * f64::from(sample_rate)) / 1_000_000.0;
        Ok(samples.round().max(0.0) as u64)
    }

    /// Converts audio samples at `sample_rate` Hz into MIDI ticks (`1.0x` speed).
    pub fn sample_to_tick(&self, sample: u64, sample_rate: u32) -> Result<u64, CoreError> {
        let us = Self::sample_to_us(sample, sample_rate)?;
        Ok(self.us_to_tick(us))
    }

    /// Converts a MIDI `tick` into playback audio samples at `sample_rate` Hz and `speed`.
    pub fn tick_to_scaled_sample(
        &self,
        tick: u64,
        sample_rate: u32,
        speed: f64,
    ) -> Result<u64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::ZeroSampleRate);
        }
        let s = Self::validate_speed(speed)?;
        let scaled_us = self.tick_to_us_f64(tick) / s;
        let samples = (scaled_us * f64::from(sample_rate)) / 1_000_000.0;
        Ok(samples.round().max(0.0) as u64)
    }

    /// Converts playback audio samples at `sample_rate` Hz and `speed` back into MIDI ticks.
    pub fn scaled_sample_to_tick(
        &self,
        sample: u64,
        sample_rate: u32,
        speed: f64,
    ) -> Result<u64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::ZeroSampleRate);
        }
        let s = Self::validate_speed(speed)?;
        let scaled_us = ((sample as f64) * 1_000_000.0) / f64::from(sample_rate);
        let song_us = (scaled_us * s).round().max(0.0) as u64;
        Ok(self.us_to_tick(song_us))
    }

    fn segment_index_for_tick(&self, tick: u64) -> usize {
        let pos = self.segments.partition_point(|s| s.tick <= tick);
        pos.saturating_sub(1)
    }

    fn segment_index_for_us(&self, us: f64) -> usize {
        let pos = self.segments.partition_point(|s| s.start_us <= us);
        pos.saturating_sub(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_tempo_tick_us_sample_round_trip() -> Result<(), CoreError> {
        // 960 PPQN:
        // [0..960): 120 BPM = 500_000 us/quarter => 960 ticks = 500_000 us
        // [960..1920): 60 BPM = 1_000_000 us/quarter => +960 ticks = +1_000_000 us => 1_500_000 us
        // [1920..): 240 BPM = 250_000 us/quarter => +960 ticks = +250_000 us => 1_750_000 us
        let map = TempoMap::new(
            960,
            [
                TempoChange {
                    tick: 1920,
                    us_per_quarter: 250_000,
                },
                TempoChange {
                    tick: 960,
                    us_per_quarter: 1_000_000,
                },
            ],
        )?;

        assert_eq!(map.tick_to_us(0), 0);
        assert_eq!(map.tick_to_us(480), 250_000);
        assert_eq!(map.tick_to_us(960), 500_000);
        assert_eq!(map.tick_to_us(1440), 1_000_000);
        assert_eq!(map.tick_to_us(1920), 1_500_000);
        assert_eq!(map.tick_to_us(2880), 1_750_000);

        for tick in [0_u64, 240, 480, 960, 1200, 1920, 2400, 3840] {
            let us = map.tick_to_us(tick);
            assert_eq!(map.us_to_tick(us), tick);

            let sample = map.tick_to_sample(tick, 48_000)?;
            let back_tick = map.sample_to_tick(sample, 48_000)?;
            assert!(back_tick.abs_diff(tick) <= 1);
        }

        // 2x speed halves wall-clock duration and samples.
        assert_eq!(map.tick_to_scaled_us(1920, 2.0)?, 750_000);
        assert_eq!(map.tick_to_scaled_sample(1920, 48_000, 2.0)?, 36_000);
        assert_eq!(map.scaled_sample_to_tick(36_000, 48_000, 2.0)?, 1920);

        // 0.5x speed doubles wall-clock duration.
        assert_eq!(map.tick_to_scaled_us(1920, 0.5)?, 3_000_000);
        assert_eq!(map.scaled_us_to_tick(3_000_000, 0.5)?, 1920);

        Ok(())
    }

    #[test]
    fn duplicate_tick_keeps_latest_tempo_and_rejects_invalid_inputs() -> Result<(), CoreError> {
        let map = TempoMap::new(
            480,
            [
                TempoChange {
                    tick: 0,
                    us_per_quarter: 500_000,
                },
                TempoChange {
                    tick: 0,
                    us_per_quarter: 400_000,
                },
            ],
        )?;
        assert_eq!(map.tempo_at_tick(0), 400_000);
        assert_eq!(TempoMap::constant(0, 500_000), Err(CoreError::ZeroPpqn));
        assert_eq!(TempoMap::constant(480, 0), Err(CoreError::ZeroTempo));
        assert!(TempoMap::validate_speed(0.1).is_err());
        assert!(TempoMap::validate_speed(2.5).is_err());
        Ok(())
    }

    #[test]
    fn beats_and_bpm_at_fractional_us_does_not_anticipate_tempo_change() -> Result<(), CoreError> {
        let map = TempoMap::new(
            960,
            [
                TempoChange {
                    tick: 0,
                    us_per_quarter: 500_000,
                },
                TempoChange {
                    tick: 30,
                    us_per_quarter: 1_000_000,
                },
            ],
        )?;
        // Tick 30 at 500_000 us/quarter & 960 PPQN is 30 * 500_000 / 960 = 15_625.0 us (0.03125 beats).
        let (beats_before, bpm_before) = map.beats_and_bpm_at_us(15_624.9);
        assert_eq!(bpm_before, 120.0);
        assert!((beats_before - (15_624.9 / 500_000.0)).abs() < 1e-12);

        let (beats_at, bpm_at) = map.beats_and_bpm_at_us(15_625.0);
        assert_eq!(bpm_at, 60.0);
        assert!((beats_at - 0.03125).abs() < 1e-12);

        let (beats_after, bpm_after) = map.beats_and_bpm_at_us(515_625.0);
        assert_eq!(bpm_after, 60.0);
        assert!((beats_after - 0.53125).abs() < 1e-12);
        Ok(())
    }
}

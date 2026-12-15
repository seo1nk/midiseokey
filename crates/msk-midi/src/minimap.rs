//! Note density and dynamics minimap calculation for the seek bar.

use crate::error::MidiError;
use msk_core::SmfNoteSpan;

/// Aggregated note density and velocity intensity for a single horizontal seek-bar bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DensityBucket {
    /// Normalized note density in `[0.0, 1.0]` relative to the densest bucket in the song.
    pub density_norm: f32,
    /// Average normalized velocity of notes inside this bucket (`0.0..=1.0`).
    pub avg_velocity_norm: f32,
    /// Peak normalized velocity of notes inside this bucket (`0.0..=1.0`).
    pub peak_velocity_norm: f32,
    /// Raw count of active/overlapping notes in this bucket.
    pub note_count: u32,
    /// Lowest MIDI pitch present in this bucket (`0` when `note_count == 0`).
    pub min_pitch: u8,
    /// Highest MIDI pitch present in this bucket (`0` when `note_count == 0`).
    pub max_pitch: u8,
}

impl Default for DensityBucket {
    fn default() -> Self {
        Self {
            density_norm: 0.0,
            avg_velocity_norm: 0.0,
            peak_velocity_norm: 0.0,
            note_count: 0,
            min_pitch: 0,
            max_pitch: 0,
        }
    }
}

/// Complete note density minimap across an SMF duration.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteDensityMinimap {
    /// Fixed-length sequence of seek-bar buckets spanning `[0, duration_us]`.
    pub buckets: Vec<DensityBucket>,
    /// Total song duration in microseconds.
    pub duration_us: u64,
    /// Maximum raw `note_count` observed across all buckets.
    pub max_bucket_notes: u32,
}

/// Computes a `bucket_count`-bin note density and dynamics minimap for the seek bar.
pub fn compute_note_density_minimap(
    notes: &[SmfNoteSpan],
    duration_us: u64,
    bucket_count: usize,
) -> Result<NoteDensityMinimap, MidiError> {
    if bucket_count == 0 {
        return Err(MidiError::ZeroBucketCount);
    }

    let mut buckets = vec![DensityBucket::default(); bucket_count];
    if notes.is_empty() || duration_us == 0 {
        return Ok(NoteDensityMinimap {
            buckets,
            duration_us,
            max_bucket_notes: 0,
        });
    }

    let mut vel_sums = vec![0.0_f64; bucket_count];
    let dur_f = duration_us as f64;
    let count_f = bucket_count as f64;

    for note in notes {
        let start_idx = (((note.start_us as f64) / dur_f) * count_f).floor() as usize;
        // Treat note spans as half-open [start_us, end_us) so a note ending exactly on a
        // bucket boundary does not spill into the following bucket.
        let end_inclusive = if note.end_us > note.start_us {
            note.end_us - 1
        } else {
            note.start_us
        };
        let end_idx = (((end_inclusive as f64) / dur_f) * count_f).floor() as usize;
        let lo = start_idx.min(bucket_count - 1);
        let hi = end_idx.min(bucket_count - 1).max(lo);

        let vel = note.velocity_norm.clamp(0.0, 1.0);
        for idx in lo..=hi {
            let b = &mut buckets[idx];
            if b.note_count == 0 {
                b.min_pitch = note.pitch;
                b.max_pitch = note.pitch;
            } else {
                b.min_pitch = b.min_pitch.min(note.pitch);
                b.max_pitch = b.max_pitch.max(note.pitch);
            }
            b.note_count = b.note_count.saturating_add(1);
            b.peak_velocity_norm = b.peak_velocity_norm.max(vel);
            vel_sums[idx] += f64::from(vel);
        }
    }

    let max_bucket_notes = buckets.iter().map(|b| b.note_count).max().unwrap_or(0);
    if max_bucket_notes > 0 {
        let max_f = max_bucket_notes as f32;
        for (idx, b) in buckets.iter_mut().enumerate() {
            if b.note_count > 0 {
                b.density_norm = (b.note_count as f32 / max_f).clamp(0.0, 1.0);
                b.avg_velocity_norm = (vel_sums[idx] / f64::from(b.note_count)) as f32;
            }
        }
    }

    Ok(NoteDensityMinimap {
        buckets,
        duration_us,
        max_bucket_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimap_highlights_denser_and_louder_sections() -> Result<(), MidiError> {
        let notes = vec![
            SmfNoteSpan {
                start_us: 0,
                end_us: 500_000,
                track_index: 0,
                channel: 0,
                pitch: 60,
                velocity_norm: 0.3,
            },
            // Dense loud chord in second half
            SmfNoteSpan {
                start_us: 1_100_000,
                end_us: 1_900_000,
                track_index: 0,
                channel: 0,
                pitch: 48,
                velocity_norm: 0.9,
            },
            SmfNoteSpan {
                start_us: 1_100_000,
                end_us: 1_900_000,
                track_index: 0,
                channel: 0,
                pitch: 55,
                velocity_norm: 0.85,
            },
            SmfNoteSpan {
                start_us: 1_100_000,
                end_us: 1_900_000,
                track_index: 1,
                channel: 0,
                pitch: 64,
                velocity_norm: 0.95,
            },
        ];

        let map = compute_note_density_minimap(&notes, 2_000_000, 4)?;
        assert_eq!(map.buckets.len(), 4);
        assert_eq!(map.max_bucket_notes, 3);
        assert!((map.buckets[0].density_norm - (1.0 / 3.0)).abs() < 1e-4);
        assert_eq!(map.buckets[1].note_count, 0);
        assert!((map.buckets[2].density_norm - 1.0).abs() < 1e-4);
        assert_eq!(map.buckets[2].min_pitch, 48);
        assert_eq!(map.buckets[2].max_pitch, 64);
        assert!(map.buckets[2].avg_velocity_norm > map.buckets[0].avg_velocity_norm);
        Ok(())
    }
}

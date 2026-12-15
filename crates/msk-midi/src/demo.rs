//! Built-in expressive polyphonic piano demo SMF generator for instant playback testing.
//!
//! Generates a lyrical 2-track (Right Hand / Left Hand) `960 PPQN` Format 1 piano piece
//! ("Nocturne in F") complete with:
//! - Multi-voice polyphony (melody + arpeggiated harmony)
//! - Continuous half-pedaling and legato re-pedaling (`CC64`)
//! - Wide dynamic phrasing (`pp` to `f`) with CA-031 `CC88` high-resolution velocity prefixes
//! - Expressive rubato and final ritardando tempo changes

use crate::error::MidiError;
use crate::smf::{EXPORT_PPQN, LoadedSmf, SmfWriteEvent, load_smf_bytes, write_smf_960_multitrack};
use msk_core::{CC_HIGH_RES_VELOCITY, CC_SUSTAIN, TempoChange, TimestampedMidiEvent};

const QUARTER: u64 = EXPORT_PPQN as u64; // 960 ticks
const EIGHTH: u64 = QUARTER / 2; // 480 ticks
const BAR: u64 = QUARTER * 4; // 3840 ticks

fn push_note(
    track: &mut Vec<SmfWriteEvent>,
    tick: u64,
    duration_ticks: u64,
    pitch: u8,
    vel_msb: u8,
    vel_lsb: u8,
) {
    if vel_lsb > 0 {
        track.push(SmfWriteEvent {
            tick,
            event: TimestampedMidiEvent::control_change(0, 0, CC_HIGH_RES_VELOCITY, vel_lsb, 0, 0),
        });
    }
    track.push(SmfWriteEvent {
        tick,
        event: TimestampedMidiEvent::note_on(0, 0, pitch, vel_msb, 0, 0),
    });
    track.push(SmfWriteEvent {
        tick: tick + duration_ticks,
        event: TimestampedMidiEvent::note_off(0, 0, pitch, 48, 0, 0),
    });
}

fn push_pedal_repedal(track: &mut Vec<SmfWriteEvent>, bar_start: u64, depth: u8) {
    // Syncopated legato re-pedal: lift cleanly right at beat 1, depress smoothly right after.
    if bar_start > 0 {
        track.push(SmfWriteEvent {
            tick: bar_start.saturating_sub(40),
            event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 24, 0, 0),
        });
        track.push(SmfWriteEvent {
            tick: bar_start + 35,
            event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 0, 0, 0),
        });
    }
    // Gradual half-pedal ramp into full depth.
    track.push(SmfWriteEvent {
        tick: bar_start + 95,
        event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, depth / 2, 0, 0),
    });
    track.push(SmfWriteEvent {
        tick: bar_start + 165,
        event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, depth, 0, 0),
    });
}

/// Generates an expressive 8-bar polyphonic piano demo SMF (`Format 1`, `960 PPQN`) as bytes.
pub fn generate_expressive_piano_demo_smf() -> Result<Vec<u8>, MidiError> {
    let mut rh: Vec<SmfWriteEvent> = Vec::new();
    let mut lh: Vec<SmfWriteEvent> = Vec::new();

    // Expressive rubato & final ritardando tempo curve (BPM -> us/quarter = 60_000_000 / bpm).
    let tempo_changes = vec![
        TempoChange {
            tick: 0,
            us_per_quarter: 789_474, // ~76 BPM (tender opening)
        },
        TempoChange {
            tick: BAR * 2,
            us_per_quarter: 750_000, // 80 BPM (flowing forward)
        },
        TempoChange {
            tick: BAR * 4,
            us_per_quarter: 705_882, // ~85 BPM (emotional climax)
        },
        TempoChange {
            tick: BAR * 6,
            us_per_quarter: 769_231, // ~78 BPM (calming)
        },
        TempoChange {
            tick: BAR * 7,
            us_per_quarter: 882_353, // ~68 BPM (ritardando)
        },
        TempoChange {
            tick: BAR * 7 + QUARTER * 2,
            us_per_quarter: 1_034_483, // ~58 BPM (molto rit. final cadence)
        },
    ];

    // Acoustic Grand Piano Program Change on channel 0.
    rh.push(SmfWriteEvent {
        tick: 0,
        event: TimestampedMidiEvent::program_change(0, 0, 0, 0, 0),
    });

    // Left-hand flowing arpeggio patterns across 8 bars:
    // Fmaj9 -> Dm9 -> Bbmaj7 -> C13sus4/C7 -> Am7 -> Dm9 -> Gm9 -> C13 -> Fmaj9
    let lh_bars: [([u8; 8], u8, u8); 8] = [
        // Bar 0: Fmaj9 (soft pp-mp)
        ([41, 48, 53, 55, 57, 55, 53, 48], 46, 118),
        // Bar 1: Dm9
        ([38, 45, 50, 52, 53, 52, 50, 45], 54, 122),
        // Bar 2: Bbmaj7 (growing mf)
        ([34, 41, 46, 50, 53, 50, 46, 41], 66, 124),
        // Bar 3: C13sus4 -> C7 (building tension)
        ([36, 43, 46, 50, 52, 55, 52, 46], 74, 127),
        // Bar 4: Am7 -> Dm9 (climax f)
        ([45, 52, 55, 60, 38, 45, 53, 57], 84, 127),
        // Bar 5: Bbmaj9 (expressive peak)
        ([34, 41, 50, 53, 57, 53, 50, 41], 78, 126),
        // Bar 6: Gm9 -> C13 (half-pedal warmth)
        ([43, 50, 53, 57, 36, 43, 46, 52], 62, 88),
        // Bar 7: Fmaj9 resolution (diminuendo pp)
        ([41, 48, 53, 57, 60, 64, 67, 60], 42, 110),
    ];

    for (bar_idx, (pattern, base_vel, pedal_depth)) in lh_bars.iter().enumerate() {
        let bar_start = BAR * (bar_idx as u64);
        push_pedal_repedal(&mut lh, bar_start, *pedal_depth);

        // Bar 4 and Bar 6 have a harmonic change on beat 3 — add a smooth mid-bar re-pedal.
        if bar_idx == 4 || bar_idx == 6 {
            push_pedal_repedal(&mut lh, bar_start + QUARTER * 2, *pedal_depth);
        }

        for (step, &pitch) in pattern.iter().enumerate() {
            let tick = bar_start + EIGHTH * (step as u64);
            let contour: i16 = match step {
                0 => 6,
                4 => 4,
                7 => -5,
                _ => 0,
            };
            let vel = (i16::from(*base_vel) + contour).clamp(24, 118) as u8;
            let lsb = ((bar_idx * 17 + step * 13) % 120) as u8;
            // Final bar notes are held gently longer for natural cadence, still strictly physical duration.
            let dur = if bar_idx == 7 && step == 0 {
                QUARTER * 2
            } else {
                EIGHTH - 30
            };
            push_note(&mut lh, tick, dur, pitch, vel, lsb);
        }
    }

    // Right-hand lyrical melody & inner harmony chords across 8 bars:
    // (bar, offset_ticks, duration_ticks, pitch, vel_msb, vel_lsb)
    let rh_notes: &[(u64, u64, u64, u8, u8, u8)] = &[
        // Bar 0 (Fmaj9): gentle opening melody A4 -> C5 -> G5
        (0, QUARTER, QUARTER + EIGHTH, 69, 54, 40),
        (0, QUARTER * 2 + EIGHTH, EIGHTH, 72, 60, 82),
        (0, QUARTER * 3, QUARTER - 20, 79, 64, 96),
        // Bar 1 (Dm9): sighing descent F5 -> E5 -> D5 -> C5 with inner A4
        (1, 0, QUARTER * 2, 65, 48, 30),
        (1, 0, QUARTER + EIGHTH, 77, 68, 55),
        (1, QUARTER + EIGHTH, EIGHTH, 76, 62, 110),
        (1, QUARTER * 2, QUARTER, 74, 58, 22),
        (1, QUARTER * 3, QUARTER - 20, 72, 54, 70),
        // Bar 2 (Bbmaj7): soaring cantabile D5 -> F5 -> A5
        (2, 0, QUARTER * 2, 62, 56, 44),
        (2, 0, QUARTER, 74, 76, 88),
        (2, QUARTER, QUARTER, 77, 82, 104),
        (2, QUARTER * 2, QUARTER * 2 - 20, 81, 88, 120),
        (2, QUARTER * 2, QUARTER * 2 - 40, 69, 64, 50),
        // Bar 3 (C13sus4 -> C7): rising suspension G5 -> A5 -> G5 -> E5
        (3, 0, QUARTER, 79, 86, 60),
        (3, QUARTER, EIGHTH, 81, 90, 95),
        (3, QUARTER + EIGHTH, EIGHTH + QUARTER, 79, 84, 42),
        (3, QUARTER * 3, QUARTER - 20, 76, 80, 74),
        // Bar 4 (Am7 -> Dm9): forte expressive climax C6 + E5/A5 chord -> A5 -> F5
        (4, 0, QUARTER * 2, 64, 82, 32),
        (4, 0, QUARTER * 2, 72, 92, 64),
        (4, 0, QUARTER + EIGHTH, 84, 108, 115),
        (4, QUARTER + EIGHTH, EIGHTH, 81, 98, 84),
        (4, QUARTER * 2, QUARTER, 77, 94, 52),
        (4, QUARTER * 2, QUARTER * 2 - 20, 69, 78, 40),
        (4, QUARTER * 3, QUARTER - 20, 76, 88, 90),
        // Bar 5 (Bbmaj9): warm lush chord D5 + A5 -> G5 -> F5 -> D5
        (5, 0, QUARTER * 2, 62, 74, 28),
        (5, 0, QUARTER + EIGHTH, 74, 96, 108),
        (5, QUARTER + EIGHTH, EIGHTH, 79, 92, 66),
        (5, QUARTER * 2, QUARTER, 77, 84, 48),
        (5, QUARTER * 3, QUARTER - 20, 74, 76, 36),
        // Bar 6 (Gm9 -> C13): gentle descending cadence F5 -> E5 -> D5 -> E5
        (6, 0, QUARTER, 77, 72, 58),
        (6, 0, QUARTER * 2, 65, 58, 24),
        (6, QUARTER, QUARTER, 76, 68, 72),
        (6, QUARTER * 2, QUARTER, 74, 62, 44),
        (6, QUARTER * 2, QUARTER * 2 - 20, 64, 54, 18),
        (6, QUARTER * 3, QUARTER - 20, 76, 64, 80),
        // Bar 7 (Fmaj9): luminous pianissimo rolled final chord (A4, C5, E5, G5, F6)
        (7, 0, QUARTER * 3 + EIGHTH, 69, 44, 32),
        (7, 45, QUARTER * 3 + EIGHTH - 45, 72, 48, 60),
        (7, 90, QUARTER * 3 + EIGHTH - 90, 76, 52, 88),
        (7, 135, QUARTER * 3 + EIGHTH - 135, 79, 54, 102),
        (7, QUARTER * 2, QUARTER + EIGHTH, 89, 36, 118),
    ];

    for &(bar_idx, offset, dur, pitch, vel_msb, vel_lsb) in rh_notes {
        let tick = BAR * bar_idx + offset;
        push_note(&mut rh, tick, dur, pitch, vel_msb, vel_lsb);
    }

    // Release sustain pedal cleanly at the end of bar 8.
    lh.push(SmfWriteEvent {
        tick: BAR * 8 - 80,
        event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 40, 0, 0),
    });
    lh.push(SmfWriteEvent {
        tick: BAR * 8,
        event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 0, 0, 0),
    });

    write_smf_960_multitrack(
        &[rh, lh],
        &[Some("Piano Right Hand"), Some("Piano Left Hand")],
        &tempo_changes,
    )
}

/// Generates and immediately parses the built-in expressive piano demo piece.
pub fn generate_expressive_piano_demo() -> Result<LoadedSmf, MidiError> {
    let bytes = generate_expressive_piano_demo_smf()?;
    load_smf_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smf::SmfFormat;
    use msk_core::ParsedMidiMessage;

    #[test]
    fn piano_demo_is_polyphonic_has_tempo_changes_pedal_and_dynamics() -> Result<(), MidiError> {
        let loaded = generate_expressive_piano_demo()?;
        assert_eq!(loaded.format, SmfFormat::Format1);
        assert_eq!(loaded.ppqn, EXPORT_PPQN);
        assert_eq!(loaded.track_count, 2);
        assert!(loaded.tempo_map.changes().len() >= 5);
        assert!(loaded.notes.len() >= 90);
        assert!(loaded.duration_us >= 20_000_000);

        // Verify both tracks have notes.
        assert!(loaded.notes.iter().any(|n| n.track_index == 0));
        assert!(loaded.notes.iter().any(|n| n.track_index == 1));

        // Verify wide velocity dynamic range.
        let min_v = loaded
            .notes
            .iter()
            .map(|n| n.velocity_norm)
            .fold(1.0_f32, f32::min);
        let max_v = loaded
            .notes
            .iter()
            .map(|n| n.velocity_norm)
            .fold(0.0_f32, f32::max);
        assert!(max_v - min_v > 0.45);

        // Verify continuous CC64 sustain pedal activity (including half-pedal intermediate values).
        let cc64_values: Vec<u8> = loaded
            .events
            .iter()
            .filter_map(|e| match e.event.parse() {
                ParsedMidiMessage::ControlChange {
                    controller: CC_SUSTAIN,
                    value,
                    ..
                } => Some(value),
                _ => None,
            })
            .collect();
        assert!(cc64_values.len() >= 20);
        assert!(cc64_values.iter().any(|&v| v > 0 && v < 100));
        Ok(())
    }
}

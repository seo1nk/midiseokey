//! SoundFont 2 (`.sf2`) synthesizer processor powered by Pure Rust `rustysynth`.
//!
//! Runs completely allocation-free inside [`RealtimeAudioProcessor::process`] once prepared,
//! using sample-accurate sub-slice rendering around each MIDI event offset.

use crate::error::PluginError;
use crate::processor::{
    PluginCategory, PluginEventKind, PluginFormat, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};
use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};
use std::fs::File;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

/// Pure Rust SoundFont 2 (`.sf2`) instrument processor backed by [`rustysynth::Synthesizer`].
pub struct SoundFontProcessor {
    name: String,
    soundfont: Arc<SoundFont>,
    synth: Synthesizer,
    sample_rate: i32,
}

impl SoundFontProcessor {
    /// Creates a [`SoundFontProcessor`] from an already-loaded [`Arc<SoundFont>`].
    pub fn from_soundfont(
        name: impl Into<String>,
        soundfont: Arc<SoundFont>,
        sample_rate: u32,
    ) -> Result<Self, PluginError> {
        let sr = i32::try_from(sample_rate).unwrap_or(48_000).max(8_000);
        let settings = SynthesizerSettings::new(sr);
        let synth = Synthesizer::new(&soundfont, &settings)
            .map_err(|e| PluginError::SoundFontLoad(e.to_string()))?;
        Ok(Self {
            name: name.into(),
            soundfont,
            synth,
            sample_rate: sr,
        })
    }

    /// Loads a SoundFont (`.sf2`) from an in-memory byte slice.
    pub fn from_sf2_bytes(
        name: impl Into<String>,
        bytes: &[u8],
        sample_rate: u32,
    ) -> Result<Self, PluginError> {
        let mut cursor = Cursor::new(bytes);
        let sf = SoundFont::new(&mut cursor)
            .map_err(|e| PluginError::SoundFontLoad(e.to_string()))?;
        Self::from_soundfont(name, Arc::new(sf), sample_rate)
    }

    /// Loads a SoundFont (`.sf2`) from disk.
    pub fn from_sf2_file(path: impl AsRef<Path>, sample_rate: u32) -> Result<Self, PluginError> {
        let p = path.as_ref();
        let mut file = File::open(p)?;
        let sf = SoundFont::new(&mut file)
            .map_err(|e| PluginError::SoundFontLoad(e.to_string()))?;
        let display_name = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "SoundFont Synth".to_owned());
        Self::from_soundfont(display_name, Arc::new(sf), sample_rate)
    }

    /// Returns a shared reference to the underlying loaded [`SoundFont`].
    #[must_use]
    pub fn soundfont(&self) -> &Arc<SoundFont> {
        &self.soundfont
    }

    /// Returns the number of presets contained in the loaded SoundFont.
    #[must_use]
    pub fn preset_count(&self) -> usize {
        self.soundfont.get_presets().len()
    }

    #[inline]
    fn dispatch_event(&mut self, kind: PluginEventKind) {
        match kind {
            PluginEventKind::NoteOn {
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                let vel_u7 = ((velocity_norm.clamp(0.0, 1.0) * 127.0).round() as i32).clamp(0, 127);
                if vel_u7 == 0 {
                    self.synth.note_off(i32::from(channel & 0x0F), i32::from(pitch & 0x7F));
                } else {
                    self.synth.note_on(
                        i32::from(channel & 0x0F),
                        i32::from(pitch & 0x7F),
                        vel_u7,
                    );
                }
            }
            PluginEventKind::NoteOff { channel, pitch, .. } => {
                self.synth
                    .note_off(i32::from(channel & 0x0F), i32::from(pitch & 0x7F));
            }
            PluginEventKind::ControlChange {
                channel,
                controller,
                value,
            } => {
                self.synth.process_midi_message(
                    i32::from(channel & 0x0F),
                    0xB0,
                    i32::from(controller & 0x7F),
                    i32::from(value & 0x7F),
                );
            }
            PluginEventKind::PitchBend { channel, value } => {
                let clamped = value.min(16_383);
                let lsb = i32::from(clamped & 0x7F);
                let msb = i32::from((clamped >> 7) & 0x7F);
                self.synth
                    .process_midi_message(i32::from(channel & 0x0F), 0xE0, lsb, msb);
            }
            PluginEventKind::ProgramChange { channel, program } => {
                self.synth.process_midi_message(
                    i32::from(channel & 0x0F),
                    0xC0,
                    i32::from(program & 0x7F),
                    0,
                );
            }
            PluginEventKind::ChannelPressure { channel, pressure } => {
                self.synth.process_midi_message(
                    i32::from(channel & 0x0F),
                    0xD0,
                    i32::from(pressure & 0x7F),
                    0,
                );
            }
            PluginEventKind::PolyPressure {
                channel,
                pitch,
                pressure,
            } => {
                self.synth.process_midi_message(
                    i32::from(channel & 0x0F),
                    0xA0,
                    i32::from(pitch & 0x7F),
                    i32::from(pressure & 0x7F),
                );
            }
            PluginEventKind::ParameterChange {
                param_id: 0,
                normalized_value,
            } => {
                self.synth
                    .set_master_volume((normalized_value as f32).clamp(0.0, 1.0));
            }
            PluginEventKind::ParameterChange { .. } => {}
        }
    }
}

impl RealtimeAudioProcessor for SoundFontProcessor {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }

    fn format(&self) -> PluginFormat {
        PluginFormat::SoundFont
    }

    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, max_block_frames)?;
        let sr = (sample_rate.round() as i32).max(8_000);
        if sr != self.sample_rate {
            let settings = SynthesizerSettings::new(sr);
            self.synth = Synthesizer::new(&self.soundfont, &settings)
                .map_err(|e| PluginError::SoundFontLoad(e.to_string()))?;
            self.sample_rate = sr;
        } else {
            self.synth.reset();
        }
        Ok(())
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        _transport: &ProcessTransportContext,
    ) {
        let frames = left.len().min(right.len());
        if frames == 0 {
            return;
        }

        let mut cursor = 0_usize;
        for ev in events {
            let offset = (ev.sample_offset as usize).min(frames);
            if offset > cursor {
                self.synth
                    .render(&mut left[cursor..offset], &mut right[cursor..offset]);
                cursor = offset;
            }
            self.dispatch_event(ev.kind);
        }
        if cursor < frames {
            self.synth
                .render(&mut left[cursor..frames], &mut right[cursor..frames]);
        }
    }

    fn reset(&mut self) {
        self.synth.reset();
    }

    fn parameter_count(&self) -> usize {
        1
    }

    fn set_parameter(&mut self, param_id: u32, normalized_value: f64) {
        if param_id == 0 {
            self.synth
                .set_master_volume((normalized_value as f32).clamp(0.0, 1.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(id);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
    }

    fn push_list(out: &mut Vec<u8>, list_type: &[u8; 4], children: &[u8]) {
        let mut payload = Vec::with_capacity(4 + children.len());
        payload.extend_from_slice(list_type);
        payload.extend_from_slice(children);
        push_chunk(out, b"LIST", &payload);
    }

    fn fixed_name_20(s: &str) -> [u8; 20] {
        let mut buf = [0_u8; 20];
        let bytes = s.as_bytes();
        let n = bytes.len().min(19);
        buf[..n].copy_from_slice(&bytes[..n]);
        buf
    }

    /// Builds a valid minimal in-memory SoundFont 2 (`.sf2`) with a looped 440 Hz sine sample.
    fn build_minimal_test_sf2() -> Vec<u8> {
        let sample_rate = 44_100_u32;
        let num_samples = 200_u32; // ~2 cycles at 440 Hz

        // 1. INFO LIST
        let mut info_children = Vec::new();
        push_chunk(&mut info_children, b"ifil", &[2, 0, 1, 0]); // SF2 2.01
        push_chunk(&mut info_children, b"isng", b"EMU8000\0");
        push_chunk(&mut info_children, b"INAM", b"TestSine\0\0");

        // 2. sdta LIST (16-bit PCM sample data + 46 zero padding samples per SF2 spec)
        let mut smpl_bytes = Vec::with_capacity(((num_samples + 46) * 2) as usize);
        for i in 0..num_samples {
            let phase = (i as f32) * core::f32::consts::TAU * 440.0 / (sample_rate as f32);
            let s = (phase.sin() * 28_000.0) as i16;
            smpl_bytes.extend_from_slice(&s.to_le_bytes());
        }
        for _ in 0..46 {
            smpl_bytes.extend_from_slice(&0_i16.to_le_bytes());
        }
        let mut sdta_children = Vec::new();
        push_chunk(&mut sdta_children, b"smpl", &smpl_bytes);

        // 3. pdta LIST
        let mut pdta_children = Vec::new();

        // phdr: 2 records (1 preset + EOP), 38 bytes each
        let mut phdr = Vec::new();
        phdr.extend_from_slice(&fixed_name_20("Test Piano"));
        phdr.extend_from_slice(&0_u16.to_le_bytes()); // preset 0
        phdr.extend_from_slice(&0_u16.to_le_bytes()); // bank 0
        phdr.extend_from_slice(&0_u16.to_le_bytes()); // pbag idx 0
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        phdr.extend_from_slice(&fixed_name_20("EOP"));
        phdr.extend_from_slice(&0_u16.to_le_bytes());
        phdr.extend_from_slice(&0_u16.to_le_bytes());
        phdr.extend_from_slice(&1_u16.to_le_bytes()); // pbag idx 1
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        phdr.extend_from_slice(&0_u32.to_le_bytes());
        push_chunk(&mut pdta_children, b"phdr", &phdr);

        // pbag: 2 records (4 bytes each)
        let mut pbag = Vec::new();
        pbag.extend_from_slice(&0_u16.to_le_bytes()); // gen idx 0
        pbag.extend_from_slice(&0_u16.to_le_bytes()); // mod idx 0
        pbag.extend_from_slice(&1_u16.to_le_bytes()); // gen idx 1
        pbag.extend_from_slice(&0_u16.to_le_bytes());
        push_chunk(&mut pdta_children, b"pbag", &pbag);

        // pmod: 1 terminal record (10 bytes)
        push_chunk(&mut pdta_children, b"pmod", &[0_u8; 10]);

        // pgen: 2 records (4 bytes each): instrument=0 (oper=41), terminal
        let mut pgen = Vec::new();
        pgen.extend_from_slice(&41_u16.to_le_bytes()); // instrument
        pgen.extend_from_slice(&0_u16.to_le_bytes()); // inst idx 0
        pgen.extend_from_slice(&0_u32.to_le_bytes()); // terminal
        push_chunk(&mut pdta_children, b"pgen", &pgen);

        // inst: 2 records (22 bytes each)
        let mut inst = Vec::new();
        inst.extend_from_slice(&fixed_name_20("SineInst"));
        inst.extend_from_slice(&0_u16.to_le_bytes());
        inst.extend_from_slice(&fixed_name_20("EOI"));
        inst.extend_from_slice(&1_u16.to_le_bytes());
        push_chunk(&mut pdta_children, b"inst", &inst);

        // ibag: 2 records (4 bytes each)
        let mut ibag = Vec::new();
        ibag.extend_from_slice(&0_u16.to_le_bytes()); // gen idx 0
        ibag.extend_from_slice(&0_u16.to_le_bytes());
        ibag.extend_from_slice(&2_u16.to_le_bytes()); // gen idx 2
        ibag.extend_from_slice(&0_u16.to_le_bytes());
        push_chunk(&mut pdta_children, b"ibag", &ibag);

        // imod: 1 terminal record (10 bytes)
        push_chunk(&mut pdta_children, b"imod", &[0_u8; 10]);

        // igen: 3 records (4 bytes each): sampleModes=1 (loop, oper=54), sampleID=0 (oper=53), terminal
        let mut igen = Vec::new();
        igen.extend_from_slice(&54_u16.to_le_bytes()); // sampleModes = loop continuously
        igen.extend_from_slice(&1_u16.to_le_bytes());
        igen.extend_from_slice(&53_u16.to_le_bytes()); // sampleID = 0
        igen.extend_from_slice(&0_u16.to_le_bytes());
        igen.extend_from_slice(&0_u32.to_le_bytes()); // terminal
        push_chunk(&mut pdta_children, b"igen", &igen);

        // shdr: 2 records (46 bytes each)
        let mut shdr = Vec::new();
        shdr.extend_from_slice(&fixed_name_20("Sine440"));
        shdr.extend_from_slice(&0_u32.to_le_bytes()); // start
        shdr.extend_from_slice(&num_samples.to_le_bytes()); // end
        shdr.extend_from_slice(&0_u32.to_le_bytes()); // loop start
        shdr.extend_from_slice(&100_u32.to_le_bytes()); // loop end (~1 cycle)
        shdr.extend_from_slice(&sample_rate.to_le_bytes()); // sample rate
        shdr.push(69); // original pitch A4
        shdr.push(0); // pitch correction
        shdr.extend_from_slice(&0_u16.to_le_bytes()); // sample link
        shdr.extend_from_slice(&1_u16.to_le_bytes()); // monoSample = 1
        // EOS record
        shdr.extend_from_slice(&fixed_name_20("EOS"));
        shdr.extend_from_slice(&[0_u8; 26]);
        push_chunk(&mut pdta_children, b"shdr", &shdr);

        let mut riff_body = Vec::new();
        riff_body.extend_from_slice(b"sfbk");
        push_list(&mut riff_body, b"INFO", &info_children);
        push_list(&mut riff_body, b"sdta", &sdta_children);
        push_list(&mut riff_body, b"pdta", &pdta_children);

        let mut out = Vec::new();
        push_chunk(&mut out, b"RIFF", &riff_body);
        out
    }

    #[test]
    fn soundfont_processor_loads_and_renders_sample_accurate_audio() -> Result<(), PluginError> {
        let sf2_bytes = build_minimal_test_sf2();
        let mut proc = SoundFontProcessor::from_sf2_bytes("Minimal SF2", &sf2_bytes, 48_000)?;
        assert_eq!(proc.preset_count(), 1);
        proc.prepare(48_000.0, 512)?;

        let ctx = ProcessTransportContext::new(48_000.0);
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];
        proc.process(
            &mut l,
            &mut r,
            &[SampleAccurateEvent::note_on(64, 0, 69, 0.9)],
            &ctx,
        );

        assert!(l[..64].iter().all(|&s| s == 0.0));
        let energy: f32 = l[64..].iter().map(|s| s * s).sum();
        assert!(energy > 1e-4, "expected audible SoundFont output, energy={energy}");
        assert!(l.iter().all(|s| s.is_finite()));
        assert!(r.iter().all(|s| s.is_finite()));
        Ok(())
    }
}

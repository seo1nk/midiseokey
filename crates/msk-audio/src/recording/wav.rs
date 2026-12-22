//! One stereo WAV file, kept under a temporary name until it is finished.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const HEADER: u64 = 80;
const FLUSH_BYTES: usize = 64 * 1024;
// RIFF sizes are 32-bit and cover everything after the first eight bytes.
const MAX_DATA: u64 = u32::MAX as u64 - HEADER;

/// Sample encoding of a recorded WAV file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WavFormat {
    /// 24-bit integer PCM. Levels above 0 dBFS are clipped.
    #[default]
    Pcm24,
    /// 32-bit floating point. Levels above 0 dBFS are preserved.
    Float32,
}

impl WavFormat {
    const fn bytes(self) -> u64 {
        match self {
            Self::Pcm24 => 3,
            Self::Float32 => 4,
        }
    }

    const fn frame_bytes(self) -> u64 {
        self.bytes() * 2
    }

    // WAVE_FORMAT_EXTENSIBLE, as the specification asks of samples over 16 bits.
    fn header(self, rate: u32, frames: u64) -> Vec<u8> {
        let data = (frames * self.frame_bytes()) as u32;
        let bits = self.bytes() as u16 * 8;
        let tag: u16 = match self {
            Self::Pcm24 => 1,
            Self::Float32 => 3,
        };
        let mut h = Vec::with_capacity(HEADER as usize);
        h.extend(b"RIFF");
        h.extend((data + HEADER as u32 - 8).to_le_bytes());
        h.extend(b"WAVEfmt ");
        h.extend(40u32.to_le_bytes());
        h.extend(0xfffeu16.to_le_bytes());
        h.extend(2u16.to_le_bytes());
        h.extend(rate.to_le_bytes());
        h.extend((rate * self.frame_bytes() as u32).to_le_bytes());
        h.extend((self.frame_bytes() as u16).to_le_bytes());
        h.extend(bits.to_le_bytes());
        h.extend(22u16.to_le_bytes());
        h.extend(bits.to_le_bytes());
        h.extend(3u32.to_le_bytes()); // Front left and front right.
        h.extend(tag.to_le_bytes());
        h.extend(b"\0\0\0\0\x10\0\x80\0\0\xaa\0\x38\x9b\x71");
        h.extend(b"fact");
        h.extend(4u32.to_le_bytes());
        h.extend((frames as u32).to_le_bytes());
        h.extend(b"data");
        h.extend(data.to_le_bytes());
        h
    }
}

pub(super) struct WavFile {
    file: File,
    dir: PathBuf,
    name: String,
    part: PathBuf,
    format: WavFormat,
    rate: u32,
    frames: u64,
    buffer: Vec<u8>,
    clipped: bool,
}

impl WavFile {
    /// Unfinished as `name.wav.part`, then published as `name_0.wav`.
    pub fn create(dir: &Path, name: &str, format: WavFormat, rate: u32) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let part = dir.join(format!("{name}.wav.part"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        file.write_all(&format.header(rate, 0))?;
        Ok(Self {
            file,
            dir: dir.into(),
            name: name.into(),
            part,
            format,
            rate,
            frames: 0,
            buffer: Vec::with_capacity(FLUSH_BYTES + 8192),
            clipped: false,
        })
    }

    pub fn clipped(&self) -> bool {
        self.clipped
    }

    pub fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        self.reserve(left.len() as u64)?;
        for sample in left.iter().zip(right).flat_map(|(&l, &r)| [l, r]) {
            match self.format {
                WavFormat::Float32 => self.buffer.extend(sample.to_le_bytes()),
                WavFormat::Pcm24 => {
                    // The cast maps NaN to silence.
                    let value = (sample * 8_388_608.).round() as i32;
                    let limited = value.clamp(-8_388_608, 8_388_607);
                    // Full scale itself rounds one step over. That is not a clip.
                    self.clipped |= sample.abs() > 1.;
                    self.buffer.extend(&limited.to_le_bytes()[..3]);
                }
            }
        }
        self.flush(FLUSH_BYTES)
    }

    pub fn silence(&mut self, frames: u64) -> io::Result<()> {
        self.reserve(frames)?;
        let mut bytes = frames * self.format.frame_bytes();
        while bytes > 0 {
            let part = bytes.min(FLUSH_BYTES as u64);
            self.buffer.resize(self.buffer.len() + part as usize, 0);
            self.flush(FLUSH_BYTES)?;
            bytes -= part;
        }
        Ok(())
    }

    fn reserve(&mut self, frames: u64) -> io::Result<()> {
        if (self.frames + frames) * self.format.frame_bytes() > MAX_DATA {
            return Err(io::Error::other("the file reached the 4 GB limit of WAV"));
        }
        self.frames += frames;
        Ok(())
    }

    fn flush(&mut self, over: usize) -> io::Result<()> {
        if self.buffer.len() >= over {
            self.file.write_all(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }

    /// Keep the first `frames` and publish them as a finished recording.
    /// Without `sync` the data survives a process exit but not a power cut.
    pub fn finish(&mut self, frames: u64, sync: bool) -> io::Result<PathBuf> {
        self.flush(1)?;
        self.frames = self.frames.min(frames);
        self.seal(".wav", sync)
    }

    /// Publish what reached the disk, up to `frames`, under a name that says so.
    /// If even that fails, point to the unfinished file.
    pub fn abandon(mut self, frames: u64) -> Option<PathBuf> {
        let _ = self.flush(1);
        let stored = self.file.metadata().map_or(0, |m| m.len());
        self.frames = self
            .frames
            .min(frames)
            .min(stored.saturating_sub(HEADER) / self.format.frame_bytes());
        if self.frames == 0 {
            return fs::remove_file(&self.part).err().map(|_| self.part);
        }
        Some(self.seal(".incomplete.wav", true).unwrap_or(self.part))
    }

    pub fn discard(self) {
        let _ = fs::remove_file(&self.part);
    }

    fn seal(&mut self, suffix: &str, sync: bool) -> io::Result<PathBuf> {
        self.file
            .set_len(HEADER + self.frames * self.format.frame_bytes())?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file
            .write_all(&self.format.header(self.rate, self.frames))?;
        if sync {
            self.file.sync_all()?;
        }
        let mut id = 0;
        loop {
            let path = self.dir.join(format!("{}_{id}{suffix}", self.name));
            if !path.try_exists()? {
                fs::rename(&self.part, &path)?;
                return Ok(path);
            }
            id += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn header_and_samples_match_the_specification() -> TestResult {
        let dir = tempfile::tempdir()?;
        let left = [0., 0.5, -1., 1.];
        let right = [f32::NAN, -0.5, 1.5, -1.5];
        let mut pcm = WavFile::create(dir.path(), "rec_7", WavFormat::Pcm24, 48_000)?;
        pcm.write(&left[..2], &right[..2])?;
        assert!(!pcm.clipped());
        pcm.write(&left[2..], &right[2..])?;
        assert!(pcm.clipped());
        assert!(dir.path().join("rec_7.wav.part").exists());
        let path = pcm.finish(4, true)?;
        assert_eq!(path, dir.path().join("rec_7_0.wav"));
        assert!(!dir.path().join("rec_7.wav.part").exists());
        let b = fs::read(path)?;
        assert_eq!(b.len(), 80 + 4 * 6);
        assert_eq!(&b[..4], b"RIFF");
        assert_eq!(b[4..8], (b.len() as u32 - 8).to_le_bytes());
        assert_eq!(b[24..28], 48_000u32.to_le_bytes());
        assert_eq!(b[28..32], 288_000u32.to_le_bytes());
        assert_eq!((b[32], b[34], b[44]), (6, 24, 1));
        assert_eq!(b[76..80], 24u32.to_le_bytes());
        assert_eq!(b[80..86], [0; 6]);
        assert_eq!(b[86..92], [0, 0, 0x40, 0, 0, 0xc0]);
        assert_eq!(b[92..98], [0, 0, 0x80, 0xff, 0xff, 0x7f]);
        assert_eq!(b[98..], [0xff, 0xff, 0x7f, 0, 0, 0x80]);

        // The same stamp never overwrites, and float keeps levels over 0 dBFS.
        let mut float = WavFile::create(dir.path(), "rec_7", WavFormat::Float32, 44_100)?;
        float.write(&[2.], &[-3.])?;
        float.silence(20_000)?;
        let path = float.finish(2, false)?;
        assert_eq!(path, dir.path().join("rec_7_1.wav"));
        let b = fs::read(path)?;
        assert_eq!((b.len(), b[34], b[44]), (80 + 16, 32, 3));
        assert_eq!(b[80..84], 2f32.to_le_bytes());
        assert_eq!(b[84..88], (-3f32).to_le_bytes());
        assert_eq!(b[88..], [0; 8]);
        Ok(())
    }

    #[test]
    fn a_failed_write_is_never_published_as_a_finished_file() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut wav = WavFile::create(dir.path(), "rec_1", WavFormat::Pcm24, 48_000)?;
        wav.silence(48_000)?;
        // A handle that rejects writes stands in for a full disk.
        wav.file = File::open(&wav.part)?;
        assert!(wav.silence(48_000).is_err());
        let part = wav.part.clone();
        assert_eq!(wav.abandon(u64::MAX), Some(part));

        let mut wav = WavFile::create(dir.path(), "rec_2", WavFormat::Pcm24, 48_000)?;
        wav.silence(100)?;
        wav.frames += 5; // Accepted but never stored.
        let path = wav.abandon(u64::MAX).ok_or("missing remainder")?;
        assert_eq!(path, dir.path().join("rec_2_0.incomplete.wav"));
        assert_eq!(fs::metadata(path)?.len(), 80 + 600);

        let empty = WavFile::create(dir.path(), "rec_3", WavFormat::Pcm24, 48_000)?;
        assert_eq!(empty.abandon(u64::MAX), None);
        assert!(!dir.path().join("rec_3.wav.part").exists());
        Ok(())
    }

    #[test]
    fn stop_before_the_sizes_overflow() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut wav = WavFile::create(dir.path(), "rec_1", WavFormat::Pcm24, 48_000)?;
        wav.frames = MAX_DATA / 6 - 1;
        wav.silence(1)?;
        assert!(wav.silence(1).is_err());
        assert!(wav.write(&[0.], &[0.]).is_err());
        Ok(())
    }
}

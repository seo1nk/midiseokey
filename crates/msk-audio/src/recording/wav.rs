//! One stereo WAV file, kept under a temporary name until it is finished.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const HEADER: u64 = 116;
/// The part of the header that never changes while a file grows.
const FORMAT_CHUNK: std::ops::Range<usize> = 48..96;
const FLUSH_BYTES: usize = 64 * 1024;
pub(crate) const UNFINISHED: &str = ".wav.part";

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
    // RIFF sizes have 32 bits. Space reserved in a JUNK chunk lets a file that
    // outgrows them become RF64 (EBU Tech 3306) without moving any audio.
    fn header(self, rate: u32, frames: u64) -> Vec<u8> {
        let data = frames * self.frame_bytes();
        let riff = data + HEADER - 8;
        let large = riff > u64::from(u32::MAX);
        let short = |size: u64| {
            u32::try_from(size)
                .ok()
                .filter(|_| !large)
                .unwrap_or(u32::MAX)
        };
        let bits = self.bytes() as u16 * 8;
        let tag: u16 = match self {
            Self::Pcm24 => 1,
            Self::Float32 => 3,
        };
        let mut h = Vec::with_capacity(HEADER as usize);
        h.extend(if large { b"RF64" } else { b"RIFF" });
        h.extend(short(riff).to_le_bytes());
        h.extend(b"WAVE");
        h.extend(if large { b"ds64" } else { b"JUNK" });
        h.extend(28u32.to_le_bytes());
        for size in [riff, data, frames] {
            h.extend(if large { size } else { 0 }.to_le_bytes());
        }
        h.extend(0u32.to_le_bytes());
        h.extend(b"fmt ");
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
        h.extend(short(frames).to_le_bytes());
        h.extend(b"data");
        h.extend(short(data).to_le_bytes());
        h
    }

    /// Reads back the encoding and rate of a file started by this module.
    fn identify(header: &[u8]) -> Option<(Self, u32)> {
        let rate = u32::from_le_bytes(header.get(60..64)?.try_into().ok()?);
        // Beyond any device, and small enough for the byte rate field.
        if rate == 0 || rate > 1_000_000 {
            return None;
        }
        [Self::Pcm24, Self::Float32]
            .into_iter()
            .find(|f| header.get(FORMAT_CHUNK) == f.header(rate, 0).get(FORMAT_CHUNK))
            .map(|format| (format, rate))
    }
}

/// One sample as a little-endian 24-bit integer, limited at full scale.
#[must_use]
pub fn pcm24(sample: f32) -> [u8; 3] {
    // The cast maps NaN to silence.
    let value = (sample * 8_388_608.).round() as i32;
    let [a, b, c, _] = value.clamp(-8_388_608, 8_388_607).to_le_bytes();
    [a, b, c]
}

/// Holds the file for as long as it is in use, so that another copy of the app
/// cannot mistake it for the remains of a crash. Fails if one has it open.
pub fn open_exclusive(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Others may read, and we may rename. Nobody else may write.
        options.share_mode(1 | 4);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    if let Err(err) = rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        && !create
    {
        // Some network drives cannot lock. That must not prevent a recording.
        return Err(err.into());
    }
    Ok(file)
}

// Some network drives cannot flush to the medium. The audio is written anyway.
fn settle(synced: io::Result<()>) -> io::Result<()> {
    match synced {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// Recordings that a crash or power cut left behind in `dir`. Call this before
/// starting a take, then pass each to [`recover_wav`] away from the UI.
#[must_use]
pub fn unfinished_wavs(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str());
            name.is_some_and(|n| n.starts_with("rec_") && n.ends_with(UNFINISHED))
        })
        .collect();
    found.sort();
    found
}

/// Repairs the header from the real file length and publishes the audio as
/// `*.recovered.wav`. Returns its length, or `None` if there is no audio in it
/// or another copy of the app is still recording it or has just recovered it.
/// On failure the unfinished file is kept.
pub fn recover_wav(part: &Path) -> io::Result<Option<(PathBuf, Duration)>> {
    match recover(part) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other,
    }
}

fn recover(part: &Path) -> io::Result<Option<(PathBuf, Duration)>> {
    let mut file = match open_exclusive(part, false) {
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        // ERROR_SHARING_VIOLATION
        Err(err) if cfg!(windows) && err.raw_os_error() == Some(32) => return Ok(None),
        other => other?,
    };
    let stored = file.metadata()?.len();
    if stored <= HEADER {
        fs::remove_file(part)?;
        return Ok(None);
    }
    let mut header = [0; HEADER as usize];
    file.read_exact(&mut header)?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "the file header is damaged");
    let (format, rate) = WavFormat::identify(&header).ok_or_else(invalid)?;
    let name = part
        .file_name()
        .and_then(|n| n.to_str()?.strip_suffix(UNFINISHED))
        .ok_or_else(invalid)?;
    let mut wav = WavFile {
        file,
        dir: part.parent().unwrap_or(Path::new("")).into(),
        name: name.into(),
        part: part.into(),
        format,
        rate,
        // A torn last frame is dropped.
        frames: (stored - HEADER) / format.frame_bytes(),
        buffer: Vec::new(),
        clipped: false,
    };
    if wav.frames == 0 {
        wav.discard();
        return Ok(None);
    }
    let length = Duration::from_secs_f64(wav.frames as f64 / f64::from(rate));
    Ok(Some((wav.seal(".recovered.wav", true)?, length)))
}

pub(crate) struct WavFile {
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
        let part = dir.join(format!("{name}{UNFINISHED}"));
        let mut file = open_exclusive(&part, true)?;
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
        self.frames += left.len() as u64;
        for sample in left.iter().zip(right).flat_map(|(&l, &r)| [l, r]) {
            match self.format {
                WavFormat::Float32 => self.buffer.extend(sample.to_le_bytes()),
                WavFormat::Pcm24 => {
                    // Full scale itself rounds one step over. That is not a clip.
                    self.clipped |= sample.abs() > 1.;
                    self.buffer.extend(pcm24(sample));
                }
            }
        }
        self.flush(FLUSH_BYTES)
    }

    pub fn silence(&mut self, frames: u64) -> io::Result<()> {
        self.frames += frames;
        let mut bytes = frames * self.format.frame_bytes();
        while bytes > 0 {
            let part = bytes.min(FLUSH_BYTES as u64);
            self.buffer.resize(self.buffer.len() + part as usize, 0);
            self.flush(FLUSH_BYTES)?;
            bytes -= part;
        }
        Ok(())
    }

    /// Makes everything so far a valid file, in case nothing more follows.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.flush(1)?;
        // The header must never promise audio that a power cut could take.
        settle(self.file.sync_data())?;
        let end = self.file.stream_position()?;
        self.write_header()?;
        self.file.seek(SeekFrom::Start(end))?;
        Ok(())
    }

    fn write_header(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file
            .write_all(&self.format.header(self.rate, self.frames))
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

    /// Publish everything under exactly this name, replacing an older file.
    pub fn publish(mut self, path: &Path) -> io::Result<()> {
        let written = self.flush(1).and_then(|()| self.close());
        if let Err(err) = written.and_then(|()| fs::rename(&self.part, path)) {
            self.discard();
            return Err(err);
        }
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        self.write_header()?;
        settle(self.file.sync_all())
    }

    pub fn discard(self) {
        let _ = fs::remove_file(&self.part);
    }

    fn seal(&mut self, suffix: &str, sync: bool) -> io::Result<PathBuf> {
        self.file
            .set_len(HEADER + self.frames * self.format.frame_bytes())?;
        self.write_header()?;
        if sync {
            settle(self.file.sync_all())?;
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
        assert_eq!(b.len(), 116 + 4 * 6);
        assert_eq!(&b[..4], b"RIFF");
        assert_eq!(b[4..8], (b.len() as u32 - 8).to_le_bytes());
        assert_eq!(b[60..64], 48_000u32.to_le_bytes());
        assert_eq!(b[64..68], 288_000u32.to_le_bytes());
        assert_eq!((b[68], b[70], b[80]), (6, 24, 1));
        assert_eq!(b[112..116], 24u32.to_le_bytes());
        assert_eq!(b[116..122], [0; 6]);
        assert_eq!(b[122..128], [0, 0, 0x40, 0, 0, 0xc0]);
        assert_eq!(b[128..134], [0, 0, 0x80, 0xff, 0xff, 0x7f]);
        assert_eq!(b[134..], [0xff, 0xff, 0x7f, 0, 0, 0x80]);

        // The same stamp never overwrites, and float keeps levels over 0 dBFS.
        let mut float = WavFile::create(dir.path(), "rec_7", WavFormat::Float32, 44_100)?;
        float.write(&[2.], &[-3.])?;
        float.silence(20_000)?;
        let path = float.finish(2, false)?;
        assert_eq!(path, dir.path().join("rec_7_1.wav"));
        let b = fs::read(path)?;
        assert_eq!((b.len(), b[70], b[80]), (116 + 16, 32, 3));
        assert_eq!(b[116..120], 2f32.to_le_bytes());
        assert_eq!(b[120..124], (-3f32).to_le_bytes());
        assert_eq!(b[124..], [0; 8]);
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
        assert_eq!(fs::metadata(path)?.len(), 116 + 600);

        let empty = WavFile::create(dir.path(), "rec_3", WavFormat::Pcm24, 48_000)?;
        assert_eq!(empty.abandon(u64::MAX), None);
        assert!(!dir.path().join("rec_3.wav.part").exists());
        Ok(())
    }

    #[test]
    fn files_over_4_gib_switch_to_rf64_in_place() -> TestResult {
        let dir = tempfile::tempdir()?;
        let limit = (u64::from(u32::MAX) - (HEADER - 8)) / 6;
        for frames in [limit, limit + 1, 3 * limit] {
            let mut wav = WavFile::create(dir.path(), "rec_1", WavFormat::Pcm24, 48_000)?;
            // A sparse file stands in for hours of audio.
            wav.file.set_len(HEADER + frames * 6)?;
            wav.file.seek(SeekFrom::End(0))?;
            wav.frames = frames;
            wav.checkpoint()?;
            wav.write(&[1.], &[1.])?;
            let path = wav.finish(frames + 1, false)?;
            let mut file = File::open(&path)?;
            let mut h = [0; HEADER as usize];
            file.read_exact(&mut h)?;
            let long = |at: usize| h[at..at + 8].try_into().map(u64::from_le_bytes);
            let data = (frames + 1) * 6;
            assert_eq!(file.metadata()?.len(), HEADER + data);
            assert_eq!((&h[..4], &h[12..16]), (&b"RF64"[..], &b"ds64"[..]));
            assert_eq!((long(20)?, long(28)?), (data + HEADER - 8, data));
            assert_eq!(long(36)?, frames + 1);
            assert_eq!((&h[4..8], &h[112..]), (&[0xff; 4][..], &[0xff; 4][..]));
            let mut last = [0; 6];
            file.seek(SeekFrom::End(-6))?;
            file.read_exact(&mut last)?;
            assert_eq!(last, [0xff, 0xff, 0x7f, 0xff, 0xff, 0x7f]);
        }
        let last_small = WavFormat::Pcm24.header(48_000, limit);
        assert_eq!(
            (&last_small[..4], &last_small[12..16]),
            (&b"RIFF"[..], &b"JUNK"[..])
        );
        Ok(())
    }

    #[test]
    fn a_checkpoint_is_a_valid_file_and_recording_continues_after_it() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut wav = WavFile::create(dir.path(), "rec_1", WavFormat::Float32, 48_000)?;
        for value in [0.25, 0.5] {
            wav.write(&[value; 10], &[value; 10])?;
            wav.checkpoint()?;
        }
        let copy = fs::read(&wav.part)?;
        assert_eq!(copy.len(), 116 + 160);
        assert_eq!(copy[112..116], 160u32.to_le_bytes());
        let b = fs::read(wav.finish(20, true)?)?;
        assert_eq!(b, copy);
        assert_eq!(b[116..120], 0.25f32.to_le_bytes());
        assert_eq!(b[272..276], 0.5f32.to_le_bytes());
        Ok(())
    }

    #[test]
    fn recovery_repairs_what_is_audio_and_leaves_everything_else() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut wav = WavFile::create(dir.path(), "rec_1_part2_右手", WavFormat::Pcm24, 48_000)?;
        wav.write(&[0.5; 48_000], &[0.5; 48_000])?;
        wav.flush(1)?;
        wav.file.write_all(&[1, 2, 3, 4])?; // A torn frame.
        let part = wav.part.clone();
        assert_eq!(unfinished_wavs(dir.path()), std::slice::from_ref(&part));
        #[cfg(unix)]
        assert_eq!(recover_wav(&part)?, None, "still recording");
        drop(wav);
        let (path, length) = recover_wav(&part)?.ok_or("nothing recovered")?;
        assert_eq!(path, dir.path().join("rec_1_part2_右手_0.recovered.wav"));
        assert_eq!(length, Duration::from_secs(1));
        let b = fs::read(&path)?;
        assert_eq!(b.len(), 116 + 48_000 * 6);
        assert_eq!(b[112..116], 288_000u32.to_le_bytes());
        assert!(!part.exists());
        assert_eq!(recover_wav(&part)?, None, "another copy was faster");

        // No audio yet, a damaged header, and files of other origin.
        drop(WavFile::create(
            dir.path(),
            "rec_2",
            WavFormat::Pcm24,
            48_000,
        )?);
        assert_eq!(recover_wav(&dir.path().join("rec_2.wav.part"))?, None);
        let damaged = dir.path().join("rec_3.wav.part");
        fs::write(&damaged, [7; 500])?;
        assert!(recover_wav(&damaged).is_err());
        assert_eq!(fs::read(&damaged)?, [7; 500]);
        fs::write(dir.path().join("mine.wav.part"), b"x")?;
        assert_eq!(unfinished_wavs(dir.path()), [damaged]);
        assert!(unfinished_wavs(&dir.path().join("missing")).is_empty());
        Ok(())
    }
}

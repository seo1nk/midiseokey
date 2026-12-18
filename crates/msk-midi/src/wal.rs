//! Crash-resilient append-only Write-Ahead Log (WAL) journal for live MIDI sessions.
//!
//! Periodically flushes live [`TimestampedMidiEvent`] batches to disk with per-frame CRC32
//! verification. If a third-party VST3/AU plugin crashes mid-write, [`recover_wal_file`]
//! salvages every intact frame up to the truncated or corrupted tail and can directly
//! reconstruct a `960 PPQN` Standard MIDI File.

use crate::error::MidiError;
use crate::smf::write_smf_960_from_events;
use msk_core::{DEFAULT_TEMPO_US_PER_QUARTER, TimestampedMidiEvent};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const WAL_MAGIC: [u8; 8] = *b"MSKWAL01";
const WAL_VERSION: u32 = 1;
const WAL_HEADER_SIZE: usize = 24;
const FRAME_MAGIC: u32 = 0x4D53_4B46; // "MSKF"
const FRAME_HEADER_SIZE: usize = 12; // magic(4) + count(4) + crc32(4)
const EVENT_WIRE_SIZE: usize = 16;

/// Summary produced when recovering a crash-recovery WAL file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecoveryReport {
    /// Unix epoch seconds stored in the WAL header.
    pub session_started_unix_sec: u64,
    /// Number of valid CRC-verified frames recovered.
    pub valid_frames: usize,
    /// All intact events recovered in chronological write order.
    pub events: Vec<TimestampedMidiEvent>,
    /// Trailing bytes ignored due to incomplete write or CRC mismatch (0 on clean shutdown).
    pub truncated_tail_bytes: usize,
}

pub(crate) fn open_locked(path: &Path, create: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Allow reads and our own unlink, but no competing writer.
        options.share_mode(1 | 4);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

/// Append-only WAL writer for crash-safe MIDI session persistence.
pub struct MidiWalWriter {
    writer: File,
    retry_offset: Option<u64>,
    events_written: u64,
}

impl MidiWalWriter {
    /// Creates a new WAL exclusively. Never truncates an existing session.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, MidiError> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        Self::create_in_directory(path.as_ref())
    }

    pub(crate) fn create_in_directory(path: &Path) -> Result<Self, MidiError> {
        let mut writer = open_locked(path, true)?;
        write_header(&mut writer)?;
        writer.sync_data()?;
        Ok(Self {
            writer,
            retry_offset: None,
            events_written: 0,
        })
    }

    /// Opens an existing WAL journal for appending, or creates a fresh one if absent or empty.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self, MidiError> {
        let p = path.as_ref();
        if !p.try_exists()? {
            return Self::create(p);
        }

        let mut file = open_locked(p, false)?;
        if file.metadata()?.len() == 0 {
            write_header(&mut file)?;
            file.sync_data()?;
            file.rewind()?;
        }
        let mut header_buf = [0_u8; WAL_HEADER_SIZE];
        file.read_exact(&mut header_buf)
            .map_err(|_| MidiError::InvalidWalHeader {
                reason: "file shorter than 24-byte header",
            })?;
        parse_header(&header_buf)?;
        file.seek(SeekFrom::End(0))?;

        Ok(Self {
            writer: file,
            retry_offset: None,
            events_written: 0,
        })
    }

    /// Appends a single MIDI event as a CRC-protected frame.
    pub fn append_event(&mut self, event: TimestampedMidiEvent) -> Result<(), MidiError> {
        self.append_batch(&[event])
    }

    /// Appends a batch of MIDI events as a single CRC-protected WAL frame.
    pub fn append_batch(&mut self, events: &[TimestampedMidiEvent]) -> Result<(), MidiError> {
        if events.is_empty() {
            return Ok(());
        }
        let count = u32::try_from(events.len()).map_err(|_| {
            MidiError::InvalidWalHeader {
                reason: "batch size exceeds u32::MAX",
            }
        })?;

        let mut payload = Vec::with_capacity(events.len() * EVENT_WIRE_SIZE);
        for &ev in events {
            encode_event_le(ev, &mut payload);
        }
        let crc = compute_frame_crc(count, &payload);

        // Never append behind a torn frame. Only the current writer's own
        // incomplete tail can be rolled back, never an earlier session.
        if let Some(offset) = self.retry_offset {
            self.writer.set_len(offset)?;
            self.writer.seek(SeekFrom::Start(offset))?;
        }
        self.retry_offset = Some(self.writer.stream_position()?);
        self.writer.write_all(&FRAME_MAGIC.to_le_bytes())?;
        self.writer.write_all(&count.to_le_bytes())?;
        self.writer.write_all(&crc.to_le_bytes())?;
        self.writer.write_all(&payload)?;
        self.retry_offset = None;
        self.events_written = self.events_written.saturating_add(events.len() as u64);
        Ok(())
    }

    /// Flushes buffered frames to the OS and calls `sync_data()` for crash durability.
    pub fn flush(&mut self) -> Result<(), MidiError> {
        self.writer.flush()?;
        self.writer.sync_data()?;
        Ok(())
    }

    /// Returns the number of events appended through this writer instance.
    #[inline]
    #[must_use]
    pub const fn events_written(&self) -> u64 {
        self.events_written
    }
}

/// Reads and recovers all valid CRC-verified frames from a WAL file on disk.
///
/// Any partial or corrupted trailing frame (e.g., from an abrupt process crash) is safely
/// ignored and counted in [`WalRecoveryReport::truncated_tail_bytes`].
pub fn recover_wal_file(path: impl AsRef<Path>) -> Result<WalRecoveryReport, MidiError> {
    let data = std::fs::read(path)?;
    recover_wal_bytes(&data)
}

/// Recovers all valid CRC-verified frames from an in-memory WAL byte slice.
pub fn recover_wal_bytes(data: &[u8]) -> Result<WalRecoveryReport, MidiError> {
    if data.len() < WAL_HEADER_SIZE {
        return Err(MidiError::InvalidWalHeader {
            reason: "WAL shorter than 24-byte header",
        });
    }
    let session_started_unix_sec = parse_header(&data[..WAL_HEADER_SIZE])?;

    let mut offset = WAL_HEADER_SIZE;
    let mut valid_frames = 0_usize;
    let mut events = Vec::new();

    while offset < data.len() {
        if data.len() - offset < FRAME_HEADER_SIZE {
            break;
        }
        let magic = read_u32_le(&data[offset..offset + 4]);
        if magic != FRAME_MAGIC {
            break;
        }
        let count = read_u32_le(&data[offset + 4..offset + 8]);
        let expected_crc = read_u32_le(&data[offset + 8..offset + 12]);

        let Some(payload_len) = (count as usize).checked_mul(EVENT_WIRE_SIZE) else {
            break;
        };
        let payload_start = offset + FRAME_HEADER_SIZE;
        let Some(frame_end) = payload_start.checked_add(payload_len) else {
            break;
        };
        if frame_end > data.len() {
            break;
        }

        let payload = &data[payload_start..frame_end];
        if compute_frame_crc(count, payload) != expected_crc {
            break;
        }

        events.reserve(count as usize);
        for chunk in payload.chunks_exact(EVENT_WIRE_SIZE) {
            events.push(decode_event_le(chunk));
        }

        valid_frames += 1;
        offset = frame_end;
    }

    let truncated_tail_bytes = data.len().saturating_sub(offset);
    Ok(WalRecoveryReport {
        session_started_unix_sec,
        valid_frames,
        events,
        truncated_tail_bytes,
    })
}

/// Recovers a WAL file and converts its events directly into a `960 PPQN` SMF byte vector.
/// Returns `Ok(None)` if the WAL contained zero valid events.
pub fn recover_wal_to_smf_960(path: impl AsRef<Path>) -> Result<Option<Vec<u8>>, MidiError> {
    let report = recover_wal_file(path)?;
    if report.events.is_empty() {
        return Ok(None);
    }
    let smf = write_smf_960_from_events(&report.events, DEFAULT_TEMPO_US_PER_QUARTER)?;
    Ok(Some(smf))
}

fn write_header<W: Write>(writer: &mut W) -> Result<(), MidiError> {
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    writer.write_all(&WAL_MAGIC)?;
    writer.write_all(&WAL_VERSION.to_le_bytes())?;
    writer.write_all(&0_u32.to_le_bytes())?;
    writer.write_all(&now_sec.to_le_bytes())?;
    Ok(())
}

fn parse_header(buf: &[u8]) -> Result<u64, MidiError> {
    if buf.len() < WAL_HEADER_SIZE {
        return Err(MidiError::InvalidWalHeader {
            reason: "header too short",
        });
    }
    if buf[0..8] != WAL_MAGIC {
        return Err(MidiError::InvalidWalHeader {
            reason: "unrecognized WAL magic bytes",
        });
    }
    let version = read_u32_le(&buf[8..12]);
    if version != WAL_VERSION {
        return Err(MidiError::InvalidWalHeader {
            reason: "unsupported WAL format version",
        });
    }
    Ok(read_u64_le(&buf[16..24]))
}

fn encode_event_le(ev: TimestampedMidiEvent, out: &mut Vec<u8>) {
    out.extend_from_slice(&ev.monotonic_us.to_le_bytes());
    out.extend_from_slice(&ev.bytes);
    out.push(ev.len);
    out.extend_from_slice(&ev.port_id.to_le_bytes());
    out.extend_from_slice(&ev.flags.to_le_bytes());
}

fn decode_event_le(chunk: &[u8]) -> TimestampedMidiEvent {
    TimestampedMidiEvent {
        monotonic_us: read_u64_le(&chunk[0..8]),
        bytes: [chunk[8], chunk[9], chunk[10]],
        len: chunk[11],
        port_id: read_u16_le(&chunk[12..14]),
        flags: read_u16_le(&chunk[14..16]),
    }
}

#[inline]
fn read_u16_le(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

#[inline]
fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[inline]
fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn compute_frame_crc(count: u32, payload: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    crc = crc32_ieee_update(crc, &count.to_le_bytes());
    crc = crc32_ieee_update(crc, payload);
    !crc
}

/// Pure-Rust IEEE 802.3 CRC32 (polynomial `0xEDB88320`) with zero external dependencies.
fn crc32_ieee_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::{CC_SUSTAIN, EVENT_FLAG_LIVE_INPUT};

    #[test]
    fn retry_after_torn_write_preserves_the_last_complete_frame() -> Result<(), MidiError> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("test.wal");
        let mut writer = MidiWalWriter::create(&path)?;
        let on = TimestampedMidiEvent::note_on(1, 0, 60, 90, 0, EVENT_FLAG_LIVE_INPUT);
        let off = TimestampedMidiEvent::note_off(2, 0, 60, 0, 0, EVENT_FLAG_LIVE_INPUT);
        writer.append_event(on)?;
        writer.flush()?;
        // Simulate write_all failing partway through a second frame.
        writer.retry_offset = Some(writer.writer.stream_position()?);
        writer.writer.write_all(&FRAME_MAGIC.to_le_bytes())?;
        writer.append_event(off)?;
        writer.flush()?;
        let recovered = recover_wal_file(path)?;
        assert_eq!(recovered.events, [on, off]);
        assert_eq!(recovered.truncated_tail_bytes, 0);
        Ok(())
    }

    #[test]
    fn wal_recovers_intact_frames_and_ignores_truncated_tail() -> Result<(), MidiError> {
        let mut temp_path = std::env::temp_dir();
        let unique = format!(
            "midiseokey_test_wal_{}_{}.wal",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        temp_path.push(unique);

        let batch1 = [
            TimestampedMidiEvent::note_on(1_000, 0, 60, 90, 1, EVENT_FLAG_LIVE_INPUT),
            TimestampedMidiEvent::control_change(2_000, 0, CC_SUSTAIN, 127, 1, EVENT_FLAG_LIVE_INPUT),
        ];
        let batch2 = [
            TimestampedMidiEvent::note_off(500_000, 0, 60, 40, 1, EVENT_FLAG_LIVE_INPUT),
            TimestampedMidiEvent::control_change(600_000, 0, CC_SUSTAIN, 0, 1, EVENT_FLAG_LIVE_INPUT),
        ];

        {
            let mut writer = MidiWalWriter::create(&temp_path)?;
            writer.append_batch(&batch1)?;
            writer.append_batch(&batch2)?;
            writer.flush()?;
        }

        // Simulate abrupt plugin crash leaving 19 garbage/partial bytes at EOF.
        {
            let mut f = OpenOptions::new().append(true).open(&temp_path)?;
            f.write_all(&FRAME_MAGIC.to_le_bytes())?;
            f.write_all(&5_u32.to_le_bytes())?;
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4, 5, 6, 7])?;
        }

        let report = recover_wal_file(&temp_path)?;
        assert_eq!(report.valid_frames, 2);
        assert_eq!(report.events.len(), 4);
        assert_eq!(report.events[0], batch1[0]);
        assert_eq!(report.events[3], batch2[1]);
        assert_eq!(report.truncated_tail_bytes, 19);

        let smf = recover_wal_to_smf_960(&temp_path)?;
        assert!(smf.is_some());

        let _ = std::fs::remove_file(&temp_path);
        Ok(())
    }
}

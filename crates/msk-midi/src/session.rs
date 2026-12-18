//! Session files owned exclusively by the recording worker.

use crate::{MidiError, MidiWalWriter, WalRecoveryReport, recover_wal_bytes};
use msk_core::TimestampedMidiEvent;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub(crate) fn save(dir: &Path, prefix: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    save_at(dir, prefix, bytes, unix_ms())
}

fn save_at(dir: &Path, prefix: &str, bytes: &[u8], ms: u128) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let mut id = 0_u64;
    loop {
        let path = dir.join(format!("{prefix}_{ms}_{id}.mid"));
        // Exclusive rename on macOS/Linux. On collision reuse the synced file.
        match tmp.persist_noclobber(&path) {
            Ok(_) => {
                #[cfg(unix)]
                File::open(dir)?.sync_all()?;
                return Ok(path);
            }
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                tmp = e.file;
                id += 1;
            }
            Err(e) => return Err(e.error),
        }
    }
}

/// An open session is locked until the worker exits. Unresolved candidates
/// stay locked through export so another process cannot discard a live WAL.
pub(crate) struct Candidate {
    pub path: PathBuf,
    pub report: Arc<WalRecoveryReport>,
    _lock: File,
}

impl Candidate {
    fn read(path: PathBuf) -> Result<Option<Self>, MidiError> {
        let mut file = match crate::wal::open_locked(&path, false) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            #[cfg(windows)]
            Err(err) if err.raw_os_error() == Some(32) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let report = recover_wal_bytes(&bytes)?;
        Ok((!report.events.is_empty()).then(|| Self {
            path,
            report: Arc::new(report),
            _lock: file,
        }))
    }
}

pub(crate) fn discover(dir: &Path, mut warn: impl FnMut(MidiError)) -> io::Result<Vec<Candidate>> {
    fs::create_dir_all(dir)?;
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((ms, pid)) = name
            .strip_prefix("session_")
            .and_then(|n| n.strip_suffix(".wal"))
            .and_then(|n| n.split_once('_'))
        else {
            continue;
        };
        if ms.parse::<u128>().is_err()
            || pid.parse::<u32>().is_err()
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        match Candidate::read(entry.path()) {
            Ok(Some(candidate)) => found.push(candidate),
            Ok(None) => {}
            Err(err) => warn(err),
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

#[derive(Default)]
pub(crate) struct Journal {
    current: Option<(PathBuf, MidiWalWriter)>,
    pending: Vec<TimestampedMidiEvent>,
    appended: usize,
}

impl Journal {
    pub fn push(&mut self, event: TimestampedMidiEvent) {
        self.pending.push(event);
    }

    pub fn checkpoint(&mut self, dir: &Path) -> Result<(), MidiError> {
        self.checkpoint_with(dir, MidiWalWriter::flush)
    }

    fn checkpoint_with(
        &mut self,
        dir: &Path,
        sync: impl FnOnce(&mut MidiWalWriter) -> Result<(), MidiError>,
    ) -> Result<(), MidiError> {
        if self.current.is_none() {
            // Distinguish a blocked parent directory from a filename collision.
            fs::create_dir_all(dir)?;
            let mut ms = unix_ms();
            loop {
                let path = dir.join(format!("session_{ms}_{}.wal", std::process::id()));
                match MidiWalWriter::create_in_directory(&path) {
                    Ok(writer) => {
                        self.current = Some((path, writer));
                        break;
                    }
                    Err(MidiError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => ms += 1,
                    Err(e) => return Err(e),
                }
            }
        }
        if let Some((_, writer)) = &mut self.current
            && !self.pending.is_empty()
        {
            // A sync error must not cause the already written frame to be appended twice.
            writer.append_batch(&self.pending[self.appended..])?;
            self.appended = self.pending.len();
            sync(writer)?;
            self.pending.clear();
            self.appended = 0;
        }
        Ok(())
    }

    /// Called only after successful final sync and any outstanding explicit save.
    pub fn clean(self) -> io::Result<()> {
        if let Some((path, _writer)) = self.current {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recover_wal_file;

    #[test]
    fn exports_in_the_same_millisecond_never_replace_an_existing_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let first = save_at(dir.path(), "recovered", b"one", 1234)?;
        let second = save_at(dir.path(), "recovered", b"two", 1234)?;
        assert_ne!(first, second);
        assert_eq!(fs::read(first)?, b"one");
        assert_eq!(fs::read(second)?, b"two");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn sync_retry_does_not_duplicate_a_frame_or_skip_new_events() -> Result<(), MidiError> {
        let dir = tempfile::tempdir()?;
        let mut journal = Journal::default();
        let on = TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 0);
        let off = TimestampedMidiEvent::note_off(2, 0, 60, 0, 1, 0);
        journal.push(on);
        let failed =
            journal.checkpoint_with(dir.path(), |_| Err(io::Error::other("sync failed").into()));
        assert!(failed.is_err());
        assert_eq!(journal.pending, [on]);
        journal.push(off);
        journal.checkpoint(dir.path())?;
        assert!(journal.pending.is_empty());
        let (path, _) = journal
            .current
            .ok_or_else(|| io::Error::other("missing WAL"))?;
        assert_eq!(recover_wal_file(path)?.events, [on, off]);
        Ok(())
    }

    #[test]
    fn failed_creation_retries_pending_events_and_live_sessions_are_skipped()
    -> Result<(), MidiError> {
        let dir = tempfile::tempdir()?;
        let blocked = dir.path().join("recovery");
        fs::write(&blocked, b"blocked")?;
        let mut journal = Journal::default();
        let note = TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 0);
        journal.push(note);
        assert!(journal.checkpoint(&blocked).is_err());
        fs::remove_file(&blocked)?;
        journal.checkpoint(&blocked)?;
        journal.checkpoint(&blocked)?;
        let path = &journal
            .current
            .as_ref()
            .ok_or_else(|| io::Error::other("missing WAL"))?
            .0;
        assert!(MidiWalWriter::create(path).is_err());
        assert_eq!(recover_wal_file(path)?.events, [note]);
        assert!(discover(&blocked, |_| {})?.is_empty());
        drop(journal);
        assert_eq!(discover(&blocked, |_| {})?.len(), 1);
        Ok(())
    }
}

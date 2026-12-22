//! Remembers the running export on disk, so that the next launch can remove
//! what a crash or power cut left of it and tell the player.
use msk_audio::open_exclusive;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    /// The file that was wanted.
    path: PathBuf,
    /// Everything beside it whose name begins like this is ours.
    unfinished: PathBuf,
}

impl Note {
    /// A damaged note must never remove a file of the player.
    fn is_ours(&self) -> bool {
        let name = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
        let stem = self.path.file_stem().and_then(|stem| stem.to_str());
        let (Some(stem), Some(part)) = (stem, name(&self.unfinished)) else {
            return false;
        };
        let id = part
            .strip_prefix(stem)
            .and_then(|rest| rest.strip_prefix('_'))
            .and_then(|rest| rest.strip_suffix(".part"))
            .and_then(|rest| rest.rsplit_once('.'));
        self.path.parent() == self.unfinished.parent()
            && id.is_some_and(|(id, _)| id.len() > 9 && id.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// The note of a running export. Dropping it means that the export has ended
/// and cleaned up after itself.
#[derive(Debug)]
pub(crate) struct Remains {
    note: PathBuf,
    /// Open and locked, so that another copy of the app leaves it alone.
    file: Option<File>,
}

impl Remains {
    /// Without a note the export works as well. Only a crash leaves more behind.
    pub fn expect(path: &Path, unfinished: &Path) -> Option<Self> {
        folder()
            .and_then(|dir| Self::expect_in(&dir, path, unfinished))
            .inspect_err(|err| eprintln!("Cannot note the running export: {err}"))
            .ok()
    }

    fn expect_in(dir: &Path, path: &Path, unfinished: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let name = unfinished.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let note = dir.join(name).with_extension("json");
        let mut remains = Self {
            file: Some(open_exclusive(&note, true)?),
            note,
        };
        let text = serde_json::to_vec(&Note {
            path: path.into(),
            unfinished: unfinished.into(),
        })?;
        if let Some(file) = &mut remains.file {
            io::Write::write_all(file, &text)?;
            // Some drives cannot flush. The note is written anyway.
            let _ = file.sync_all();
        }
        Ok(remains)
    }
}

impl Drop for Remains {
    fn drop(&mut self) {
        // Windows only removes a closed file.
        self.file = None;
        let _ = fs::remove_file(&self.note);
    }
}

fn folder() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|dir| dir.join("midiseokey/exports"))
        .ok_or_else(|| io::Error::other("No configuration directory"))
}

/// Removes unfinished files of exports that never ended. Returns the files
/// that were wanted. May wait for a slow drive.
pub(crate) fn clean_up() -> Vec<PathBuf> {
    folder().map(|dir| clean_up_in(&dir)).unwrap_or_default()
}

fn clean_up_in(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut lost: Vec<_> = entries
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|note| clean_up_one(&note))
        .collect();
    lost.sort();
    lost
}

fn clean_up_one(path: &Path) -> Option<PathBuf> {
    // Fails while another copy of the app is exporting.
    let file = open_exclusive(path, false).ok()?;
    let note: Option<Note> = serde_json::from_reader(&file).ok();
    let mut found = false;
    if let Some(note) = note.as_ref().filter(|note| note.is_ours()) {
        // Its drive may be back next time.
        let files = fs::read_dir(note.unfinished.parent()?).ok()?;
        let name = note.unfinished.file_name()?.as_encoded_bytes();
        for file in files.flatten() {
            if file.file_name().as_encoded_bytes().starts_with(name) {
                fs::remove_file(file.path()).ok()?;
                found = true;
            }
        }
    }
    drop(file);
    let _ = fs::remove_file(path);
    note.filter(|_| found).map(|note| note.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_leaves_nothing_behind_and_running_exports_are_left_alone() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (notes, music) = (dir.path().join("notes"), dir.path().join("music"));
        fs::create_dir(&music)?;
        let song = music.join("夜想曲.v2.mov");
        fs::write(&song, b"older")?;
        let part = msk_audio::unfinished_export(&song);
        let second = music.join(format!(
            "{}.sb-1",
            part.file_name().unwrap_or_default().to_string_lossy()
        ));

        let running = Remains::expect_in(&notes, &song, &part)?;
        fs::write(&part, b"half")?;
        fs::write(&second, b"half")?;
        assert!(clean_up_in(&notes).is_empty());
        assert!(part.exists());

        // A crash closes the note without removing it.
        let note = running.note.clone();
        let text = fs::read(&note)?;
        drop(running);
        assert!(!note.exists());
        fs::write(&note, text)?;
        assert_eq!(clean_up_in(&notes), std::slice::from_ref(&song));
        assert_eq!(fs::read(&song)?, b"older");
        assert_eq!(fs::read_dir(&music)?.count(), 1);
        assert_eq!(fs::read_dir(&notes)?.count(), 0);

        // Finished just before the crash. There is nothing to tell.
        fs::write(
            &note,
            serde_json::to_vec(&Note {
                path: song,
                unfinished: part,
            })?,
        )?;
        assert!(clean_up_in(&notes).is_empty());
        assert_eq!(fs::read_dir(&notes)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_damaged_note_removes_nothing_and_a_missing_drive_is_tried_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let song = dir.path().join("song.mov");
        fs::write(&song, b"mine")?;
        let note = dir.path().join("note.json");
        for unfinished in [
            "song.mov",
            "song.mov.part",
            "song_12.mov.part",
            "",
            "other/song_1700000000000.mov.part",
        ] {
            let unfinished = dir.path().join(unfinished);
            fs::write(
                &note,
                serde_json::to_vec(&Note {
                    path: song.clone(),
                    unfinished,
                })?,
            )?;
            assert!(clean_up_in(dir.path()).is_empty());
            assert!(song.exists() && !note.exists());
        }
        fs::write(&note, b"{")?;
        assert!(clean_up_in(dir.path()).is_empty() && !note.exists());

        let away = dir.path().join("drive/song.mov");
        let unfinished = msk_audio::unfinished_export(&away);
        fs::write(
            &note,
            serde_json::to_vec(&Note {
                path: away,
                unfinished,
            })?,
        )?;
        assert!(clean_up_in(dir.path()).is_empty() && note.exists());
        Ok(())
    }
}

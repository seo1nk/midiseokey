//! What Export makes. Saved on every choice.
use crate::VideoSize;
use crate::controller::export::ExportKind;
use crate::display_preferences::Names;
use crate::recording_preferences::{read, write};
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ExportSettings {
    pub kind: ExportKind,
    pub video_size: VideoSize,
    /// Shown in a video.
    pub names: Names,
    /// Let the player hear an export in real time.
    pub listen: bool,
}

fn path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|p| p.join("midiseokey/export.json"))
        .ok_or_else(|| io::Error::other("No configuration directory"))
}

impl ExportSettings {
    pub fn load() -> Self {
        path().and_then(|p| read(&p)).unwrap_or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot restore export settings: {err}");
            }
            Self::default()
        })
    }

    pub fn save(self) -> io::Result<()> {
        write(&path()?, &self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_round_trip_and_older_files_keep_the_defaults() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/export.json");
        let settings = ExportSettings {
            #[cfg(target_os = "macos")]
            kind: ExportKind::Movie(crate::movie::MovieFormat::Mp4),
            #[cfg(not(target_os = "macos"))]
            kind: ExportKind::Wav,
            video_size: VideoSize::UltraHd,
            names: Names {
                notes: true,
                chord: false,
            },
            listen: true,
        };
        write(&path, &settings)?;
        assert_eq!(read::<ExportSettings>(&path)?, settings);
        std::fs::write(&path, br#"{"listen":true}"#)?;
        let older = read::<ExportSettings>(&path)?;
        assert!(older.listen && older.kind == ExportKind::Wav && older.names == Names::default());
        Ok(())
    }
}

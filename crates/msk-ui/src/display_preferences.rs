//! Which names each window shows. Saved on every choice.
use crate::recording_preferences::{read, write};
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

/// Names shown over the notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Names {
    /// The held keys, such as `C4`.
    pub notes: bool,
    /// The chord they form, such as `Cmaj7`.
    pub chord: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct DisplaySettings {
    /// On the control window.
    pub names: Names,
    pub view_only_names: Names,
}

fn path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|p| p.join("midiseokey/display.json"))
        .ok_or_else(|| io::Error::other("No configuration directory"))
}

impl DisplaySettings {
    /// No names unless a readable choice was saved.
    pub fn load() -> Self {
        path().and_then(|p| read(&p)).unwrap_or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot restore display settings: {err}");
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
    fn each_window_keeps_its_own_choice() -> io::Result<()> {
        assert_eq!(DisplaySettings::default().names, Names::default());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/display.json");
        let settings = DisplaySettings {
            names: Names {
                notes: true,
                chord: false,
            },
            view_only_names: Names {
                notes: false,
                chord: true,
            },
        };
        write(&path, &settings)?;
        assert_eq!(read::<DisplaySettings>(&path)?, settings);
        std::fs::write(&path, br#"{"names":{"chord":true}}"#)?;
        let partial = read::<DisplaySettings>(&path)?;
        assert!(partial.names.chord && !partial.names.notes);
        assert_eq!(partial.view_only_names, Names::default());
        Ok(())
    }
}

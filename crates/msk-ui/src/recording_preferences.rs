//! What Record captures. Saved on every choice, on the control window only.
use msk_audio::WavFormat;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RecordTarget {
    #[default]
    Midi,
    Wav,
    Both,
}

impl RecordTarget {
    pub const ALL: [Self; 3] = [Self::Midi, Self::Wav, Self::Both];

    pub const fn midi(self) -> bool {
        matches!(self, Self::Midi | Self::Both)
    }

    pub const fn wav(self) -> bool {
        matches!(self, Self::Wav | Self::Both)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Midi => "MIDI",
            Self::Wav => "WAV",
            Self::Both => "MIDI + WAV",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RecordingSettings {
    pub target: RecordTarget,
    pub format: WavFormat,
    /// Also save each separate Master sound to its own file.
    pub parts: bool,
}

fn path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|p| p.join("midiseokey/recording.json"))
        .ok_or_else(|| io::Error::other("No configuration directory"))
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

pub(crate) fn write(path: &Path, settings: &impl Serialize) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, settings)?;
    temp.persist(path)?;
    Ok(())
}

impl RecordingSettings {
    /// MIDI alone unless a readable choice was saved.
    pub fn load() -> Self {
        path().and_then(|p| read(&p)).unwrap_or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot restore recording settings: {err}");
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
    fn choices_round_trip_and_default_to_midi_alone() -> io::Result<()> {
        assert_eq!(RecordingSettings::default().target, RecordTarget::Midi);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/recording.json");
        for target in RecordTarget::ALL {
            let settings = RecordingSettings {
                target,
                format: WavFormat::Float32,
                parts: true,
            };
            write(&path, &settings)?;
            assert_eq!(read::<RecordingSettings>(&path)?, settings);
            assert!(target.midi() || target.wav());
        }
        // Files from before parts could be saved separately.
        std::fs::write(&path, br#"{"target":"Both","format":"Pcm24"}"#)?;
        assert!(!read::<RecordingSettings>(&path)?.parts);
        std::fs::write(&path, b"{")?;
        assert!(read::<RecordingSettings>(&path).is_err());
        Ok(())
    }
}

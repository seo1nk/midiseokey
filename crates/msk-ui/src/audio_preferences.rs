//! Only explicit, successfully applied output choices are saved.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioError, CpalAudioStream, OutputSettings,
};
use msk_midi::MonotonicClock;
use std::{
    io,
    path::{Path, PathBuf},
};

fn path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|p| p.join("midiseokey/audio-output.json"))
        .ok_or_else(|| io::Error::other("No configuration directory"))
}

fn read(path: &Path) -> io::Result<OutputSettings> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn write(path: &Path, settings: &OutputSettings) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, settings)?;
    temp.persist(path)?;
    Ok(())
}

pub(super) fn save(settings: &OutputSettings) -> io::Result<()> {
    write(&path()?, settings)
}

pub(super) fn start(
    clock: MonotonicClock,
) -> (
    Result<(AudioEngineHandle, CpalAudioStream), AudioError>,
    Option<String>,
) {
    let warning = match path().and_then(|p| read(&p)) {
        Ok(settings) => match CpalAudioStream::start_selected(&settings, clock) {
            Ok(audio) => return (Ok(audio), None),
            Err(err) => Some(format!(
                "Saved output unavailable ({err}). Trying the system default."
            )),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => Some(format!(
            "Cannot read audio preferences ({err}). Trying the system default."
        )),
    };
    (
        CpalAudioStream::start(AudioEngineConfig::default(), None, clock),
        warning,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_preferences_round_trip_automatic_and_fixed_buffers() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/audio-output.json");
        for buffer_frames in [0, 256] {
            let settings = OutputSettings {
                device_name: "ピアノ".into(),
                sample_rate: 44_100,
                buffer_frames,
            };
            write(&path, &settings)?;
            assert_eq!(read(&path)?, settings);
        }
        std::fs::write(&path, b"{")?;
        assert!(read(&path).is_err());
        Ok(())
    }
}

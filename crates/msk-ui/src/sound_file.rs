//! A saved sound: instruments, effects and their settings. It lies beside its
//! song as `<song>.midiseokey`, or anywhere if there is no song.
use msk_core::VelocityCurvePreset;
use msk_core::part::PartId;
use msk_plugin::{PluginDescriptor, PluginFormat, PluginState};
use serde::{Deserialize, Serialize};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

pub(crate) const EXTENSION: &str = "midiseokey";
const VERSION: u32 = 1;
/// Far above real files. Keeps a wrong file from filling the memory.
const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Which plug-in, independent of where it is installed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginId {
    pub format: PluginFormat,
    pub uid: String,
    pub name: String,
    #[serde(default)]
    pub vendor: String,
}

impl From<&PluginDescriptor> for PluginId {
    fn from(desc: &PluginDescriptor) -> Self {
        Self {
            format: desc.format,
            uid: desc.uid.clone(),
            name: desc.name.clone(),
            vendor: desc.vendor.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedPlugin {
    #[serde(flatten)]
    pub id: PluginId,
    pub state: PluginState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedEffect {
    /// None is the built-in reverb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<SavedPlugin>,
    /// Name given by the player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub on: bool,
    /// Wet level of the reverb in percent.
    #[serde(default)]
    pub mix: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedRack {
    /// None is the built-in piano.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<SavedPlugin>,
    #[serde(default)]
    pub effects: Vec<SavedEffect>,
}

/// A part with an instrument of its own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedPart {
    pub id: PartId,
    pub name: String,
    #[serde(flatten)]
    pub rack: SavedRack,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SoundSetup {
    version: u32,
    pub piano_volume: u8,
    pub touch: VelocityCurvePreset,
    pub shared: SavedRack,
    #[serde(default)]
    pub parts: Vec<SavedPart>,
}

impl SoundSetup {
    pub fn new(
        piano_volume: u8,
        touch: VelocityCurvePreset,
        shared: SavedRack,
        parts: Vec<SavedPart>,
    ) -> Self {
        Self {
            version: VERSION,
            piano_volume,
            touch,
            shared,
            parts,
        }
    }

    fn racks(&self) -> impl Iterator<Item = &SavedRack> {
        [&self.shared]
            .into_iter()
            .chain(self.parts.iter().map(|p| &p.rack))
    }

    pub fn plugins(&self) -> impl Iterator<Item = &PluginId> {
        self.racks().flat_map(|rack| {
            let effects = rack.effects.iter().filter_map(|e| e.plugin.as_ref());
            rack.instrument.iter().chain(effects).map(|p| &p.id)
        })
    }
}

/// The file that belongs to a song.
pub(crate) fn beside(song: &Path) -> PathBuf {
    song.with_extension(EXTENSION)
}

pub(crate) fn is_sound(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(EXTENSION))
}

pub(crate) fn read(path: &Path) -> io::Result<SoundSetup> {
    if std::fs::metadata(path)?.len() > MAX_BYTES {
        return Err(io::Error::other("The file is too large"));
    }
    let bytes = std::fs::read(path)?;
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    // Tell a newer file from a damaged one.
    if serde_json::from_slice::<Version>(&bytes)?.version > VERSION {
        return Err(io::Error::other("A newer version of the app saved it"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Replaces the file only after everything has been written.
pub(crate) fn write(path: &Path, setup: &SoundSetup) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(io::BufWriter::new(&mut temp), setup)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

/// The sound of the last session with plug-ins.
pub(crate) fn last_session() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("midiseokey/last-sound").with_extension(EXTENSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> SoundSetup {
        let plugin = |name: &str| SavedPlugin {
            id: PluginId {
                format: PluginFormat::Vst3,
                uid: "vst3:1".into(),
                name: name.into(),
                vendor: "Maker".into(),
            },
            state: PluginState {
                component: vec![0, 255, 7],
                controller: vec![1],
            },
        };
        let reverb = SavedEffect {
            plugin: None,
            label: None,
            on: false,
            mix: 30,
        };
        let eq = SavedEffect {
            plugin: Some(plugin("EQ")),
            label: Some("低音".into()),
            on: true,
            mix: 0,
        };
        let shared = SavedRack {
            instrument: None,
            effects: vec![eq, reverb],
        };
        let part = SavedPart {
            id: PartId("a".into()),
            name: "Synth".into(),
            rack: SavedRack {
                instrument: Some(plugin("Keys")),
                effects: Vec::new(),
            },
        };
        SoundSetup::new(48, VelocityCurvePreset::Soft, shared, vec![part])
    }

    #[test]
    fn a_sound_returns_unchanged_beside_its_song() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = beside(&dir.path().join("夜想曲.mid"));
        assert!(is_sound(&path));
        write(&path, &setup())?;
        assert_eq!(read(&path)?, setup());
        let names: Vec<_> = setup().plugins().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["EQ", "Keys"]);
        // Nothing but the finished file stays behind.
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn newer_and_damaged_files_are_refused() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.midiseokey");
        std::fs::write(&path, br#"{"version":2,"racks":[]}"#)?;
        let err = read(&path).err().map(|e| e.to_string());
        assert_eq!(err.as_deref(), Some("A newer version of the app saved it"));
        let whole = serde_json::to_vec(&setup())?;
        std::fs::write(&path, &whole[..whole.len() / 2])?;
        assert!(read(&path).is_err());
        Ok(())
    }
}

//! Versioned MIDI assignments, independent of live port availability.
use msk_core::routing::InputLayout;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Preferences<T> {
    version: u32,
    layout: T,
}

pub(crate) fn path() -> io::Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| io::Error::other("Cannot locate the configuration directory"))?
        .join("midiseokey")
        .join("midi-inputs.json"))
}

pub(crate) fn load(path: &Path) -> io::Result<Option<InputLayout>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let prefs: Preferences<InputLayout> =
        serde_json::from_slice(&data).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    if prefs.version != VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("Unsupported MIDI input settings version {}", prefs.version),
        ));
    }
    prefs
        .layout
        .validate_saved()
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    Ok(Some(prefs.layout))
}

pub(crate) fn save(path: &Path, layout: &InputLayout) -> io::Result<()> {
    layout
        .validate_saved()
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "Missing parent directory"))?;
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(
        &mut tmp,
        &Preferences {
            version: VERSION,
            layout,
        },
    )?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::{
        part::{PartId, ensure_keyboard},
        routing::PedalInput,
    };

    fn assignments() -> InputLayout {
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "one", "Piano");
        ensure_keyboard(&mut layout.parts, "two", "Piano");
        let part = &mut layout.parts[0];
        part.pedal_targets.clear();
        part.input.channel = Some(3);
        part.input.key_range = [20, 98];
        part.name = "鍵盤".into();
        part.volume = 42;
        part.pan = -30;
        part.solo = true;
        part.visible = false;
        part.record_midi = false;
        part.record_wav = true;
        part.color = Some("#aabbcc".into());
        part.marker = Some("star".into());
        layout.pedals.push(PedalInput {
            device_id: "three".into(),
            device_name: "Foot".into(),
            channel: Some(16),
            targets: vec![part.id.clone()],
        });
        layout.parts[1].muted = true;
        layout
    }

    #[test]
    fn missing_layered_and_cleared_are_distinct() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested/inputs.json");
        assert_eq!(load(&path)?, None);
        let mut layout = assignments();
        layout.add_layer(0).map_err(io::Error::other)?;
        save(&path, &layout)?;
        assert_eq!(load(&path)?, Some(layout));
        save(&path, &InputLayout::default())?;
        assert_eq!(load(&path)?, Some(InputLayout::default()));
        Ok(())
    }

    #[test]
    fn reject_corrupt_or_unsupported_settings() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inputs.json");
        for data in [
            "{",
            "{}",
            r#"{"version":2,"layout":{"parts":[],"pedals":[]}}"#,
        ] {
            fs::write(&path, data)?;
            assert!(matches!(load(&path), Err(e) if e.kind() == ErrorKind::InvalidData));
        }
        Ok(())
    }

    #[test]
    fn invalid_assignments_cannot_load_or_replace_good_settings() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inputs.json");
        let original = assignments();
        let mutations: &[fn(&mut InputLayout)] = &[
            |l| l.parts[1].id = l.parts[0].id.clone(),
            |l| l.parts[0].volume = 101,
            |l| l.parts[0].input.key_range = [98, 20],
            |l| l.pedals[0].channel = Some(0),
            |l| l.pedals[0].targets.clear(),
            |l| l.pedals[0].targets.push(PartId("unknown".into())),
            |l| l.pedals[0].targets.push(l.parts[0].id.clone()),
            |l| l.pedals[0].targets.push(l.parts[1].id.clone()),
            |l| l.pedals[0].device_id = "one".into(),
        ];
        for mutate in mutations {
            save(&path, &original)?;
            let mut layout = original.clone();
            mutate(&mut layout);
            assert!(save(&path, &layout).is_err());
            assert_eq!(load(&path)?.as_ref(), Some(&original));
            fs::write(
                &path,
                serde_json::to_vec(&Preferences {
                    version: VERSION,
                    layout,
                })?,
            )?;
            assert!(matches!(load(&path), Err(e) if e.kind() == ErrorKind::InvalidData));
        }
        Ok(())
    }

    #[test]
    fn failed_replace_cleans_up_temp_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("occupied");
        fs::create_dir(&path)?;
        assert!(save(&path, &assignments()).is_err());
        assert!(load(&path).is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}

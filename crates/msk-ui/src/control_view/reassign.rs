use msk_core::routing::InputLayout;
use msk_midi::MidiPortInfo;

pub(super) fn replace_device(
    layout: &mut InputLayout,
    original: &str,
    replacement: &MidiPortInfo,
) -> Result<(), String> {
    if original.trim().is_empty() || replacement.id.trim().is_empty() {
        return Err("Device IDs cannot be empty".into());
    }
    let mut next = layout.clone();
    let keyboards = next
        .parts
        .iter_mut()
        .map(|p| (&mut p.input.device_id, &mut p.input.device_name));
    let pedals = next
        .pedals
        .iter_mut()
        .map(|p| (&mut p.device_id, &mut p.device_name));
    let mut found = false;
    for (id, name) in keyboards.chain(pedals) {
        if *id == replacement.id {
            return Err(format!("{} is already assigned", replacement.name));
        }
        if id == original {
            id.clone_from(&replacement.id);
            name.clone_from(&replacement.name);
            found = true;
        }
    }
    if !found {
        return Err("Original device is no longer assigned".into());
    }
    next.validate()?;
    *layout = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::{part::ensure_keyboard, routing::PedalInput};

    fn port(id: &str) -> MidiPortInfo {
        MidiPortInfo {
            index: 1,
            id: id.into(),
            name: "New port".into(),
        }
    }

    fn setup() -> Result<InputLayout, String> {
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "keys", "Keyboard");
        layout.parts[0].name = "Bass".into();
        layout.parts[0].input.channel = Some(3);
        layout.parts[0].volume = 72;
        layout.parts[0].pedal_targets.clear();
        layout.pedals.push(PedalInput {
            device_id: "foot".into(),
            device_name: "Pedals".into(),
            channel: Some(4),
            targets: vec![layout.parts[0].id.clone()],
        });
        layout.add_layer(0)?;
        layout.parts[0].input.key_range = [0, 59];
        layout.parts[1].input.key_range = [60, 127];
        layout.add_layer(1)?;
        layout.validate_saved()?;
        Ok(layout)
    }

    #[test]
    fn preserves_splits_layers_and_pedal_routes() -> Result<(), String> {
        let mut layout = setup()?;
        let mut expected = layout.clone();
        replace_device(&mut layout, "keys", &port("new"))?;
        for part in &mut expected.parts {
            part.input.device_id = "new".into();
            part.input.device_name = "New port".into();
        }
        assert_eq!(layout, expected);
        replace_device(&mut layout, "foot", &port("new-foot"))?;
        expected.pedals[0].device_id = "new-foot".into();
        expected.pedals[0].device_name = "New port".into();
        assert_eq!(layout, expected);
        layout.validate_saved()
    }

    #[test]
    fn rejects_conflicts_and_invalid_assignments_atomically() -> Result<(), String> {
        let mut layout = setup()?;
        ensure_keyboard(&mut layout.parts, "other", "Second keyboard");
        let before = layout.clone();
        for (from, to) in [
            ("keys", "other"),
            ("keys", "foot"),
            ("foot", "keys"),
            ("missing", "new"),
            ("keys", " "),
            ("", "new"),
            ("keys", "keys"),
        ] {
            assert!(replace_device(&mut layout, from, &port(to)).is_err());
            assert_eq!(layout, before);
        }
        layout.pedals[0].channel = Some(17);
        let invalid = layout.clone();
        assert!(replace_device(&mut layout, "keys", &port("new")).is_err());
        assert_eq!(layout, invalid);
        Ok(())
    }
}

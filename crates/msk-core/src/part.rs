//! Persistent keyboard assignments. Runtime ports and connection generations
//! are resolved separately before dispatching live events.
use serde::{Deserialize, Serialize};

/// Stable session identity, independent of the editable name and list order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PartId(pub String);

/// A saved input filter for a single keyboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardInput {
    /// Stable OS endpoint identifier, never a runtime port index.
    pub device_id: String,
    /// Last known device label for reconnect prompts.
    pub device_name: String,
    /// Saved channel (1–16), or all channels.
    pub channel: Option<u8>,
    /// Inclusive lower and upper MIDI pitches.
    pub key_range: [u8; 2],
}

impl KeyboardInput {
    /// Match a note-on using the zero-based wire channel. Note-offs must
    /// follow the original destination even if this filter has changed.
    pub fn matches_note(&self, device_id: &str, channel: u8, pitch: u8) -> bool {
        let [low, high] = self.key_range;
        self.device_id == device_id
            && channel < 16
            && self.channel.is_none_or(|saved| saved == channel + 1)
            && high <= 127
            && (low..=high).contains(&pitch)
    }
}

fn default_volume() -> u8 {
    100
}

/// One independently routed, displayed and recorded performance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// Persistent reference used by track mappings and pedal routes.
    pub id: PartId,
    /// Editable performance and track name.
    pub name: String,
    /// Keyboard assignment.
    pub input: KeyboardInput,
    /// Instrument and effects chain destination.
    pub chain_id: String,
    /// Parts receiving pedal messages from this input.
    pub pedal_targets: Vec<PartId>,
    /// Linear gain in percent (0–100).
    #[serde(default = "default_volume")]
    pub volume: u8,
    /// Stereo balance from hard left (-100) to hard right (100).
    #[serde(default)]
    pub pan: i8,
    /// Silence this part even when soloed.
    #[serde(default)]
    pub muted: bool,
    /// Include this part in the solo group.
    #[serde(default)]
    pub solo: bool,
    /// Show notes on the performance displays.
    pub visible: bool,
    /// Optional RGB hex override, otherwise automatic.
    pub color: Option<String>,
    /// Optional marker name, otherwise automatic.
    pub marker: Option<String>,
    /// Include a MIDI track when recording.
    pub record_midi: bool,
    /// Include a separate post-effects WAV stem.
    pub record_wav: bool,
}

/// Ensure a default assignment for an enabled, unambiguously identified
/// keyboard. Re-enabling preserves edits and existing keyboard splits.
pub fn ensure_keyboard(parts: &mut Vec<Part>, device_id: &str, device_name: &str) {
    if device_id.is_empty() || parts.iter().any(|part| part.input.device_id == device_id) {
        return;
    }
    let base = format!("keyboard:{device_id}");
    let mut id = PartId(base.clone());
    let mut suffix = 1;
    while parts
        .iter()
        .any(|part| part.id == id || part.chain_id == id.0)
    {
        suffix += 1;
        id = PartId(format!("{base}:{suffix}"));
    }
    parts.push(Part {
        chain_id: id.0.clone(),
        pedal_targets: vec![id.clone()],
        id,
        name: device_name.to_owned(),
        input: KeyboardInput {
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            channel: None,
            key_range: [0, 127],
        },
        volume: default_volume(),
        pan: 0,
        muted: false,
        solo: false,
        visible: true,
        color: None,
        marker: None,
        record_midi: true,
        record_wav: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_parts_load_with_unity_mix() -> serde_json::Result<()> {
        let mut parts = Vec::new();
        ensure_keyboard(&mut parts, "a", "Piano");
        let mut legacy: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::to_value(&parts[0])?)?;
        for field in ["volume", "pan", "muted", "solo"] {
            legacy.remove(field);
        }
        assert_eq!(serde_json::from_value::<Part>(legacy.into())?, parts[0]);
        Ok(())
    }

    #[test]
    fn same_model_and_channel_route_independently() {
        let mut parts = Vec::new();
        for device in ["a", "b", "c"] {
            ensure_keyboard(&mut parts, device, "Piano");
        }
        assert_eq!(parts.len(), 3);
        for part in &parts {
            assert_eq!(part.pedal_targets, std::slice::from_ref(&part.id));
            for other in &parts {
                let same = part.input.device_id == other.input.device_id;
                assert_eq!(part.input.matches_note(&other.input.device_id, 0, 60), same);
                assert_eq!(part.id == other.id, same);
                assert_eq!(part.chain_id == other.chain_id, same);
            }
        }
    }

    #[test]
    fn saved_channel_and_inclusive_split_match_wire_notes() {
        let mut parts = Vec::new();
        ensure_keyboard(&mut parts, "a", "Piano");
        let input = &mut parts[0].input;
        input.channel = Some(1);
        input.key_range = [40, 60];
        assert!(input.matches_note("a", 0, 40));
        assert!(input.matches_note("a", 0, 60));
        assert!(!input.matches_note("a", 0, 61));
        assert!(!input.matches_note("a", 1, 60));
    }

    #[test]
    fn edits_survive_add_reorder_reload_and_reconnect() -> serde_json::Result<()> {
        let mut parts = Vec::new();
        ensure_keyboard(&mut parts, "a", "Piano");
        parts[0].name = "Bass".into();
        parts[0].visible = false;
        parts[0].record_wav = true;
        parts[0].marker = Some("Round".into());
        let bass = parts[0].clone();
        ensure_keyboard(&mut parts, "b", "Piano");
        parts.reverse();
        let mut restored: Vec<Part> = serde_json::from_str(&serde_json::to_string(&parts)?)?;
        ensure_keyboard(&mut restored, "a", "Piano");
        assert_eq!(restored, parts);
        assert_eq!(restored[1], bass);
        Ok(())
    }
}

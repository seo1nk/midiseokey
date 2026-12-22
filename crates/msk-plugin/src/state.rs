//! Settings of a plug-in as the plug-in itself wrote them.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer};

/// An opaque copy of a plug-in's settings. It can be stored and handed back to
/// the same plug-in later, also by an app that does not have it installed.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct PluginState {
    /// VST3 component state, or the AudioUnit class info as a binary property list.
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub component: Vec<u8>,
    /// State of a VST3 edit controller, such as the page its editor shows.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "encode",
        deserialize_with = "decode"
    )]
    pub controller: Vec<u8>,
}

impl std::fmt::Debug for PluginState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (component, controller) = (self.component.len(), self.controller.len());
        write!(f, "PluginState({component} + {controller} bytes)")
    }
}

fn encode<S: Serializer>(bytes: &[u8], to: S) -> Result<S::Ok, S::Error> {
    to.serialize_str(&STANDARD.encode(bytes))
}

fn decode<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(from)?;
    STANDARD.decode(text).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_as_text_and_rejects_damage() -> Result<(), serde_json::Error> {
        let state = PluginState {
            component: (0..=255).collect(),
            controller: Vec::new(),
        };
        let text = serde_json::to_string(&state)?;
        assert!(!text.contains("controller"));
        assert_eq!(serde_json::from_str::<PluginState>(&text)?, state);
        assert!(serde_json::from_str::<PluginState>(r#"{"component":"%"}"#).is_err());
        Ok(())
    }
}

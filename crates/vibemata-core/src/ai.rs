//! Per-device model configuration. No credentials in the serialized settings.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::network::{self, Policy};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feature {
    Chat,
    Ocr,
}

impl Feature {
    pub fn name(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Ocr => "Document OCR",
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Provider {
    /// The one allowed OpenAI-compatible API base, including any reverse proxy path.
    pub endpoint: String,
    pub model: String,
    /// Approval is specific to the exact endpoint, never a global HTTP exception.
    pub approved_http: Option<String>,
    pub bypass_proxy: bool,
    /// Optional base64 DER trust anchor, replacing system roots for this endpoint.
    pub trusted_ca: String,
    /// Random keyring reference, never the API key itself.
    pub key_id: Option<String>,
}

impl Provider {
    pub fn key_binding(&self) -> String {
        let hash = Sha256::digest(self.endpoint.as_bytes());
        data_encoding::HEXLOWER.encode(&hash)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureSettings {
    pub enabled: bool,
    pub use_main: bool,
    pub provider: Provider,
}

impl Default for FeatureSettings {
    fn default() -> Self {
        Self { enabled: false, use_main: true, provider: Provider::default() }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub network: Policy,
    pub main: Provider,
    pub chat: FeatureSettings,
    pub ocr: FeatureSettings,
}

impl Settings {
    pub fn feature(&self, feature: Feature) -> &FeatureSettings {
        match feature {
            Feature::Chat => &self.chat,
            Feature::Ocr => &self.ocr,
        }
    }

    /// Model discovery also works before the model ID is known.
    pub fn provider(&self, feature: Feature) -> Result<&Provider, &'static str> {
        if !self.network.enabled {
            return Err("Turn on network access first.");
        }
        let settings = self.feature(feature);
        if !settings.enabled {
            return Err("Enable this feature first.");
        }
        Ok(if settings.use_main { &self.main } else { &settings.provider })
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.network.validate()?;
        for provider in [&self.main, &self.chat.provider, &self.ocr.provider] {
            if !provider.endpoint.is_empty() {
                network::validate_provider(provider)?;
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Models {
    data: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
}

pub(crate) fn model_ids(bytes: &[u8]) -> Result<Vec<String>, &'static str> {
    let list: Models = serde_json::from_slice(bytes).map_err(|_| "Expected an OpenAI-compatible model list.")?;
    let mut ids: Vec<_> = list
        .data
        .into_iter()
        .map(|m| m.id)
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Err("Connected, but the server listed no usable models.");
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_inherit_independently_and_never_fall_back() {
        let mut settings = Settings::default();
        assert!(settings.provider(Feature::Chat).is_err());
        settings.network.enabled = true;
        assert!(settings.provider(Feature::Ocr).is_err());
        settings.chat.enabled = true;
        settings.ocr.enabled = true;
        settings.main.model = "shared".into();
        assert_eq!(settings.provider(Feature::Ocr).unwrap().model, "shared");
        settings.ocr.use_main = false;
        assert!(settings.provider(Feature::Ocr).unwrap().model.is_empty());
        settings.ocr.provider.model = "vision".into();
        settings.main.model = "new".into();
        let saved: Settings = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
        assert_eq!(saved.provider(Feature::Ocr).unwrap().model, "vision");
        assert_eq!(saved.provider(Feature::Chat).unwrap().model, "new");
    }

    #[test]
    fn discovery_uses_only_distinct_usable_ids() {
        let json = br#"{"data":[{"id":"b"},{"id":"a"},{"id":"a"},{"id":"bad\nname"}]}"#;
        assert_eq!(model_ids(json).unwrap(), ["a", "b"]);
        assert!(model_ids(br#"{"data":[]}"#).is_err());
        assert!(model_ids(br#"{"error":"private error"}"#).is_err());
    }
}

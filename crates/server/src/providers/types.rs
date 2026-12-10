use srud_core::thinking::ThinkingRequest;
use srud_protocol::srud::methods::{Modality, ThinkingConfig, ThinkingLevel};

use super::error::ProviderError;

/// One model a provider offers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Model {
    /// The id sent to the provider.
    pub id: String,
    /// What the model is called in a menu. Absent means the id is the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What the model accepts besides text. Empty is a text-only model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities: Vec<Modality>,
    /// Maximum context window in tokens, as configured by the user. Used as
    /// `UsageUpdate.size` so clients can render context pressure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The thinking levels this model accepts, when the user declared them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
}

impl Model {
    /// What to show for this model.
    #[must_use]
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// The thinking selection to send for this model, if it declares any.
    ///
    /// `requested` is the session's own level; passing `None` asks for the
    /// model's default. A level the model does not offer is projected down to
    /// the nearest one it does, because restoring a session under a different
    /// model must not silently make it think harder.
    #[must_use]
    pub fn thinking_request(&self, requested: Option<String>) -> Option<ThinkingRequest> {
        let config = self.thinking.as_ref()?;
        let level = self.thinking_level(requested.as_deref())?;
        let value = config.levels.get(&level)?.clone();
        Some(ThinkingRequest {
            value,
            off: level == ThinkingLevel::Off,
        })
    }

    /// The level this model will actually send for a requested one.
    ///
    /// A level the model does not offer, or does not parse, is projected to the
    /// nearest weaker level it does offer. If it offers nothing weaker — asking
    /// `off` of a model that cannot disable thinking — the weakest level it does
    /// offer is used, so the request never silently becomes the strongest one.
    /// `None` means the model declares no thinking at all.
    #[must_use]
    pub fn thinking_level(&self, requested: Option<&str>) -> Option<ThinkingLevel> {
        let config = self.thinking.as_ref()?;
        let Some(requested) = requested.and_then(|value| value.parse::<ThinkingLevel>().ok())
        else {
            return Some(config.default);
        };
        if config.levels.contains_key(&requested) {
            return Some(requested);
        }
        Some(
            nearest_supported(config, requested)
                .or_else(|| config.levels.keys().next().copied())
                .unwrap_or(config.default),
        )
    }

    /// The level a session starts on for this model, if it declares thinking.
    #[must_use]
    pub fn default_thinking(&self) -> Option<ThinkingLevel> {
        self.thinking.as_ref().map(|config| config.default)
    }
}

/// The strongest level at or below `requested` that `config` offers.
///
/// A request for a level the model does not offer is answered with the nearest
/// weaker one. `None` means the model offers nothing at or below the request;
/// the caller then falls back to the weakest level it does offer.
fn nearest_supported(config: &ThinkingConfig, requested: ThinkingLevel) -> Option<ThinkingLevel> {
    let index = ThinkingLevel::ALL
        .iter()
        .position(|level| *level == requested)?;
    ThinkingLevel::ALL[..=index]
        .iter()
        .rev()
        .find(|level| config.levels.contains_key(level))
        .copied()
}

/// One provider: an endpoint and the credentials for it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    /// Stable identifier, used in model references. Unique across providers.
    pub id: String,
    /// Human-readable label.
    pub name: String,
    /// Endpoint root, with no trailing slash, including whatever version
    /// segment the provider expects.
    pub base_url: String,
    /// Bearer token. Empty for a local endpoint that wants none.
    #[serde(default)]
    pub api_key: String,
    /// The models this provider offers. May be empty while one is being set
    /// up: a provider is added first and has models added to it afterwards.
    pub models: Vec<Model>,
}

/// A provider as a write request describes it.
///
/// Separate from [`Provider`] because `api_key` means something different here:
/// a stored provider always *has* a key string (possibly empty), while a request
/// may say nothing about the key at all, and that is not the same as clearing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInput {
    /// See [`Provider::id`].
    pub id: String,
    /// See [`Provider::name`].
    pub name: String,
    /// See [`Provider::base_url`].
    pub base_url: String,
    /// The new key. `None` keeps whatever is stored; `Some("")` clears it.
    pub api_key: Option<String>,
    /// See [`Provider::models`].
    pub models: Vec<Model>,
}

/// Everything the provider file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Providers {
    /// The model reference new sessions start from. `None` means no model has
    /// been chosen yet — nothing is inferred from the order providers are listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// The configured providers, in the order the file lists them.
    #[serde(default)]
    pub providers: Vec<Provider>,
}

impl Providers {
    /// The provider with that id, if it is configured.
    #[must_use]
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    /// The model reference a new session should start from, if one was chosen.
    ///
    /// `None` when nobody has chosen, and also when the stored `default` names a
    /// provider or model that is no longer there — a file edited by hand can
    /// leave one behind. Nothing is inferred from the order the file happens to
    /// list providers in: a session with no model says so, and the picker is
    /// where one is chosen.
    #[must_use]
    pub fn start_reference(&self) -> Option<String> {
        let default = self.default.as_deref()?;
        self.resolve(default).ok()?;
        Some(default.to_owned())
    }

    /// The provider and model a reference names.
    ///
    /// # Errors
    ///
    /// [`ProviderError::BadReference`] when the reference is not
    /// `provider/model`, [`ProviderError::UnknownProvider`] when no provider has
    /// that id, and [`ProviderError::UnknownModel`] when that provider does not
    /// offer the model.
    pub fn resolve(&self, reference: &str) -> Result<(&Provider, &Model), ProviderError> {
        let (provider_id, model_id) = split_reference(reference)
            .ok_or_else(|| ProviderError::BadReference(reference.to_owned()))?;
        let provider = self
            .provider(provider_id)
            .ok_or_else(|| ProviderError::UnknownProvider(provider_id.to_owned()))?;
        let model = provider
            .models
            .iter()
            .find(|model| model.id == model_id)
            .ok_or_else(|| ProviderError::UnknownModel(reference.to_owned()))?;
        Ok((provider, model))
    }
}

/// Builds a model reference from its two halves.
pub(super) fn reference(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}/{model_id}")
}

/// How a thinking level reads in a selector.
pub(super) fn thinking_label(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "Off",
        ThinkingLevel::Minimal => "Minimal",
        ThinkingLevel::Low => "Low",
        ThinkingLevel::Medium => "Medium",
        ThinkingLevel::High => "High",
        ThinkingLevel::Xhigh => "XHigh",
        ThinkingLevel::Max => "Max",
    }
}

/// Splits a model reference into its provider and model halves.
///
/// On the first `/`: provider ids never carry one, so everything after it —
/// slashes and all — is the model id.
pub(super) fn split_reference(reference: &str) -> Option<(&str, &str)> {
    let (provider_id, model_id) = reference.split_once('/')?;
    (!provider_id.is_empty() && !model_id.is_empty()).then_some((provider_id, model_id))
}

/// How a key reads once it has been masked for display.
///
/// Shows enough to tell two keys apart and not enough to use one. A key too
/// short to halve shows nothing of itself at all.
pub(super) fn mask(api_key: &str) -> Option<String> {
    if api_key.is_empty() {
        return None;
    }
    let chars: Vec<char> = api_key.chars().collect();
    if chars.len() <= 8 {
        return Some("…".to_owned());
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    Some(format!("{head}…{tail}"))
}

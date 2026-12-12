//! OpenAI-compatible endpoints.
//!
//! Two endpoints are supported. They share the OpenAI wire format but not their
//! request shape or stream events, so each gets its own client:
//!
//! - [`ResponsesClient`] — `POST /responses`
//! - [`ChatClient`] — `POST /chat/completions`

mod chat;
mod responses;

pub use chat::ChatClient;
pub use responses::ResponsesClient;

use async_openai::config::OpenAIConfig;
use async_openai::Client;
use srud_core::client::{ModelError, ModelRequest, ModelRequestItem};
use srud_core::thinking::ThinkingRequest;
use srud_core::types::Role;

/// The default model, used when the caller does not name one.
pub const DEFAULT_MODEL: &str = "gpt-5";

/// Connection settings for an OpenAI-compatible endpoint.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Bearer token sent with every request.
    pub api_key: String,
    /// Endpoint root, with no trailing slash. Include whatever version segment
    /// the provider expects — for OpenAI itself that is
    /// `https://api.openai.com/v1`. `None` falls back to the SDK default.
    pub base_url: Option<String>,
    /// Model id sent with every request.
    pub model: String,
    /// The thinking selection to send, when the model declares one.
    ///
    /// Read by [`ChatClient`]: the chat-completions adapter sends it, and
    /// [`ResponsesClient`](super::ResponsesClient) does not.
    pub thinking: Option<ThinkingRequest>,
    /// Whether the endpoint's model accepts images.
    ///
    /// A model that declares no image modality is text-only, and sending it an
    /// image is a provider error rather than a degraded answer. Images are
    /// replaced with a short note before the request is built.
    pub supports_images: bool,
}

impl ClientConfig {
    /// Environment variable holding the API key.
    pub const API_KEY_VAR: &'static str = "SRUD_API_KEY";
    /// Environment variable holding the endpoint root.
    pub const BASE_URL_VAR: &'static str = "SRUD_BASE_URL";
    /// Environment variable holding the model id.
    pub const MODEL_VAR: &'static str = "SRUD_MODEL";

    /// Creates settings with an explicit key and model.
    #[must_use]
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: None,
            model: model.into(),
            thinking: None,
            supports_images: true,
        }
    }

    /// Points the client at a specific endpoint.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Sets the thinking selection a chat-completions client sends.
    #[must_use]
    pub fn with_thinking(mut self, thinking: Option<ThinkingRequest>) -> Self {
        self.thinking = thinking;
        self
    }

    /// Sets whether the model accepts images.
    #[must_use]
    pub fn with_images(mut self, supports_images: bool) -> Self {
        self.supports_images = supports_images;
        self
    }

    /// Reads settings from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`ModelError::Config`] if the API key is unset or blank. The
    /// base URL is optional, and the model falls back to [`DEFAULT_MODEL`].
    pub fn from_env() -> Result<Self, ModelError> {
        let api_key = env_var(Self::API_KEY_VAR)
            .ok_or_else(|| ModelError::Config(format!("{} is not set", Self::API_KEY_VAR)))?;

        Ok(Self {
            api_key,
            base_url: env_var(Self::BASE_URL_VAR),
            model: env_var(Self::MODEL_VAR).unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
            thinking: None,
            supports_images: true,
        })
    }
}

/// Reads a variable, treating blank as unset so an empty line in a dotenv file
/// behaves the same as omitting it.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Replaces images with a note when the model does not accept them.
///
/// A text-only endpoint rejects an image part rather than ignoring it, so the
/// request is degraded before it is built. The note says what was dropped, in
/// the same words for a user's attachment and a tool's result.
pub(crate) fn without_images(request: ModelRequest, supports_images: bool) -> ModelRequest {
    const NOTE: &str = "(image omitted: the current model does not accept images)";
    if supports_images {
        return request;
    }
    let items = request
        .items
        .into_iter()
        .map(|item| match item {
            ModelRequestItem::Image { .. } => ModelRequestItem::Message {
                role: Role::User,
                content: NOTE.to_owned(),
            },
            ModelRequestItem::FunctionCallOutput {
                call_id,
                mut output,
                images,
            } if !images.is_empty() => {
                output.push_str("\n\n");
                output.push_str(NOTE);
                ModelRequestItem::FunctionCallOutput {
                    call_id,
                    output,
                    images: Vec::new(),
                }
            }
            other => other,
        })
        .collect();
    ModelRequest { items, ..request }
}

/// Builds the SDK client and the model id from settings.
fn connect(settings: ClientConfig) -> (Client<OpenAIConfig>, String) {
    let mut config = OpenAIConfig::new().with_api_key(settings.api_key);
    if let Some(base_url) = settings.base_url {
        config = config.with_api_base(base_url);
    }
    (Client::with_config(config), settings.model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use srud_core::types::ImagePart;

    #[test]
    fn a_text_only_model_gets_notes_instead_of_images() {
        let request = ModelRequest {
            items: vec![
                ModelRequestItem::Image {
                    mime: "image/png".into(),
                    data: "AAAA".into(),
                },
                ModelRequestItem::FunctionCallOutput {
                    call_id: "c1".into(),
                    output: "loaded".into(),
                    images: vec![ImagePart::inline("image/png", "AAAA")],
                },
            ],
            tools: Vec::new(),
            instructions: None,
        };

        let request = without_images(request, false);

        assert!(matches!(
            &request.items[0],
            ModelRequestItem::Message {
                role: Role::User,
                content,
            } if content.contains("image omitted")
        ));
        let ModelRequestItem::FunctionCallOutput { output, images, .. } = &request.items[1] else {
            panic!("expected a tool result");
        };
        assert!(output.contains("image omitted"));
        assert!(images.is_empty());
    }

    #[test]
    fn a_vision_model_keeps_its_images() {
        let request = ModelRequest {
            items: vec![ModelRequestItem::Image {
                mime: "image/png".into(),
                data: "AAAA".into(),
            }],
            tools: Vec::new(),
            instructions: None,
        };

        let request = without_images(request, true);

        assert!(matches!(request.items[0], ModelRequestItem::Image { .. }));
    }
}

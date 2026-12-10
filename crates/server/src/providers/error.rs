use std::path::PathBuf;

use crate::config;

/// The rule a provider broke, and the values that sentence needs.
///
/// Kept apart from [`ProviderError`] so a client can word the refusal itself:
/// the variant names the rule, and its fields are the only things a translation
/// can place. English is still written here, for logs and for the clients that
/// read the message rather than the rule.
#[derive(Debug)]
pub enum InvalidProvider {
    /// The id is not one a model reference can start with.
    Id {
        /// The id as it was given.
        id: String,
    },
    /// The provider has no name.
    Name,
    /// The base URL is not an absolute HTTP or HTTPS URL.
    BaseUrl,
    /// A model in the list has no id.
    ModelId,
    /// Two models share an id.
    DuplicateModel {
        /// The id both of them use.
        id: String,
    },
    /// Two providers in the file share an id.
    DuplicateProvider {
        /// The id both of them use.
        id: String,
    },
    /// A model declares thinking but offers no level to choose.
    ThinkingLevelsMissing {
        /// The model that declares it.
        model: String,
    },
    /// A model's default thinking level is one it does not offer.
    ThinkingDefaultMissing {
        /// The model that defaults to it.
        model: String,
        /// The level it defaults to.
        level: String,
    },
    /// A model maps a thinking level to nothing.
    ThinkingBlankValue {
        /// The model whose level it is.
        model: String,
        /// The level that maps to nothing.
        level: String,
    },
}

impl InvalidProvider {
    /// The token a client translates by.
    ///
    /// Stable: it travels on the wire, so renaming one breaks every client that
    /// reads it rather than the message beside it.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Id { .. } => "invalid-id",
            Self::Name => "blank-name",
            Self::BaseUrl => "bad-base-url",
            Self::ModelId => "blank-model-id",
            Self::DuplicateModel { .. } => "duplicate-model",
            Self::DuplicateProvider { .. } => "duplicate-provider",
            Self::ThinkingLevelsMissing { .. } => "thinking-levels-missing",
            Self::ThinkingDefaultMissing { .. } => "thinking-default-missing",
            Self::ThinkingBlankValue { .. } => "thinking-blank-value",
        }
    }

    /// The values [`Self::kind`]'s wording has to place.
    #[must_use]
    pub fn params(&self) -> serde_json::Value {
        match self {
            Self::Id { id } => serde_json::json!({ "id": id }),
            Self::Name | Self::BaseUrl | Self::ModelId => serde_json::json!({}),
            Self::DuplicateModel { id } | Self::DuplicateProvider { id } => {
                serde_json::json!({ "id": id })
            }
            Self::ThinkingLevelsMissing { model } => serde_json::json!({ "model": model }),
            Self::ThinkingDefaultMissing { model, level }
            | Self::ThinkingBlankValue { model, level } => {
                serde_json::json!({ "model": model, "level": level })
            }
        }
    }
}

impl std::fmt::Display for InvalidProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Id { id } => write!(
                f,
                "ID `{id}` must be lowercase letters, digits, `-` or `_`, and start with a letter \
                 or digit"
            ),
            Self::Name => f.write_str("name must not be blank"),
            Self::BaseUrl => {
                f.write_str("base URL must be an absolute HTTP or HTTPS URL with no trailing slash")
            }
            Self::ModelId => f.write_str("a model ID must not be blank"),
            Self::DuplicateModel { id } => write!(f, "model ID `{id}` is listed twice"),
            Self::DuplicateProvider { id } => write!(f, "provider ID `{id}` is used twice"),
            Self::ThinkingLevelsMissing { model } => {
                write!(f, "model `{model}` declares thinking but lists no levels")
            }
            Self::ThinkingDefaultMissing { model, level } => write!(
                f,
                "model `{model}` defaults to thinking level `{level}`, which it does not list"
            ),
            Self::ThinkingBlankValue { model, level } => write!(
                f,
                "model `{model}` maps thinking level `{level}` to a blank value"
            ),
        }
    }
}

/// Why a provider document, or a change to one, was refused.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// There is no configuration directory to put the file in.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// The file could not be read or written.
    #[error("Cannot use {path}: {source}")]
    Io {
        /// The file that could not be used.
        path: PathBuf,
        /// What the filesystem said.
        source: std::io::Error,
    },

    /// The file does not hold what this build understands.
    #[error("{path} is not a provider file this build can read: {message}")]
    Parse {
        /// The file that could not be read.
        path: PathBuf,
        /// What was wrong with it.
        message: String,
    },

    /// A provider was rejected, and the rule it broke.
    #[error("Invalid provider: {0}")]
    Invalid(InvalidProvider),

    /// No configured provider has that id.
    #[error("No provider with ID `{0}`")]
    UnknownProvider(String),

    /// That provider does not offer that model.
    #[error("No model `{0}`")]
    UnknownModel(String),

    /// The reference is not `provider/model`.
    #[error("`{0}` is not a `provider/model` reference")]
    BadReference(String),
}

impl ProviderError {
    /// The rule this refusal names, as a token a client can word for itself.
    ///
    /// `None` when the failure is not a rule of ours: a filesystem error or a
    /// parse failure repeats words from somewhere else, and no table of ours
    /// can improve on them.
    #[must_use]
    pub fn kind(&self) -> Option<&'static str> {
        match self {
            Self::Config(_) | Self::Io { .. } | Self::Parse { .. } => None,
            Self::Invalid(rule) => Some(rule.kind()),
            Self::UnknownProvider(_) => Some("unknown-provider"),
            Self::UnknownModel(_) => Some("unknown-model"),
            Self::BadReference(_) => Some("bad-reference"),
        }
    }

    /// The values the token's wording has to place, empty when it needs none.
    #[must_use]
    pub fn params(&self) -> serde_json::Value {
        match self {
            Self::Invalid(rule) => rule.params(),
            Self::UnknownProvider(id) => serde_json::json!({ "id": id }),
            Self::UnknownModel(reference) => serde_json::json!({ "model": reference }),
            Self::BadReference(reference) => serde_json::json!({ "reference": reference }),
            Self::Config(_) | Self::Io { .. } | Self::Parse { .. } => serde_json::json!({}),
        }
    }
}

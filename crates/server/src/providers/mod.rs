//! Provider and model configuration.
//!
//! One file holds every provider the user has configured: the endpoint, the
//! credentials for it, and the models it offers. It lives under the
//! configuration directory as `providers.json` — a file the user may edit by
//! hand, which is why it is separate from the session logs the agent writes.
//!
//! # Why this is not a `configOptions` concern
//!
//! ACP's `configOptions` carry what a *session* may choose between, and their
//! values are plain strings. Credentials are neither per-session nor a string a
//! client should ever see, so they stay here: [`ProviderStore`] is read and
//! written by the agent's own `_srud/unstable/provider/*` methods, and what a
//! session sees is only the `providerId/modelId` reference it selected.
//!
//! # What a model reference is
//!
//! `providerId/modelId`. The provider is part of it because the same model id
//! (`gpt-4o`) is offered by several providers, so the id alone names nothing.
//! The split is on the first `/`, which is unambiguous because provider ids
//! never carry one. Model ids may: providers like SiliconFlow and OpenRouter
//! name their models `vendor/model`.

/// The one file format this build reads and writes.
///
/// A file written at another version is refused rather than guessed at: the
/// records it holds would be interpreted by rules that may no longer apply, and
/// a misread credential file is worse than a refused one.
pub const FORMAT_VERSION: u32 = 1;

/// The id of the session config option that selects a model.
pub const MODEL_OPTION_ID: &str = "model";

/// The label the model selector is shown under.
const MODEL_OPTION_NAME: &str = "Model";

/// The id of the session config option that selects a thinking level.
pub const THINKING_OPTION_ID: &str = "reasoning";

/// The label the thinking selector is shown under.
const THINKING_OPTION_NAME: &str = "Thinking";

mod error;
mod io;
mod store;
mod types;
mod validate;

pub use error::{InvalidProvider, ProviderError};
pub use store::{ModelFactory, ProviderStore};
pub use types::{Model, Provider, ProviderInput, Providers};

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use srud_core::client::{ModelClient, ModelError};
use srud_core::thinking::ThinkingRequest;
use srud_protocol::acp::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionConfigSelectOptions,
};
use srud_protocol::srud::methods::{ProviderModel, ProviderView};

use crate::config;

use super::error::ProviderError;
use super::io::{read, write};
use super::types::{mask, reference, thinking_label, Model, Provider, ProviderInput, Providers};
use super::validate::validate_provider;
use super::{MODEL_OPTION_ID, MODEL_OPTION_NAME, THINKING_OPTION_ID, THINKING_OPTION_NAME};

/// The provider file, and the copy of it held in memory.
///
/// Read once and kept, so a model reference is resolved per turn without
/// touching the disk. Writes go through the store, so the file and the copy
/// cannot disagree about what the user just configured.
///
/// The lock is a plain `RwLock` and the file operations are synchronous: this
/// file is a few kilobytes and is written when the user edits a setting, not on
/// any path a turn takes.
#[derive(Debug)]
pub struct ProviderStore {
    path: PathBuf,
    inner: RwLock<Providers>,
}

impl ProviderStore {
    /// Reads the provider file, or starts empty when there is none.
    ///
    /// # Errors
    ///
    /// [`ProviderError::Config`] when there is no configuration directory to
    /// look in, [`ProviderError::Io`] when the file cannot be read, and
    /// [`ProviderError::Parse`] when it holds something this build cannot
    /// interpret. A missing file is not an error: it means nothing is
    /// configured yet.
    pub fn load() -> Result<Self, ProviderError> {
        let path = config::providers_path()?;
        let providers = read(&path)?;
        Ok(Self {
            path,
            inner: RwLock::new(providers),
        })
    }

    /// Creates a store over a specific file, reading it now.
    ///
    /// For a caller that names the file itself rather than taking the default:
    /// a test, or a host with its own configuration source.
    pub fn with_path(path: impl Into<PathBuf>) -> Result<Self, ProviderError> {
        let path = path.into();
        let providers = read(&path)?;
        Ok(Self {
            path,
            inner: RwLock::new(providers),
        })
    }

    /// An empty store that writes to `path` on its first edit.
    ///
    /// For a host that must run without a readable provider file: the app stays
    /// usable, and the file it could not read is replaced only once the user
    /// actually saves something.
    #[must_use]
    pub fn empty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            inner: RwLock::new(Providers::default()),
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A copy of everything the store holds.
    #[must_use]
    pub fn snapshot(&self) -> Providers {
        self.inner.read().expect("provider lock poisoned").clone()
    }

    /// The model reference a new session should start from.
    #[must_use]
    pub fn start_reference(&self) -> Option<String> {
        self.snapshot().start_reference()
    }

    /// The provider and model a reference names, as a snapshot.
    ///
    /// # Errors
    ///
    /// As [`Providers::resolve`].
    pub fn resolve(&self, reference: &str) -> Result<(Provider, Model), ProviderError> {
        let providers = self.inner.read().expect("provider lock poisoned");
        let (provider, model) = providers.resolve(reference)?;
        Ok((provider.clone(), model.clone()))
    }

    /// Adds a provider, or replaces the one with the same id.
    ///
    /// # Errors
    ///
    /// [`ProviderError::Invalid`] when the provider does not pass validation, or
    /// [`ProviderError::Io`] when the change cannot be written — in which case
    /// nothing is applied, so what a caller reads back is what is on disk.
    pub fn upsert(&self, input: ProviderInput) -> Result<Providers, ProviderError> {
        let mut providers = self.inner.write().expect("provider lock poisoned");

        let existing = providers.provider(&input.id).cloned();
        let provider = Provider {
            id: input.id.clone(),
            name: input.name.trim().to_owned(),
            base_url: input.base_url.trim().trim_end_matches('/').to_owned(),
            // The request's silence is what "keep it" means: a panel that read a
            // masked key back and saved it unchanged must not overwrite the real
            // one with its own display value.
            api_key: match input.api_key {
                Some(key) => key.trim().to_owned(),
                None => existing
                    .as_ref()
                    .map(|p| p.api_key.clone())
                    .unwrap_or_default(),
            },
            // The id is trimmed here, not only checked trimmed: validation
            // compares trimmed values, and a stored reference has to be the one
            // `resolve` later looks up.
            models: input
                .models
                .into_iter()
                .map(|model| Model {
                    id: model.id.trim().to_owned(),
                    ..model
                })
                .collect(),
        };
        validate_provider(&provider)?;

        let next = match providers.providers.iter().position(|p| p.id == provider.id) {
            Some(index) => {
                let mut next = (*providers).clone();
                next.providers[index] = provider;
                next
            }
            None => {
                let mut next = (*providers).clone();
                next.providers.push(provider);
                next
            }
        };

        write(&self.path, &next)?;
        *providers = next;
        Ok(providers.clone())
    }

    /// Removes a provider.
    ///
    /// A `default` naming one of its models is cleared with it, rather than
    /// moved to another provider: silently starting new sessions on a model the
    /// user did not pick is a change they did not ask for.
    ///
    /// # Errors
    ///
    /// [`ProviderError::UnknownProvider`] when no provider has that id, and
    /// [`ProviderError::Io`] when the removal cannot be written — in which case
    /// nothing is applied.
    pub fn delete(&self, provider_id: &str) -> Result<Providers, ProviderError> {
        let mut providers = self.inner.write().expect("provider lock poisoned");
        if providers.provider(provider_id).is_none() {
            return Err(ProviderError::UnknownProvider(provider_id.to_owned()));
        }

        let mut next = (*providers).clone();
        next.providers.retain(|provider| provider.id != provider_id);
        if next
            .default
            .as_deref()
            .is_some_and(|default| next.resolve(default).is_err())
        {
            next.default = None;
        }

        write(&self.path, &next)?;
        *providers = next;
        Ok(providers.clone())
    }

    /// Sets the model new sessions start from.
    ///
    /// The only writer of `default`. Switching a model inside a session goes
    /// through `session/set_config_option`, which does not touch this — a
    /// session's choice is its own, and ACP has no way to express "change it
    /// everywhere".
    ///
    /// # Errors
    ///
    /// [`ProviderError::BadReference`], [`ProviderError::UnknownProvider`] or
    /// [`ProviderError::UnknownModel`] when the reference names nothing
    /// configured, and [`ProviderError::Io`] when the change cannot be written.
    pub fn set_default(&self, reference: &str) -> Result<Providers, ProviderError> {
        let mut providers = self.inner.write().expect("provider lock poisoned");
        providers.resolve(reference)?;

        let mut next = (*providers).clone();
        next.default = Some(reference.to_owned());
        write(&self.path, &next)?;
        *providers = next;
        Ok(providers.clone())
    }

    /// The model selector, as a session is offered it.
    ///
    /// Grouped by provider, since that is the two-level shape the choice
    /// actually has. Returns `None` when nothing is configured: a session with
    /// no model to pick from is better off with no selector at all than one
    /// offering an empty list.
    ///
    /// `current` is the session's own selection. It is shown even when it no
    /// longer resolves — a provider the user has since deleted — so that a
    /// session whose model has gone is visibly in that state rather than
    /// silently reading as some other model.
    #[must_use]
    pub fn session_config_options(
        &self,
        current: Option<&str>,
        current_thinking: Option<&str>,
    ) -> Option<Vec<SessionConfigOption>> {
        let providers = self.inner.read().expect("provider lock poisoned");
        if providers.providers.is_empty() {
            return None;
        }
        let mut groups: Vec<SessionConfigSelectGroup> = providers
            .providers
            .iter()
            .filter(|provider| !provider.models.is_empty())
            .map(|provider| {
                SessionConfigSelectGroup::new(
                    provider.id.clone(),
                    provider.name.clone(),
                    provider
                        .models
                        .iter()
                        .map(|model| {
                            SessionConfigSelectOption::new(
                                reference(&provider.id, &model.id),
                                model.label(),
                            )
                        })
                        .collect(),
                )
            })
            .collect();

        // No provider offers a model, so there is nothing to pick from and no
        // selector to offer. A provider is allowed to exist before its models
        // are — it is added first, and models are added to it after.
        if groups.is_empty() {
            return None;
        }

        // A selection that no longer resolves is kept as the current value, and
        // added as its own group so the client can render it. Without this the
        // selector would show a value that is not in its own list.
        let known = groups.iter().any(|group| {
            group
                .options
                .iter()
                .any(|option| option.value.0.as_ref() == current.unwrap_or_default())
        });
        if let Some(current) = current {
            if !known {
                groups.push(SessionConfigSelectGroup::new(
                    "unavailable",
                    "Unavailable",
                    vec![SessionConfigSelectOption::new(
                        current.to_owned(),
                        current.to_owned(),
                    )],
                ));
            }
        }

        // The session's own choice, or nothing. An empty value is how "no model
        // chosen yet" travels: the client renders its placeholder, and picking
        // one is the first thing its user does.
        let current_value = current.map(ToOwned::to_owned).unwrap_or_default();

        let mut option = SessionConfigOption::select(
            MODEL_OPTION_ID,
            MODEL_OPTION_NAME,
            current_value,
            SessionConfigSelectOptions::Grouped(groups),
        );
        option.description = Some("The provider and model this conversation uses.".to_owned());
        option.category = Some(SessionConfigOptionCategory::Model);
        let mut options = vec![option];

        // The thinking level is offered only for the model actually selected.
        // A level is meaningless without the model that declares it, and a
        // model whose reference no longer resolves has nothing to project onto.
        let selected = current.and_then(|reference| providers.resolve(reference).ok());
        if let Some((_, model)) = selected {
            if let Some(level) = model.thinking_level(current_thinking) {
                let choices = model
                    .thinking
                    .as_ref()
                    .map(|thinking| {
                        thinking
                            .levels
                            .keys()
                            .map(|level| {
                                SessionConfigSelectOption::new(
                                    level.as_str(),
                                    thinking_label(*level),
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let mut thinking = SessionConfigOption::select(
                    THINKING_OPTION_ID,
                    THINKING_OPTION_NAME,
                    level.as_str(),
                    SessionConfigSelectOptions::Ungrouped(choices),
                );
                thinking.description =
                    Some("How much the model is allowed to think before answering.".to_owned());
                thinking.category = Some(SessionConfigOptionCategory::ThoughtLevel);
                options.push(thinking);
            }
        }

        Some(options)
    }

    /// The providers as the wire shows them: keys masked, never sent whole.
    #[must_use]
    pub fn views(&self) -> Vec<ProviderView> {
        self.inner
            .read()
            .expect("provider lock poisoned")
            .providers
            .iter()
            .map(|provider| ProviderView {
                id: provider.id.clone(),
                name: provider.name.clone(),
                base_url: provider.base_url.clone(),
                api_key: mask(&provider.api_key),
                has_key: !provider.api_key.is_empty(),
                models: provider
                    .models
                    .iter()
                    .map(|model| ProviderModel {
                        id: model.id.clone(),
                        name: model.name.clone(),
                        modalities: model.modalities.clone(),
                        context_window: model.context_window,
                        thinking: model.thinking.clone(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// The model reference new sessions start from, as the wire reports it.
    #[must_use]
    pub fn default_reference(&self) -> Option<String> {
        self.inner
            .read()
            .expect("provider lock poisoned")
            .default
            .clone()
    }
}

/// Builds a model client for one configured provider.
///
/// Implemented by the host, not here: which SDK talks to a provider is the
/// host's decision, and this crate does not depend on one. See the module notes
/// in `crate::lib` for why the model client is the host's to supply.
pub trait ModelFactory: Send + Sync {
    /// Builds a client that sends `model` to `provider`'s endpoint.
    ///
    /// `thinking` is the selection this turn should send, already resolved
    /// against the model's declared levels; `None` means the model declares no
    /// thinking control.
    ///
    /// # Errors
    ///
    /// Returns [`ModelError::Config`] when the settings cannot make a client —
    /// an empty key for an endpoint that needs one, above all.
    fn build(
        &self,
        provider: &Provider,
        model: &Model,
        thinking: Option<ThinkingRequest>,
    ) -> Result<Arc<dyn ModelClient>, ModelError>;
}

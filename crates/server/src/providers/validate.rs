use srud_protocol::srud::methods::ThinkingConfig;

use super::error::{InvalidProvider, ProviderError};
use super::types::{Provider, Providers};

/// Whether a provider id is usable as the first half of a model reference.
///
/// `[a-z0-9][a-z0-9-_]*`: lowercase, so two ids differing only in case cannot
/// both be configured into a reference that reads as one; and no `/`, which is
/// what a reference splits on.
fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Whether a base URL is one this agent will send a key to.
///
/// Absolute `http` or `https` only. A relative value names a different host
/// depending on who resolves it — the same reason [`config::home`] refuses one.
/// `http` is allowed so a local endpoint can be pointed at directly.
pub(super) fn valid_base_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.is_empty() || url.ends_with('/') {
        return false;
    }
    if rest.chars().any(char::is_whitespace) {
        return false;
    }
    // The authority must be there and must not itself be a path.
    rest.split('/').next().is_some_and(|host| !host.is_empty())
}

/// Checks a provider is one this agent can talk to.
pub(super) fn validate_provider(provider: &Provider) -> Result<(), ProviderError> {
    if !valid_id(&provider.id) {
        return Err(ProviderError::Invalid(InvalidProvider::Id {
            id: provider.id.clone(),
        }));
    }
    if provider.name.is_empty() {
        return Err(ProviderError::Invalid(InvalidProvider::Name));
    }
    if !valid_base_url(&provider.base_url) {
        // The value itself is not repeated back: it is in the field above,
        // and a long one would drown the sentence.
        return Err(ProviderError::Invalid(InvalidProvider::BaseUrl));
    }
    // An empty `models` is allowed: a provider is added first and has models
    // added to it afterwards, and a half-filled one is not a broken file. It
    // offers nothing to pick, which is what the selector checks for itself.

    let mut seen = std::collections::BTreeSet::new();
    for model in &provider.models {
        let id = model.id.trim();
        if id.is_empty() {
            return Err(ProviderError::Invalid(InvalidProvider::ModelId));
        }
        if !seen.insert(id) {
            return Err(ProviderError::Invalid(InvalidProvider::DuplicateModel {
                id: id.to_owned(),
            }));
        }
        validate_thinking(id, model.thinking.as_ref())?;
    }
    Ok(())
}

/// Checks the thinking controls a model declares.
///
/// A model with no `thinking` block is fine: it simply has no thinking control.
/// One that declares controls must be usable as written — a `default` that names
/// a level it does not offer, or a blank level value, would make every request
/// either invalid or ambiguous, and the file is read before any turn runs.
fn validate_thinking(
    model_id: &str,
    thinking: Option<&ThinkingConfig>,
) -> Result<(), ProviderError> {
    let Some(thinking) = thinking else {
        return Ok(());
    };
    if thinking.levels.is_empty() {
        return Err(ProviderError::Invalid(
            InvalidProvider::ThinkingLevelsMissing {
                model: model_id.to_owned(),
            },
        ));
    }
    if !thinking.levels.contains_key(&thinking.default) {
        return Err(ProviderError::Invalid(
            InvalidProvider::ThinkingDefaultMissing {
                model: model_id.to_owned(),
                level: thinking.default.to_string(),
            },
        ));
    }
    for (level, value) in &thinking.levels {
        if value.trim().is_empty() {
            return Err(ProviderError::Invalid(
                InvalidProvider::ThinkingBlankValue {
                    model: model_id.to_owned(),
                    level: level.to_string(),
                },
            ));
        }
    }
    Ok(())
}

/// Checks a whole document as a stored file describes it.
///
/// Stricter than a single provider's check because a file is read as one thing:
/// two providers sharing an id would make every reference to it ambiguous, and
/// nothing later could tell which one was meant.
pub(super) fn validate_document(providers: &Providers) -> Result<(), ProviderError> {
    let mut seen = std::collections::BTreeSet::new();
    for provider in &providers.providers {
        validate_provider(provider)?;
        if !seen.insert(provider.id.as_str()) {
            return Err(ProviderError::Invalid(InvalidProvider::DuplicateProvider {
                id: provider.id.clone(),
            }));
        }
    }
    // A `default` that names nothing is tolerated rather than refused: the file
    // is user-editable, and a dangling reference should cost the default, not
    // every provider in the file. `start_reference` answers `None` when it sees
    // one, which is the same answer it gives when nothing has been chosen.
    Ok(())
}

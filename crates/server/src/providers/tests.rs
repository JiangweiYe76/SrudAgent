use std::path::PathBuf;

use srud_protocol::acp::SessionConfigOptionCategory;
use srud_protocol::srud::methods::{ThinkingConfig, ThinkingLevel};

use super::types::{mask, split_reference};
use super::validate::valid_base_url;
use super::*;
use crate::config;
use crate::test_env::{self, Guard};

/// A store over a file of its own under the system temp directory.
fn store() -> (ProviderStore, PathBuf, Guard) {
    let guard = Guard::take(&[config::HOME_VAR]);
    let dir = test_env::unique_dir("srud-providers");
    std::env::set_var(config::HOME_VAR, &dir);
    let path = dir.join(config::PROVIDERS_FILE);
    let store = ProviderStore::load().expect("an empty store");
    (store, path, guard)
}

fn sample(id: &str, key: Option<&str>) -> ProviderInput {
    ProviderInput {
        id: id.to_owned(),
        name: format!("Provider {id}"),
        base_url: format!("https://{id}.example/v1"),
        api_key: key.map(ToOwned::to_owned),
        models: vec![
            Model {
                id: "small".into(),
                name: Some("Small".into()),
                modalities: vec![],
                context_window: None,
                thinking: None,
            },
            Model {
                id: "large".into(),
                name: None,
                modalities: vec![],
                context_window: None,
                thinking: None,
            },
        ],
    }
}

#[test]
fn a_missing_file_is_an_empty_configuration() {
    let (store, path, _env) = store();
    assert!(!path.exists(), "nothing was created by reading");
    assert_eq!(store.snapshot(), Providers::default());
    assert!(store.start_reference().is_none());
    assert!(store.session_config_options(None, None).is_none());
}

#[test]
fn a_written_provider_reads_back() {
    let (store, path, _env) = store();
    store.upsert(sample("openai", Some("sk-test"))).unwrap();

    let reread = ProviderStore::with_path(&path).expect("a file to read");
    let providers = reread.snapshot();
    assert_eq!(providers.providers.len(), 1);
    assert_eq!(providers.providers[0].api_key, "sk-test");
    assert_eq!(providers.providers[0].base_url, "https://openai.example/v1");
}

#[cfg(unix)]
#[test]
fn the_file_is_readable_only_by_its_owner() {
    let (store, path, _env) = store();
    store.upsert(sample("openai", Some("sk-test"))).unwrap();

    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "credentials are not world-readable");
}

#[cfg(unix)]
#[test]
fn an_existing_loose_file_is_tightened() {
    let (store, path, _env) = store();
    std::fs::write(
        &path,
        r#"{"version":1,"providers":[{"id":"a","name":"A","baseUrl":"https://a.example/v1","apiKey":"k","models":[{"id":"m"}]}]}"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    store.upsert(sample("b", Some("k"))).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn an_absent_key_on_a_write_keeps_the_stored_one() {
    // The panel reads a masked key back. Saving it unchanged must not write
    // the mask in place of the credential.
    let (store, _path, _env) = store();
    store.upsert(sample("openai", Some("sk-secret"))).unwrap();

    let mut edit = sample("openai", None);
    edit.name = "Renamed".into();
    store.upsert(edit).unwrap();

    let providers = store.snapshot();
    assert_eq!(providers.providers[0].name, "Renamed");
    assert_eq!(providers.providers[0].api_key, "sk-secret");
}

#[test]
fn an_empty_key_clears_it() {
    let (store, _path, _env) = store();
    store.upsert(sample("local", Some("sk-secret"))).unwrap();
    store.upsert(sample("local", Some(""))).unwrap();

    assert_eq!(store.snapshot().providers[0].api_key, "");
    assert_eq!(store.views()[0].api_key, None);
    assert!(!store.views()[0].has_key);
}

#[test]
fn a_key_is_never_reported_whole() {
    let (store, _path, _env) = store();
    store
        .upsert(sample("openai", Some("sk-abcdefghijklmnop")))
        .unwrap();

    let view = &store.views()[0];
    assert_eq!(view.api_key.as_deref(), Some("sk-…mnop"));
    assert!(view.has_key);
}

#[test]
fn a_short_key_shows_nothing_of_itself() {
    assert_eq!(mask("sk-1234"), Some("…".to_owned()));
    assert_eq!(mask(""), None);
}

#[test]
fn a_provider_that_fails_validation_is_refused_and_nothing_is_written() {
    let (store, path, _env) = store();

    let mut bad = sample("OpenAI", None);
    bad.id = "OpenAI".into();
    assert!(matches!(store.upsert(bad), Err(ProviderError::Invalid(_))));

    let mut insecure = sample("openai", None);
    insecure.base_url = "ftp://openai.example/v1".into();
    assert!(matches!(
        store.upsert(insecure),
        Err(ProviderError::Invalid(_))
    ));

    let mut blank = sample("openai", None);
    blank.models = vec![Model {
        id: "  ".into(),
        name: None,
        modalities: vec![],
        context_window: None,
        thinking: None,
    }];
    assert!(matches!(
        store.upsert(blank),
        Err(ProviderError::Invalid(_))
    ));

    let mut duplicate = sample("openai", None);
    duplicate.models = vec![
        Model {
            id: "same".into(),
            name: None,
            modalities: vec![],
            context_window: None,
            thinking: None,
        },
        Model {
            id: "same".into(),
            name: None,
            modalities: vec![],
            context_window: None,
            thinking: None,
        },
    ];
    assert!(matches!(
        store.upsert(duplicate),
        Err(ProviderError::Invalid(_))
    ));

    assert!(!path.exists(), "a refused write leaves no file");
    assert!(store.snapshot().providers.is_empty());
}

#[test]
fn a_refusal_reads_as_a_sentence() {
    // A client with no wording for the rule, and the logs, read this as
    // written, so it is copy rather than an internal fragment: a
    // lowercase opener reads as a leaked detail.
    let (store, _path, _env) = store();

    let mut relative = sample("openai", None);
    relative.base_url = "openai.example/v1".into();
    let text = store
        .upsert(relative)
        .expect_err("a relative base URL is refused")
        .to_string();

    assert_eq!(
        text,
        "Invalid provider: base URL must be an absolute HTTP or HTTPS URL with no \
         trailing slash"
    );
}

#[test]
fn a_refusal_names_the_rule_a_client_words() {
    // The token and the values are what a client translates by, so both
    // travel with the refusal rather than being read out of its sentence.
    let err = ProviderError::Invalid(InvalidProvider::DuplicateModel {
        id: "o3".to_owned(),
    });

    assert_eq!(err.kind(), Some("duplicate-model"));
    assert_eq!(err.params(), serde_json::json!({ "id": "o3" }));
}

#[test]
fn a_failure_that_is_not_a_rule_names_nothing() {
    // A filesystem failure repeats words from the OS, which no wording of
    // ours can improve on: it is shown as it came.
    let err = ProviderError::Io {
        path: PathBuf::from("/home/x/providers.json"),
        source: std::io::Error::other("denied"),
    };

    assert_eq!(err.kind(), None);
}

#[test]
fn a_slash_in_a_model_id_is_allowed() {
    // Some providers name their models `vendor/model` — SiliconFlow and
    // OpenRouter both do — and the reference stays unambiguous because the
    // split is on the first slash and provider ids never carry one.
    let (store, _path, _env) = store();
    let mut slashed = sample("siliconflow", None);
    slashed.models[0].id = "Qwen/Qwen3.5-4B".into();
    store.upsert(slashed).unwrap();

    let (provider, model) = store.resolve("siliconflow/Qwen/Qwen3.5-4B").unwrap();
    assert_eq!(provider.id, "siliconflow");
    assert_eq!(model.id, "Qwen/Qwen3.5-4B");

    store.set_default("siliconflow/Qwen/Qwen3.5-4B").unwrap();
    assert_eq!(
        store.start_reference().as_deref(),
        Some("siliconflow/Qwen/Qwen3.5-4B")
    );
}

#[test]
fn a_relative_base_url_is_refused() {
    assert!(valid_base_url("https://api.example/v1"));
    assert!(valid_base_url("http://127.0.0.1:8080/v1"));
    assert!(!valid_base_url("ftp://api.example/v1"));
    assert!(!valid_base_url("/v1"));
    assert!(!valid_base_url("api.example/v1"));
    assert!(!valid_base_url("https://api.example/v1/"));
    assert!(!valid_base_url("https://"));
    assert!(!valid_base_url("http://"));
    assert!(!valid_base_url("https:// /v1"));
}

#[test]
fn a_reference_splits_on_the_first_slash_only() {
    assert_eq!(split_reference("openai/gpt-4o"), Some(("openai", "gpt-4o")));
    assert_eq!(split_reference("openai/a/b"), Some(("openai", "a/b")));
    assert_eq!(split_reference("openai"), None);
    assert_eq!(split_reference("/gpt"), None);
    assert_eq!(split_reference("openai/"), None);
}

#[test]
fn resolving_an_unknown_provider_or_model_says_which() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();

    assert!(matches!(
        store.resolve("missing/small"),
        Err(ProviderError::UnknownProvider(_))
    ));
    assert!(matches!(
        store.resolve("openai/missing"),
        Err(ProviderError::UnknownModel(_))
    ));
    assert!(matches!(
        store.resolve("nonsense"),
        Err(ProviderError::BadReference(_))
    ));
    let (provider, model) = store.resolve("openai/small").unwrap();
    assert_eq!(provider.id, "openai");
    assert_eq!(model.id, "small");
}

#[test]
fn the_start_reference_is_the_default_when_it_resolves() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    store.upsert(sample("deepseek", None)).unwrap();
    store.set_default("deepseek/large").unwrap();

    assert_eq!(store.start_reference().as_deref(), Some("deepseek/large"));
}

#[test]
fn without_a_default_there_is_nothing_to_start_on() {
    // Providers are not a choice: they are what there is to choose between.
    // Nothing is picked on the user's behalf, here or anywhere else.
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    store.upsert(sample("deepseek", None)).unwrap();

    assert_eq!(store.default_reference(), None);
    assert_eq!(store.start_reference(), None);
}

#[test]
fn a_default_that_names_nothing_leaves_no_start_reference() {
    // Deleting the provider a default pointed into costs the default. What
    // is left is a store with a provider and nothing chosen, which is the
    // same state as one where nobody ever chose — not a licence to pick the
    // first thing in the file.
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    store.set_default("openai/small").unwrap();
    store.upsert(sample("deepseek", None)).unwrap();
    store.delete("openai").unwrap();

    assert_eq!(store.default_reference(), None, "the dangling default went");
    assert_eq!(store.start_reference(), None);
}

#[test]
fn setting_a_default_that_names_nothing_is_refused() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    assert!(matches!(
        store.set_default("openai/missing"),
        Err(ProviderError::UnknownModel(_))
    ));
}

#[test]
fn deleting_an_unknown_provider_is_refused() {
    let (store, _path, _env) = store();
    assert!(matches!(
        store.delete("missing"),
        Err(ProviderError::UnknownProvider(_))
    ));
}

#[test]
fn deleting_keeps_the_other_providers_default() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    store.upsert(sample("deepseek", None)).unwrap();
    store.set_default("deepseek/large").unwrap();

    store.delete("openai").unwrap();

    assert_eq!(store.default_reference().as_deref(), Some("deepseek/large"));
}

#[test]
fn the_selector_groups_by_provider() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    store.upsert(sample("deepseek", None)).unwrap();

    let options = store
        .session_config_options(None, None)
        .expect("a selector");
    assert_eq!(options.len(), 1, "one option, the model");
    assert_eq!(options[0].id.0.as_ref(), MODEL_OPTION_ID);

    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[0].kind else {
        panic!("the model option is a select");
    };
    let srud_protocol::acp::SessionConfigSelectOptions::Grouped(groups) = &select.options else {
        panic!("grouped by provider");
    };
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "Provider openai");
    assert_eq!(groups[0].options.len(), 2);
    assert_eq!(groups[0].options[0].value.0.as_ref(), "openai/small");
    assert_eq!(groups[0].options[0].name, "Small");
    // A model with no name of its own is shown under its id.
    assert_eq!(groups[0].options[1].name, "large");
    assert_eq!(select.current_value.0.as_ref(), "");
}

#[test]
fn a_selection_that_no_longer_resolves_is_still_shown() {
    // A session whose provider was deleted must read as unavailable rather
    // than silently as some other model.
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();

    let options = store
        .session_config_options(Some("gone/model"), None)
        .unwrap();
    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[0].kind else {
        panic!("select");
    };
    let srud_protocol::acp::SessionConfigSelectOptions::Grouped(groups) = &select.options else {
        panic!("grouped");
    };
    assert_eq!(select.current_value.0.as_ref(), "gone/model");
    assert_eq!(groups.len(), 2, "the unavailable one gets its own group");
    assert_eq!(groups[1].name, "Unavailable");
    assert_eq!(groups[1].options[0].value.0.as_ref(), "gone/model");
}

#[test]
fn the_selector_opens_with_nothing_chosen() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();

    let options = store.session_config_options(None, None).unwrap();
    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[0].kind else {
        panic!("select");
    };
    assert_eq!(
        select.current_value.0.as_ref(),
        "",
        "no model is chosen until someone chooses one"
    );
}

#[test]
fn a_provider_with_no_models_yet_offers_no_selector() {
    // The provider is added first and its models after, so this is a state a
    // user passes through rather than one to refuse.
    let (store, _path, _env) = store();
    let mut bare = sample("openai", None);
    bare.models.clear();
    store.upsert(bare).unwrap();

    assert_eq!(store.session_config_options(None, None), None);
}

#[test]
fn a_provider_only_offers_the_models_it_has() {
    // One provider with models and one without: the second is a group with
    // nothing in it, which is not a group.
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();
    let mut bare = sample("deepseek", None);
    bare.models.clear();
    store.upsert(bare).unwrap();

    let options = store
        .session_config_options(None, None)
        .expect("a selector");
    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[0].kind else {
        panic!("select");
    };
    let srud_protocol::acp::SessionConfigSelectOptions::Grouped(groups) = &select.options else {
        panic!("grouped");
    };
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "Provider openai");
}

/// A provider whose one model declares thinking levels.
fn thinking_provider() -> ProviderInput {
    let mut provider = sample("thinking", None);
    provider.models = vec![Model {
        id: "m".into(),
        name: None,
        modalities: Vec::new(),
        context_window: None,
        thinking: Some(ThinkingConfig {
            default: ThinkingLevel::High,
            levels: [
                (ThinkingLevel::Low, "low".to_owned()),
                (ThinkingLevel::Medium, "medium".to_owned()),
                (ThinkingLevel::High, "high".to_owned()),
            ]
            .into_iter()
            .collect(),
        }),
    }];
    provider
}

#[test]
fn a_thinking_model_offers_the_levels_it_declares() {
    let (store, _path, _env) = store();
    store.upsert(thinking_provider()).unwrap();

    let options = store
        .session_config_options(Some("thinking/m"), None)
        .expect("selectors");
    assert_eq!(options.len(), 2, "the model and the thinking level");
    assert_eq!(options[1].id.0.as_ref(), THINKING_OPTION_ID);
    assert_eq!(
        options[1].category,
        Some(SessionConfigOptionCategory::ThoughtLevel)
    );

    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[1].kind else {
        panic!("the thinking option is a select");
    };
    assert_eq!(select.current_value.0.as_ref(), "high");
    let srud_protocol::acp::SessionConfigSelectOptions::Ungrouped(choices) = &select.options else {
        panic!("a flat list of levels");
    };
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.value.0.as_ref())
            .collect::<Vec<_>>(),
        ["low", "medium", "high"]
    );
}

#[test]
fn a_stored_level_the_model_lost_projects_down() {
    let (store, _path, _env) = store();
    store.upsert(thinking_provider()).unwrap();

    let options = store
        .session_config_options(Some("thinking/m"), Some("max"))
        .expect("selectors");
    let srud_protocol::acp::SessionConfigKind::Select(select) = &options[1].kind else {
        panic!("select");
    };
    assert_eq!(select.current_value.0.as_ref(), "high");
}

#[test]
fn a_model_without_thinking_offers_no_level_option() {
    let (store, _path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();

    let options = store
        .session_config_options(Some("openai/small"), None)
        .expect("a selector");
    assert_eq!(options.len(), 1);
}

#[test]
fn a_thinking_default_must_name_a_level_it_lists() {
    let (store, _path, _env) = store();
    let mut provider = thinking_provider();
    provider.models[0]
        .thinking
        .as_mut()
        .unwrap()
        .levels
        .remove(&ThinkingLevel::High);

    assert!(matches!(
        store.upsert(provider),
        Err(ProviderError::Invalid(_))
    ));
}

#[test]
fn a_blank_thinking_value_is_refused() {
    let (store, _path, _env) = store();
    let mut provider = thinking_provider();
    provider.models[0]
        .thinking
        .as_mut()
        .unwrap()
        .levels
        .insert(ThinkingLevel::High, "   ".into());

    assert!(matches!(
        store.upsert(provider),
        Err(ProviderError::Invalid(_))
    ));
}

#[test]
fn the_default_level_is_what_a_request_sends() {
    let model = thinking_provider().models.remove(0);
    let request = model.thinking_request(None).expect("thinking is declared");
    assert_eq!(request.value, "high");
    assert!(!request.off);

    let request = model
        .thinking_request(Some("max".into()))
        .expect("thinking is declared");
    assert_eq!(request.value, "high", "max is not offered, so high wins");

    let request = model
        .thinking_request(Some("off".into()))
        .expect("thinking is declared");
    assert_eq!(
        request.value, "low",
        "off is unavailable, so the weakest offered level wins"
    );
    assert!(!request.off);
}

#[test]
fn a_file_at_another_version_is_refused() {
    let (_store, path, _env) = store();
    std::fs::write(&path, r#"{"version":99,"providers":[]}"#).unwrap();

    assert!(matches!(
        ProviderStore::with_path(&path),
        Err(ProviderError::Parse { .. })
    ));
}

#[test]
fn a_file_with_two_providers_of_one_id_is_refused() {
    let (_store, path, _env) = store();
    std::fs::write(
        &path,
        r#"{"version":1,"providers":[
            {"id":"a","name":"A","baseUrl":"https://a.example/v1","models":[{"id":"m"}]},
            {"id":"a","name":"B","baseUrl":"https://b.example/v1","models":[{"id":"n"}]}]}"#,
    )
    .unwrap();

    assert!(matches!(
        ProviderStore::with_path(&path),
        Err(ProviderError::Parse { .. })
    ));
}

#[test]
fn a_file_that_is_not_json_is_refused() {
    let (_store, path, _env) = store();
    std::fs::write(&path, "not json at all").unwrap();

    assert!(matches!(
        ProviderStore::with_path(&path),
        Err(ProviderError::Parse { .. })
    ));
}

#[test]
fn the_written_file_carries_the_format_version() {
    let (store, path, _env) = store();
    store.upsert(sample("openai", None)).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["version"], serde_json::json!(FORMAT_VERSION));
    assert_eq!(
        value["providers"][0]["baseUrl"],
        "https://openai.example/v1"
    );
    assert_eq!(
        value["providers"][0]["models"][0]["name"], "Small",
        "a named model keeps its name; an unnamed one omits the field"
    );
    assert!(value["providers"][0]["models"][1].get("name").is_none());
}

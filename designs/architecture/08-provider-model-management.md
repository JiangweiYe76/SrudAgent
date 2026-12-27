# 08 · Provider and Model Management

How providers, credentials, and model choices are stored and selected. The split is deliberate:

- **Selection** — which model a session uses, and its thinking level — travels over standard ACP `configOptions`.
- **Administration** — endpoints, keys, model lists, and the global default — travels over `_srud/unstable/provider/*` and lives in `$SRUD_HOME/providers.json`.

Code references: `crates/server/src/providers/` (`types.rs`, `store.rs`, `validate.rs`, `io.rs`, `error.rs`), `crates/server/src/agent/{provider,model}.rs`, `crates/desktop/src-tauri/src/lib.rs`, `crates/client/src/openai/`.

## 1. Provider catalog

`providers.json` under the configuration directory:

```json
{
  "version": 1,
  "default": "openai/gpt-5",
  "providers": [
    {
      "id": "openai",
      "name": "OpenAI",
      "baseUrl": "https://api.openai.com/v1",
      "apiKey": "sk-…",
      "models": [
        {
          "id": "gpt-5",
          "name": "GPT-5",
          "modalities": ["image"],
          "contextWindow": 200000,
          "thinking": {
            "default": "medium",
            "levels": { "off": "none", "low": "low", "medium": "medium", "high": "high" }
          }
        }
      ]
    }
  ]
}
```

Field rules:

- `version` must be `1` (`FORMAT_VERSION`); any other value makes the file unreadable.
- `id`: `[a-z0-9][a-z0-9-_]*`, lowercase, no `/`.
- `name`: non-blank.
- `baseUrl`: absolute `http://` or `https://`, no trailing slash, non-empty host.
- `apiKey`: may be empty for a local endpoint. Masked in every response.
- `models`: may be empty. Model ids are trimmed, non-blank, unique within the provider. Model ids may contain `/` (for example `vendor/model`).
- `modalities`: list of `"image"`/`"text"` etc.; the desktop enables images on a client when the model lists `image`.
- `contextWindow`: optional; when set, it is used as `usage_update.size` and enables usage reports.
- `thinking`: optional. When present, `levels` must be non-empty, `default` must be one of the keys, and every value must be non-blank. Keys are the model-agnostic levels `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; values are the strings sent to the provider.

A missing file means nothing is configured. A malformed file or invalid document is reported as a parse error; the desktop starts with an empty in-memory store in that case (`ProviderStore::empty`) and overwrites the file only on the next save. Writes go to `<path>.tmp`, are restricted to `0600` on unix, and are renamed over the target. The in-memory copy and the file are updated together under a write lock; a failed write changes nothing.

`default` names the model new sessions start from. A dangling `default` (naming a deleted provider/model) is tolerated on read but `start_reference()` returns `None`. Deleting a provider clears `default` if it named one of that provider's models. Nothing is inferred from provider order.

## 2. Administration methods

Wire shapes (`crates/protocol/src/srud/methods.rs`):

| Method | Params | Result |
| --- | --- | --- |
| `_srud/unstable/provider/list` | `{}` | `{ providers: ProviderView[], default?: string }` |
| `_srud/unstable/provider/set` | `{ provider: ProviderInput }` | same catalog shape |
| `_srud/unstable/provider/delete` | `{ providerId }` | same catalog shape |
| `_srud/unstable/provider/set_default` | `{ model: "providerId/modelId" }` | same catalog shape |

`ProviderView` carries `{ id, name, baseUrl, apiKey, hasKey, models }`, where `apiKey` is the masked key (`sk-…1234`; `…` for keys of 8 characters or fewer; `null` when empty) and `hasKey` tells whether a key exists.

`ProviderInput` carries `{ id, name, baseUrl, apiKey?, models }`. `apiKey` is optional on write: omitted or `null` keeps the stored key (so a panel that read a masked key back can save unchanged); `""` clears it. `set` replaces the provider's full model list.

Validation failures answer `INVALID_PARAMS` with `data: { kind, params }` where `kind` is one of `invalid-id`, `blank-name`, `bad-base-url`, `blank-model-id`, `duplicate-model`, `duplicate-provider`, `thinking-levels-missing`, `thinking-default-missing`, `thinking-blank-value`, `unknown-provider`, `unknown-model`, `bad-reference`. I/O and parse failures answer `INTERNAL_ERROR`.

The desktop shell intercepts `_srud/unstable/provider/*` in `rpc_request` and answers directly from the shared `ProviderStore` (`handle_provider_command` in `crates/desktop/src-tauri/src/lib.rs`), so the settings panel and the agent see one live store. The agent also registers handlers for hosts that dispatch directly to `Agent::handle`. Without a store, the agent's handlers answer `METHOD_NOT_FOUND`.

## 3. Model references and resolution

A model reference is `providerId/modelId`, split on the first `/` (provider ids never contain `/`). `Providers::resolve` returns the provider and model or a specific error (`bad-reference`, `unknown-provider`, `unknown-model`).

The model client is built per turn, not held for the session:

- `resolve_client` (`crates/server/src/agent/model.rs`) takes the session's model reference and thinking level, resolves them against the current catalog, and calls the host's `ModelFactory::build(provider, model, thinking_request)`.
- The host supplies the factory. The desktop's `ChatFactory` builds a `ChatClient` from `crates/client` with the provider's base URL and key, the model id, the resolved thinking request, and image support from the model's modalities. The client crate also contains a `ResponsesClient` (`POST /responses`); the desktop uses `ChatClient` (`POST /chat/completions`).
- A session with no model reference falls back to the host-fixed client when one was supplied. The desktop supplies one built from the catalog default at startup; if none exists, the prompt is refused with `INVALID_PARAMS` ("this session has no model yet"). An agent built without a provider catalog (`Agent::new`) always runs its fixed client and offers no model selector.
- A session whose reference no longer resolves is refused with `INVALID_PARAMS` ("no longer configured"). It is never silently switched to another model.

Because resolution is per turn, a provider added or deleted in the panel affects the next turn without restarting the agent. A turn in flight keeps the client it started with.

## 4. Session selection

`session/new`, `session/load`, `session/resume`, `session/set_config_option`, and `_srud/unstable/session/config_options` all project the catalog into `configOptions` (`ProviderStore::session_config_options`):

- **Model option**: `id: "model"`, `category: "model"`, `type: "select"`, `currentValue` = the session's reference or `""` when none, `options` grouped by provider (`{ group, name, options: [{ value, name }] }`). Providers with no models are omitted. If nothing is configured, no options are returned. If the session's current reference no longer resolves, it is appended in an `"unavailable"` group so the client can show the real state.
- **Thinking option**: `id: "reasoning"`, `category: "thought_level"`, `type: "select"`, ungrouped options, present only when the session's model resolves and declares thinking. Options are the levels that model declares; `currentValue` is the projected level.
- **Approval option**: not catalog-derived; the session's own boolean choice from `SessionManager::approval` is appended as `id: "approval"`, `category: "_approval"`. An empty catalog therefore still leaves the approval switch.

`session/set_config_option`:

- `configId: "model"` requires a string `value`. The reference is resolved before anything is recorded; an unknown reference is refused. The session's `Model` record is written, then the stored thinking level is re-projected onto the new model (`reproject_thinking`).
- `configId: "reasoning"` requires a valid level and an existing model; a level the model does not declare is refused. The session's `Thinking` record is written.
- `configId: "approval"` requires a boolean `value` (ACP flattens it as `type: "boolean"`, `value`). The session's `Approval` record is written; this works without a provider catalog.
- Unknown `configId` → `INVALID_PARAMS`. Missing model on a reasoning change → `INVALID_PARAMS`. `model`/`reasoning` without a provider catalog → `METHOD_NOT_FOUND`.
- The response carries the full `configOptions` list, and the same list is broadcast as a `config_option_update` `session/update`.

Setting a model in a session never touches `providers.json`'s `default`. Changing the default is `_srud/unstable/provider/set_default` only.

## 5. Thinking projection

Thinking levels are stored in the session log model-agnostically (the level name, not the provider string). Projection rules (`Model::thinking_level`):

- no declared thinking → no thinking option and no thinking request;
- a requested level the model declares → used as is;
- a requested level the model does not declare → the nearest weaker declared level;
- nothing weaker declared (for example `off` on a model that cannot disable thinking) → the weakest declared level, never the strongest;
- no valid requested level → the model's declared `default`.

On a model switch, a model that declares thinking records the projected level if it differs from the stored one. A model that declares no thinking leaves the stored level untouched, so switching back restores the user's previous choice. When the client is built, `Model::thinking_request` maps the projected level to the provider's configured string and marks `off` as disabled. The chat-completions adapter sends the thinking selection; the responses adapter does not.

## 6. Environment fallback

`ClientConfig` in `crates/client/src/openai/mod.rs` can also be built from `SRUD_API_KEY`, `SRUD_BASE_URL`, and `SRUD_MODEL` (default `gpt-5`). This path is used by tests and direct client construction; the desktop application configures models through `providers.json`.

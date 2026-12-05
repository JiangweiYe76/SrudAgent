//! Wire method names, as string constants.
//!
//! The upstream crate exposes standard names through the
//! `*_METHOD_NAMES` structs (re-exported in [`crate::acp`]); this module adds
//! SrudAgent's own `_srud/unstable/*` names alongside them in one flat table,
//! so dispatch code can match on `&'static str` without importing the structs.

/// Client -> agent: capability negotiation. Always the first request.
pub const INITIALIZE: &str = "initialize";
/// Client -> agent: create a session.
pub const SESSION_NEW: &str = "session/new";
/// Client -> agent: send user input; the response marks the end of a turn.
pub const SESSION_PROMPT: &str = "session/prompt";
/// Client -> agent: replay a session's history as `session/update` notifications.
pub const SESSION_LOAD: &str = "session/load";
/// Client -> agent: resume a session without replaying history.
pub const SESSION_RESUME: &str = "session/resume";
/// Client -> agent: list known sessions.
pub const SESSION_LIST: &str = "session/list";
/// Client -> agent: cancel in-flight work and release the session's resources.
pub const SESSION_CLOSE: &str = "session/close";
/// Client -> agent: delete a session.
pub const SESSION_DELETE: &str = "session/delete";
/// Client -> agent: switch the session mode (deprecated in favour of config options).
pub const SESSION_SET_MODE: &str = "session/set_mode";
/// Client -> agent: change a session config option.
pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
/// Client -> agent (notification): cancel the active turn; the prompt response
/// then carries `stopReason: "cancelled"`.
pub const SESSION_CANCEL: &str = "session/cancel";

/// Agent -> client: the single progress channel.
pub const SESSION_UPDATE: &str = "session/update";
/// Agent -> client: ask the user to approve an action (approval flow).
pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";

// SrudAgent extensions (`_srud/unstable/*`). Not advertised in `initialize`'s
// `agentCapabilities._meta`; unknown extension *methods* answer with `-32601`,
// unknown extension *notifications* are ignored.

/// Client -> agent: fork a session at the current history point.
pub const SRUD_SESSION_FORK: &str = "_srud/unstable/session/fork";
/// Client -> agent: inject input into an in-flight turn.
pub const SRUD_SESSION_STEER: &str = "_srud/unstable/session/steer";
/// Client -> agent: discard the last turn's answer and ask again.
///
/// ACP's `session/prompt` always opens a turn with new input, so asking the same
/// question again without the first answer in the way has no wire form of its
/// own. This is that method: it answers when the second turn ends, the way
/// `session/prompt` does.
pub const SRUD_SESSION_REGENERATE: &str = "_srud/unstable/session/regenerate";
/// Client -> agent: read raw rollout entries for a session.
pub const SRUD_SESSION_ROLLOUT_READ: &str = "_srud/unstable/session/rollout/read";
/// Client -> agent: set a session's display title.
///
/// ACP lets the *agent* name a session (`SessionInfoUpdate`) but defines no
/// client-to-agent method for the user to rename one, so this fills that gap.
pub const SRUD_SESSION_SET_TITLE: &str = "_srud/unstable/session/set_title";
/// Client -> agent: read the config selectors a session is offered.
///
/// ACP sends them when a session is created, opened, or changed, but defines no
/// method to ask again. A client that changed the provider catalog uses this to
/// refresh the session on screen without replaying it.
pub const SRUD_SESSION_CONFIG_OPTIONS: &str = "_srud/unstable/session/config_options";

/// Client -> agent: ask a background job to stop.
///
/// Only the cancellation is requested; the terminal state arrives on
/// [`SRUD_JOB_UPDATED`](crate::srud::JOB_UPDATED) once the producer exits.
pub const SRUD_JOB_KILL: &str = "_srud/unstable/job/kill";

/// Client -> agent: replace the session's history with a summary of it.
///
/// ACP defines no stable compaction method, so this is SrudAgent's own. It
/// answers with the summary that now stands in for the history.
pub const SRUD_SESSION_COMPACT: &str = "_srud/unstable/session/compact";

/// Agent -> client: one chunk of a compaction summary as it is written.
///
/// Sent while the summary request runs, before
/// [`SRUD_SESSION_COMPACTED`](SRUD_SESSION_COMPACTED) carries the whole text.
pub const SRUD_SESSION_COMPACTION_DELTA: &str = "_srud/unstable/session/compaction_delta";

/// Agent -> client: the session's history was replaced by a summary.
///
/// Sent after the log has the compaction record, so a client that sees it is
/// looking at something the session will be rebuilt from.
pub const SRUD_SESSION_COMPACTED: &str = "_srud/unstable/session/compacted";
/// Agent -> client: how far a session's MCP servers have got.
///
/// A session answers before its servers do, so this is how a client learns
/// when their tools arrive or that one could not be reached.
pub const SRUD_SESSION_MCP_STATUS: &str = "_srud/unstable/session/mcp_status";

/// Client -> agent: list the skills visible from a working directory.
///
/// The catalog sent to the model carries only names and descriptions; this
/// method exposes the same skills to a client that wants to show them without
/// loading any body.
pub const SRUD_SKILLS_LIST: &str = "_srud/unstable/skills/list";

/// Client -> agent: read one skill's metadata and instructions.
///
/// Separate from the list because the body and the bundled files can be large;
/// a client asks for them only for the skill a user opened.
pub const SRUD_SKILLS_READ: &str = "_srud/unstable/skills/read";

// Provider administration. These are the only methods that ever carry a
// credential, and none of them is a `configOptions` concern: what a *session*
// may choose between travels in `configOptions`, while which endpoints exist and
// what they are authenticated with is a property of the machine the agent runs
// on.

/// Client -> agent: list the configured providers, with keys masked.
pub const SRUD_PROVIDER_LIST: &str = "_srud/unstable/provider/list";
/// Client -> agent: add a provider, or replace the one with the same id.
pub const SRUD_PROVIDER_SET: &str = "_srud/unstable/provider/set";
/// Client -> agent: remove a provider.
pub const SRUD_PROVIDER_DELETE: &str = "_srud/unstable/provider/delete";
/// Client -> agent: choose the model new sessions start from.
pub const SRUD_PROVIDER_SET_DEFAULT: &str = "_srud/unstable/provider/set_default";

// MCP server administration. ACP carries the servers a *session* runs with in
// `session/new` and `session/load`; these methods are where they are kept
// between sessions.

/// Client -> agent: list the configured MCP servers.
pub const SRUD_MCP_LIST: &str = "_srud/unstable/mcp/list";
/// Client -> agent: add an MCP server, or replace the one with the same name.
pub const SRUD_MCP_SET: &str = "_srud/unstable/mcp/set";
/// Client -> agent: remove an MCP server.
pub const SRUD_MCP_DELETE: &str = "_srud/unstable/mcp/delete";
/// Client -> agent: add or replace several MCP servers at once.
pub const SRUD_MCP_IMPORT: &str = "_srud/unstable/mcp/import";
/// Client -> agent: what one configured server declares.
pub const SRUD_MCP_TOOLS: &str = "_srud/unstable/mcp/tools";

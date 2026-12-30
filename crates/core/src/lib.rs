//! Core runtime for SrudAgent.
//!
//! Transport-agnostic: it consumes [`Op`] values and emits [`Event`] values,
//! with no knowledge of any wire protocol. Mapping [`Event`] onto a specific
//! protocol belongs to the layer above.
//!
//! # Layout
//!
//! - [`types`] — the vocabulary: [`Op`], [`Event`], [`ResponseItem`].
//! - [`agent`] — the static description of an agent.
//! - [`session`] — session state and the active turn control block.
//! - [`context`] — the env-context block recorded ahead of each turn.
//! - [`jobs`] — background work that outlives the tool call that started it.
//! - [`tools`] — the [`Tool`](tools::Tool) trait and the registry.
//! - [`client`] — the model seam: [`ModelClient`](client::ModelClient).
//! - [`prompt`] — building a model request from session history.
//! - [`session_event`] — the durable record: what a session's log holds.
//! - [`session_store`] — writing and reading that log.
//! - [`session_log`] — the seam between the turn loop and a log.
//! - [`compact`] — replacing a session's history with a summary of it.
//! - [`turn`] — the turn loop that ties everything together.

pub mod agent;
pub mod client;
pub mod compact;
pub mod context;
pub mod jobs;
pub mod permission;
pub mod prompt;
pub mod session;
pub mod session_event;
pub mod session_log;
pub mod session_store;
pub mod skills;
pub mod thinking;
pub mod tools;
pub mod turn;
pub mod types;

pub use srud_sandbox as sandbox;
pub use srud_sandbox::{BoundedPolicy, SandboxLevel, SandboxPolicy, SandboxUnavailable};

pub use agent::AgentProfile;
pub use jobs::{
    InvalidJobId, JobBoard, JobEnd, JobEvent, JobHandle, JobId, JobKind, JobOutput, JobStatus,
    JobSummary, OutputRead,
};
pub use session::{ActiveTurnGuard, OpenedTurn, Session, SessionState};
pub use session_event::{MessageId, SessionEvent};
pub use session_log::{RecordError, SessionLog, Volatile};
pub use session_store::{
    read as read_session_log, ReadLog, SessionLogWriter, SessionWriter, SkipReason,
};
pub use tools::{
    Diagnostic, DuplicateTool, RegisteredTool, Risk, Selection, Tool, ToolContext, ToolDefinition,
    ToolDescriptor, ToolError, ToolId, ToolOutcome, ToolPolicy, ToolRegistry, ToolSource,
};
pub use turn::{
    open_turn, run_turn, run_turn_after, run_turn_with, OpenOptions, StartedTurn, TurnError,
    TurnOptions, TurnResult, DEFAULT_MAX_PARALLEL_TOOL_CALLS, MAX_PARALLEL_TOOL_CALLS,
};
pub use types::{
    Event, EventSink, Op, ResponseItem, Role, SessionId, TurnEndReason, TurnId, TurnInput,
};

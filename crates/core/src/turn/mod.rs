//! The turn loop.
//!
//! [`run_turn`] is the only writer of session history and the only emitter of
//! [`crate::types::Event`]s. Every exit path funnels through a single
//! [`crate::types::Event::TurnComplete`], so a turn always ends exactly once, and
//! no other code competes to emit.
//!
//! # Recording
//!
//! Every recorded thing goes through [`Journal::record`], which is what makes the
//! ordering rule structural rather than remembered: the record is written and
//! flushed, then history is updated, then the event goes out. A call site cannot
//! emit first because it has no way to — the emit happens inside the one function
//! that has already written.
//!
//! The rule matters because the other order loses data silently. Emitting first
//! and crashing before the write leaves a consumer showing something the log does
//! not have, and rebuilding from the log drops it.
//!
//! A turn that cannot record does not announce anything it has not recorded: it
//! ends with [`TurnEndReason::Error`] instead, which costs the user the messages
//! of one turn rather than the guarantee that what they saw can be recovered.

use crate::session_log::RecordError;
use crate::types::{TurnEndReason, TurnId};

mod drive;
mod instructions;
mod journal;
mod lifecycle;
mod step;

pub use journal::Journal;
pub use lifecycle::{
    open_turn, run_turn, run_turn_after, run_turn_with, OpenOptions, StartedTurn, TurnOptions,
};

/// How many read-only tool calls one step runs at the same time by default.
pub const DEFAULT_MAX_PARALLEL_TOOL_CALLS: usize = 10;

/// The most read-only tool calls one step runs at the same time.
///
/// What the settings panel offers as its top value; a larger limit is treated
/// as this one.
pub const MAX_PARALLEL_TOOL_CALLS: usize = 64;

/// What a finished turn produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    /// Which turn this was.
    pub turn_id: TurnId,
    /// Why it stopped.
    pub reason: TurnEndReason,
    /// The failure as the model client reported it, when the turn failed because
    /// of one.
    ///
    /// Empty for a completed turn, an interrupted one, and a failed one nothing
    /// described.
    pub error: Option<String>,
}

/// Why a step stopped, and what the model client said when it said anything.
///
/// Carried out of [`step::run_step`] rather than collapsed into a
/// [`TurnEndReason`] because the reason alone cannot tell a rejected request from
/// a broken transport, and the words that can are the only place the cause
/// survives.
struct TurnFailure {
    reason: TurnEndReason,
    detail: Option<String>,
}

impl TurnFailure {
    /// A failure nothing reported: a log that refused a record, or a step cut
    /// short before it could say anything.
    fn silent(reason: TurnEndReason) -> Self {
        Self {
            reason,
            detail: None,
        }
    }

    /// A failure something named, keeping its words.
    ///
    /// Both a client's refusal and a log's refusal are read the same way: the
    /// reason is an error, and the sentence is what the failing side said.
    fn reported(error: &impl std::fmt::Display) -> Self {
        Self {
            reason: TurnEndReason::Error,
            detail: Some(one_line(&error.to_string())),
        }
    }
}

/// How much of a client's message is kept.
///
/// A rejected request comes back with the provider's body — a JSON object, or an
/// HTML page from whatever sits in front of it. One line is enough to recognise
/// the cause, and neither a log nor a client showing it inline has room for the
/// rest.
const FAILURE_DETAIL_LIMIT: usize = 600;

/// Collapses a client's message to one line, cut at
/// [`FAILURE_DETAIL_LIMIT`] bytes and closed with an ellipsis.
fn one_line(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.len() <= FAILURE_DETAIL_LIMIT {
        return collapsed;
    }
    let mut end = FAILURE_DETAIL_LIMIT;
    while !collapsed.is_char_boundary(end) {
        end -= 1;
    }
    collapsed.truncate(end);
    collapsed.push('…');
    collapsed
}

/// A turn could not be started, or could not be recorded.
#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    /// The session already has an active turn.
    #[error("session already has an active turn")]
    Busy,

    /// The session's log refused a record the turn needed.
    ///
    /// The turn stops rather than continuing unrecorded. Carrying on would let the
    /// model read history the log does not have, which is the one state that
    /// cannot be recovered from: there is no way to tell, later, which of the two
    /// is the truth.
    #[error("the session's log refused a record: {0}")]
    Unrecordable(#[source] RecordError),
}

//! Conversion between the core runtime's [`Event`]s and ACP wire types.
//!
//! Two directions live here:
//!
//! - **Outbound** ([`to_session_update`], [`to_notification`]): every core
//!   `Event` becomes a standard `SessionUpdate` variant, with the turn id
//!   attached under `_meta.srud` so SrudAgent's own frontend can target
//!   interrupts and index by turn. `TurnStarted` and `TurnComplete` are not
//!   updates — the former has no wire analogue, the latter closes the
//!   `session/prompt` response instead of streaming.
//! - **Inbound** ([`prompt_parts`]): an ACP prompt is a
//!   `ContentBlock` array, split into the text and images a turn can carry.

mod prompt;
mod replay;
mod tool;

#[cfg(test)]
mod tests;

pub use prompt::{prompt_outcome, prompt_parts};
pub(crate) use replay::end_reason_wire;
pub use replay::{replay_notification, step_timings};
pub(crate) use tool::permission_tool_call;
pub use tool::ToolDiffIndex;

use srud_core::client::TokenUsage;
use srud_core::session_event::{MessageId, StepTiming};
use srud_core::types::Event;
use srud_protocol::acp::{
    ContentBlock, ContentChunk, Meta, Notification, SessionId, SessionInfoUpdate,
    SessionNotification, SessionUpdate, TextContent, UsageUpdate, CLIENT_METHOD_NAMES,
};
use srud_protocol::srud::meta::{SrudMeta, SrudTiming, SrudUsage};

use tool::{tool_call_input, tool_call_named, tool_diffs};

/// Which core events have no `session/update` representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// The turn began; there is nothing to render yet.
    TurnStarted,
    /// A step boundary: ACP has no step update, so the index rides on the
    /// `_meta.srud.stepIndex` of the events inside the step instead.
    Step,
    /// The turn ended; the outcome flows through the prompt response.
    TurnComplete,
    /// The turn's answer was taken back; it is carried by `turnDiscarded` on the
    /// outer `_meta`, so the update itself has nothing to say.
    TurnDiscarded,
    /// The provider reported usage, but the session's model has no configured
    /// context window, so there is no `size` for a `usage` update to report
    /// against. The breakdown has nowhere else to ride.
    NoContextWindow,
}

/// Converts one core `Event` into its ACP `SessionUpdate`.
///
/// The turn id is not attached here — [`to_notification`] carries it on the
/// outer `SessionNotification`, since not every update variant has a `meta`
/// field of its own.
///
/// `context_size` is the configured window of the session's model: a usage
/// report without one to compare against has no wire representation. `diffs`
/// remembers tool-call diffs between a call's arguments and its result; one
/// index spans one turn live, one replay pass on replay.
#[must_use]
pub fn to_session_update(
    event: Event,
    context_size: Option<u64>,
    diffs: &mut ToolDiffIndex,
) -> Option<Result<SessionUpdate, Skipped>> {
    let update = match event {
        Event::TurnStarted { .. } => return Some(Err(Skipped::TurnStarted)),
        Event::StepStarted { .. } | Event::StepEnded { .. } => return Some(Err(Skipped::Step)),
        Event::UserMessage { content } => SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(content)),
        )),
        // A block the runtime wrote travels as a user message because that is
        // what it is in history; a client tells it apart by the tag it opens
        // with, which is the same text the model reads.
        Event::ContextBlock { content } => SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(content)),
        )),
        // The message id rides on the chunk: it is what tells a consumer where
        // one message ends and the next begins, which the text of a fragment
        // cannot say. Omitted rather than null when absent, because absent is the
        // claim "this is not part of a message".
        Event::AgentMessageDelta { message_id, delta } => {
            SessionUpdate::AgentMessageChunk(chunk(delta, message_id))
        }
        Event::AgentThoughtDelta { message_id, delta } => {
            SessionUpdate::AgentThoughtChunk(chunk(delta, message_id))
        }
        Event::ToolCallNamed { call_id, name } => tool_call_named(call_id, name),
        Event::ToolCallBegin {
            call_id,
            name,
            arguments,
        } => {
            diffs.store(&call_id, tool_diffs(&name, &arguments));
            tool_call_input(call_id, name, arguments)
        }
        Event::ToolCallEnd {
            call_id, result, ..
        } => {
            let content = diffs.take(&call_id);
            tool::tool_result(
                call_id,
                result.output,
                &result.images,
                result.is_error,
                content,
            )
        }
        Event::UsageRecorded { usage, .. } => {
            let Some(size) = context_size else {
                return Some(Err(Skipped::NoContextWindow));
            };
            // What the last request put into the context, plus what it produced
            // back: the next request will carry both, so this is the occupancy
            // after the step that reported it.
            SessionUpdate::UsageUpdate(UsageUpdate::new(
                usage.input_tokens + usage.output_tokens,
                size,
            ))
        }
        Event::TurnComplete { .. } => return Some(Err(Skipped::TurnComplete)),
        // The notification path handles this before reaching here, because the
        // turn it names is not the one the sink is streaming.
        Event::TurnDiscarded { .. } => return Some(Err(Skipped::TurnDiscarded)),
    };
    Some(Ok(update))
}

/// A text chunk tagged with the message it belongs to.
///
/// The id is converted at the boundary rather than carried as core's own type:
/// core's `MessageId` is a log concept that happens to share the protocol's
/// spelling, and the two are free to diverge — the log's format is frozen, the
/// protocol's is not.
fn chunk(delta: String, message_id: Option<MessageId>) -> ContentChunk {
    with_message_id(ContentBlock::Text(TextContent::new(delta)), message_id)
}

fn with_message_id(content: ContentBlock, message_id: Option<MessageId>) -> ContentChunk {
    let chunk = ContentChunk::new(content);
    match message_id {
        Some(id) => chunk.message_id(srud_protocol::acp::MessageId::from(id.to_string())),
        None => chunk,
    }
}

/// Builds the `session/update` notification for a core event.
///
/// Returns `None` for events that have no wire representation (see
/// [`Skipped`]). `context_size` is the configured window of the session's
/// model, required for a usage report to be representable at all. `diffs`
/// carries tool-call diffs from an arguments message to the result message.
#[must_use]
pub fn to_notification(
    session_id: &SessionId,
    turn_id: &str,
    step: Option<u32>,
    event: Event,
    context_size: Option<u64>,
    diffs: &mut ToolDiffIndex,
) -> Option<Notification<SessionNotification>> {
    // The breakdown is read before the event is consumed by the mapping.
    let usage = match &event {
        Event::UsageRecorded { usage, .. } => Some(srud_usage(usage)),
        _ => None,
    };
    let timing = match &event {
        Event::UsageRecorded { timing, .. } => timing.as_ref().map(srud_timing),
        _ => None,
    };
    // A discard names the turn it takes back, which is not the turn the sink is
    // streaming: it is emitted before the replacement starts and belongs to the
    // answer that is leaving. Read from the event rather than from `turn_id`,
    // which names whoever is speaking now.
    if let Event::TurnDiscarded { turn_id: discarded } = &event {
        return Some(discard_notification(session_id, &discarded.to_string()));
    }
    let update = match to_session_update(event, context_size, diffs)? {
        Ok(update) => update,
        Err(Skipped::TurnDiscarded) => return Some(discard_notification(session_id, turn_id)),
        Err(_) => return None,
    };
    let (update, outer_meta) = attach_turn_meta(update, turn_id, usage, timing, step);
    let notification = SessionNotification::new(session_id.clone(), update).meta(outer_meta);
    Some(Notification {
        method: CLIENT_METHOD_NAMES.session_update.into(),
        params: Some(notification),
    })
}

/// The update that tells a client a turn's answer was taken back.
///
/// A `session_info_update` with no fields set: ACP offers no update for "forget
/// this", and the empty variant costs a client that does not know the marker
/// nothing — it has nothing to render and changes nothing. The turn to drop is
/// named in `_meta.srud.turnDiscarded`, which is also where the turn id of a
/// streaming update rides, so every other consumer of that field already parses
/// it.
fn discard_notification(
    session_id: &SessionId,
    turn_id: &str,
) -> Notification<SessionNotification> {
    let srud = SrudMeta {
        turn_discarded: Some(turn_id.to_string()),
        ..Default::default()
    };
    let meta = srud
        .to_meta()
        .expect("a payload naming a discarded turn is never empty");
    let update = SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new());
    let notification = SessionNotification::new(session_id.clone(), update).meta(Some(meta));
    Notification {
        method: CLIENT_METHOD_NAMES.session_update.into(),
        params: Some(notification),
    }
}

/// Attaches `_meta.srud` to an update.
///
/// The turn id goes on the **outer** `SessionNotification` rather than the inner
/// update variant, because several `SessionUpdate` variants do not carry a `meta`
/// field of their own, and a single placement keeps the reader uniform. The usage
/// breakdown rides with it, on the same placement, for the same reason.
fn attach_turn_meta(
    update: SessionUpdate,
    turn_id: &str,
    usage: Option<SrudUsage>,
    timing: Option<SrudTiming>,
    step: Option<u32>,
) -> (SessionUpdate, Meta) {
    let srud = SrudMeta {
        turn_id: Some(turn_id.to_string()),
        step_index: step,
        usage,
        timing,
        ..Default::default()
    };
    let meta = srud
        .to_meta()
        .expect("a payload with turnId is never empty");
    (update, meta)
}

/// Maps a core usage report onto its `_meta.srud.usage` breakdown.
fn srud_usage(usage: &TokenUsage) -> SrudUsage {
    SrudUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_input_tokens: usage.cache_write_input_tokens,
        reasoning_output_tokens: usage.reasoning_output_tokens,
    }
}

/// Maps a step's token timings onto their `_meta.srud.timing` form.
fn srud_timing(timing: &StepTiming) -> SrudTiming {
    SrudTiming {
        first_token_ms: timing.first_token_ms,
        decode_ms: timing.decode_ms,
    }
}

//! Building the notifications that replay a recorded conversation.

use std::collections::HashMap;

use srud_core::session_event::{SessionEvent, StepTiming};
use srud_core::types::{ResponseItem, Role, TurnEndReason, TurnId};
use srud_protocol::acp::{
    ContentBlock, ImageContent, Notification, SessionId, SessionNotification, SessionUpdate,
    UsageUpdate, CLIENT_METHOD_NAMES,
};

use super::tool::{raw_arguments, tool_call, tool_diffs, tool_result, ToolDiffIndex};
use super::{attach_turn_meta, chunk, srud_timing, srud_usage, with_message_id};

/// The timings a recorded conversation holds, keyed by turn and step.
pub type StepTimings = HashMap<(TurnId, u32), StepTiming>;

/// The timings a recorded conversation holds, keyed by the step each closes.
///
/// Read ahead of the replay because a step's timing is recorded on its end
/// record, while the usage update a client reads it with comes from the usage
/// record before it.
#[must_use]
pub fn step_timings(conversation: &[SessionEvent]) -> StepTimings {
    conversation
        .iter()
        .filter_map(|event| match event {
            SessionEvent::StepEnded {
                turn_id,
                step,
                timing,
            } => timing.map(|timing| ((*turn_id, *step), timing)),
            _ => None,
        })
        .collect()
}

/// The wire spelling of a turn-end reason.
///
/// The names a client already knows a turn end by: the variant names, not ACP's
/// stop reasons. The turns a `session/load` reports have no `StopReason` behind
/// them.
pub(crate) fn end_reason_wire(reason: TurnEndReason) -> &'static str {
    match reason {
        TurnEndReason::Completed => "completed",
        TurnEndReason::Interrupted => "interrupted",
        TurnEndReason::Blocked => "blocked",
        TurnEndReason::Error => "error",
    }
}

/// Builds the notification that replays one recorded item.
///
/// This is how `session/load` hands a client a conversation it was not there for.
/// The mapping is deliberately the same as the live one: a replayed call and a
/// live call go out as the same update through the same builders, so a client
/// cannot end up handling two shapes for one thing. How each turn ended is not part
/// of this stream; it rides on the `session/load` response.
///
/// Returns `None` for a record a client is not shown. Reasoning is shown — a
/// client renders thinking, and the model is the one that never sees it again —
/// and so is a context block, which a client folds into its own card rather than
/// a message bubble. `diffs` carries tool-call diffs from a call's recorded
/// arguments to its recorded result.
#[must_use]
pub fn replay_notification(
    session_id: &SessionId,
    event: &SessionEvent,
    context_size: Option<u64>,
    diffs: &mut ToolDiffIndex,
    timings: &StepTimings,
) -> Option<Notification<SessionNotification>> {
    // A recorded usage report goes out exactly as the live one did, so a client
    // sees one shape for it. Without a configured window it stays unshown, as
    // live it would have been.
    if let SessionEvent::UsageRecorded {
        turn_id,
        step,
        usage,
    } = event
    {
        let size = context_size?;
        let timing = step
            .and_then(|step| timings.get(&(*turn_id, step)).copied())
            .map(|timing| srud_timing(&timing));
        let update = SessionUpdate::UsageUpdate(UsageUpdate::new(
            usage.input_tokens + usage.output_tokens,
            size,
        ));
        let (update, outer_meta) = attach_turn_meta(
            update,
            &turn_id.to_string(),
            Some(srud_usage(usage)),
            timing,
            *step,
        );
        let notification = SessionNotification::new(session_id.clone(), update).meta(outer_meta);
        return Some(Notification {
            method: CLIENT_METHOD_NAMES.session_update.into(),
            params: Some(notification),
        });
    }

    let SessionEvent::Item {
        turn_id,
        step,
        message_id,
        item,
    } = event
    else {
        return None;
    };

    let update = match item {
        ResponseItem::Message { role, content } => match role {
            Role::User => {
                SessionUpdate::UserMessageChunk(chunk(content.clone(), message_id.clone()))
            }
            Role::Assistant => {
                SessionUpdate::AgentMessageChunk(chunk(content.clone(), message_id.clone()))
            }
            // Tool output travels as a `FunctionCallOutput`, which carries the
            // call id a `Message` would need to be attributed to one.
            Role::Tool => return None,
        },
        ResponseItem::Image { mime, data, .. } if !data.is_empty() => {
            SessionUpdate::UserMessageChunk(with_message_id(
                ContentBlock::Image(ImageContent::new(data.clone(), mime.clone())),
                message_id.clone(),
            ))
        }
        // An image whose attachment could not be read has no pixels to show.
        ResponseItem::Image { .. } => return None,
        ResponseItem::Reasoning { content } => {
            SessionUpdate::AgentThoughtChunk(chunk(content.clone(), message_id.clone()))
        }
        ResponseItem::FunctionCall {
            call_id,
            name,
            arguments,
        } => {
            let arguments = raw_arguments(arguments);
            diffs.store(call_id, tool_diffs(name, &arguments));
            tool_call(call_id.clone(), name.clone(), arguments)
        }
        ResponseItem::FunctionCallOutput {
            call_id,
            output,
            is_error,
            images,
        } => tool_result(
            call_id.clone(),
            output.clone(),
            images,
            *is_error,
            diffs.take(call_id),
        ),
    };

    let (update, outer_meta) = attach_turn_meta(update, &turn_id.to_string(), None, None, *step);
    let notification = SessionNotification::new(session_id.clone(), update).meta(outer_meta);
    Some(Notification {
        method: CLIENT_METHOD_NAMES.session_update.into(),
        params: Some(notification),
    })
}

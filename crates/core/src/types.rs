//! The core vocabulary: inputs, outputs, and the recorded history.
//!
//! - [`Op`] — what callers ask the runtime to do.
//! - [`Event`] — what the runtime reports as it works.
//! - [`ResponseItem`] — what the model saw.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identifies a session. Stable across process restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

/// Identifies one turn within a session.
///
/// A turn is one user input and everything the agent does in response. It is
/// not a wire concept: it exists so that interrupts, audit records, and history
/// indexes have something stable to point at.
///
/// The value is a running number the session assigns, one higher for each turn.
/// It is unique only within that session, and numbering resumes from the last
/// turn its log holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnId(pub u32);

impl SessionId {
    /// Creates a fresh, random session id.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Display for TurnId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A request to the runtime.
#[derive(Debug, Clone)]
pub enum Op {
    /// Process a user input as one turn.
    TurnInput(TurnInput),
    /// Cancel the active turn, if any.
    Interrupt,
    /// Compress history to reclaim context budget.
    Compact,
    /// Stop accepting work and wind down.
    Shutdown,
}

/// An image attached to a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// MIME type of the encoded bytes, such as `image/png`.
    pub mime: String,
    /// Base64-encoded bytes, without the `data:` URL prefix.
    ///
    /// Empty when the bytes live in an attachment file named by [`Self::file`],
    /// which is how a recorded image is kept small on disk.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data: String,
    /// The attachment file the bytes live in, relative to the session's
    /// attachment directory.
    ///
    /// Set only by the log writer; a session loaded back into memory has the
    /// bytes in [`Self::data`] as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl ImagePart {
    /// Builds an image whose bytes are in memory.
    #[must_use]
    pub fn inline(mime: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            mime: mime.into(),
            data: data.into(),
            file: None,
        }
    }

    /// Builds an image whose bytes live in an attachment file.
    #[must_use]
    pub fn attachment(mime: impl Into<String>, file: impl Into<String>) -> Self {
        Self {
            mime: mime.into(),
            data: String::new(),
            file: Some(file.into()),
        }
    }

    /// Whether the bytes are present.
    #[must_use]
    pub fn is_resolved(&self) -> bool {
        !self.data.is_empty()
    }
}

/// A single unit of user input.
#[derive(Debug, Clone, Default)]
pub struct TurnInput {
    /// The user's text.
    pub text: String,
    /// Images sent alongside the text, in the order the user attached them.
    pub images: Vec<ImagePart>,
}

/// Why a turn stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    /// The model produced a final answer and nothing is outstanding.
    Completed,
    /// The turn was cancelled.
    Interrupted,
    /// A required approval was denied, so work could not continue.
    Blocked,
    /// An internal failure (transport error, retry budget exhausted, ...).
    Error,
}

/// An observable step in a turn.
///
/// Emitted in order and never replayed by this layer.
#[derive(Debug, Clone)]
pub enum Event {
    /// A turn began.
    TurnStarted { turn_id: TurnId },
    /// A step began: one model request and the tool batch it issues.
    ///
    /// A turn holds one or more steps; `step` is the one-based index within it.
    StepStarted { turn_id: TurnId, step: u32 },
    /// A step ended, so every event between this and the next `StepStarted`
    /// belongs to it.
    StepEnded { turn_id: TurnId, step: u32 },
    /// The user's input, echoed back so a consumer can render it in order.
    UserMessage { content: String },
    /// A block the runtime wrote to describe the session rather than something
    /// the user said, echoed so a consumer can show it where it was recorded.
    ///
    /// The text is the block as the model reads it, tags and all: a consumer that
    /// renders it can name the block by the tag it opens with.
    ContextBlock { content: String },
    /// A chunk of assistant-visible text.
    ///
    /// Carries the id of the message the chunk belongs to, so a consumer can tell
    /// where one message ends and the next begins. Every chunk of one message
    /// repeats the same id; the text itself carries no boundary.
    AgentMessageDelta {
        /// Which message this chunk is part of.
        message_id: Option<crate::session_event::MessageId>,
        /// The text fragment.
        delta: String,
    },
    /// A chunk of reasoning text, if the model exposes it.
    ///
    /// Ided separately from the answer: reasoning arrives as its own stream and a
    /// consumer renders it apart, so one id across both would group two things it
    /// already distinguishes.
    AgentThoughtDelta {
        /// Which message this chunk is part of.
        message_id: Option<crate::session_event::MessageId>,
        /// The text fragment.
        delta: String,
    },
    /// A tool call is about to run.
    ToolCallBegin {
        call_id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// The model has named a tool call; its arguments are still arriving.
    ///
    /// Ahead of [`Event::ToolCallBegin`] so a consumer can show which tool is
    /// being called while the model is still writing the arguments, which for a
    /// tool taking a whole file is the longest part of the call. Carries no
    /// arguments, and nothing is run on it.
    ///
    /// Not written to the log: the attempt is recorded by [`Event::ToolCallBegin`],
    /// when the arguments are whole and the tool is about to run. A log cut short
    /// mid-stream has to answer "was anything attempted", and a name on its own is
    /// not an attempt — it is the model thinking about one.
    ///
    /// A name the turn never follows with a whole call is closed by
    /// [`Event::ToolCallEnd`] alone: the call is on screen, the log never took it.
    ToolCallNamed { call_id: String, name: String },
    /// A tool call is over.
    ///
    /// Whether it ran or not: a call that reached the log has an
    /// [`Event::ToolCallBegin`] before it and ends here with its result, while one
    /// that was only named ends here with the failure saying nothing came back.
    ToolCallEnd {
        call_id: String,
        name: String,
        result: crate::tools::ToolOutcome,
    },
    /// One model request's token counts, as the provider reported them.
    ///
    /// Emitted once per step that got a report, after that step's assistant
    /// message is recorded. Not conversation: a consumer renders it as
    /// diagnostics, and history rebuilds ignore it.
    UsageRecorded {
        /// The step whose request reported these counts.
        step: u32,
        usage: crate::client::TokenUsage,
        /// When the step's tokens arrived, when it produced any.
        ///
        /// Carried with the counts rather than on [`Event::StepEnded`] because
        /// the two describe the same request, and a consumer showing cost also
        /// shows how long it took to produce.
        timing: Option<crate::session_event::StepTiming>,
    },
    /// A turn's output was discarded so it can be asked again.
    ///
    /// Emitted before any event of the turn that replaces it, because a consumer
    /// must drop the discarded turn first: past that point the turn no longer
    /// exists on the wire, and anything still holding it would append the new
    /// answer underneath an answer that is gone.
    ///
    /// The turn keeps the id it was shown with, so a consumer drops what it was
    /// given rather than being told which turn to forget in terms it never saw.
    TurnDiscarded {
        /// Which turn.
        turn_id: TurnId,
    },
    /// The turn stopped. Exactly one of these closes every turn.
    TurnComplete {
        turn_id: TurnId,
        reason: TurnEndReason,
    },
}

/// A sink for [`Event`] values.
pub trait EventSink: Send + Sync {
    /// Records one event. Implementations must not block for long.
    fn emit(&self, event: Event);
}

/// An [`EventSink`] that discards everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullEventSink;

impl EventSink for NullEventSink {
    fn emit(&self, _event: Event) {}
}

/// A role in the conversation, from the model's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The end user.
    User,
    /// The model.
    Assistant,
    /// Tool output fed back to the model.
    Tool,
}

/// One entry in the recorded history.
///
/// History is the source of truth. The turn loop is the only writer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseItem {
    /// A conversational message.
    Message { role: Role, content: String },
    /// An image the user attached, recorded next to the message it belongs to.
    Image {
        mime: String,
        /// Base64-encoded bytes; empty when the bytes live in [`Self::Image::file`].
        #[serde(default, skip_serializing_if = "String::is_empty")]
        data: String,
        /// The attachment file, relative to the session's attachment directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    },
    /// The model asking for a tool to run.
    FunctionCall {
        call_id: String,
        name: String,
        /// Raw JSON, kept as a string so it round-trips losslessly.
        arguments: String,
    },
    /// The result of a tool call, fed back to the model.
    ///
    /// `is_error` is recorded but not sent: the model reads the failure from the
    /// text itself (see [`crate::tools::FAILURE_MARKER`]), while a client
    /// replaying the log needs to tell a call that failed from one that ran.
    FunctionCallOutput {
        call_id: String,
        output: String,
        /// Whether the tool ran and failed.
        is_error: bool,
        /// Images the tool returned beside its text, in result order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePart>,
    },
    /// Model reasoning, when the provider returns it separately.
    Reasoning { content: String },
}

impl ResponseItem {
    /// Builds a user message item.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::Message {
            role: Role::User,
            content: content.into(),
        }
    }

    /// Builds an assistant message item.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::Message {
            role: Role::Assistant,
            content: content.into(),
        }
    }

    /// Returns the call id if this item refers to a tool call.
    #[must_use]
    pub fn call_id(&self) -> Option<&str> {
        match self {
            Self::FunctionCall { call_id, .. } | Self::FunctionCallOutput { call_id, .. } => {
                Some(call_id)
            }
            Self::Message { .. } | Self::Image { .. } | Self::Reasoning { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_item_round_trips_through_json() {
        let items = vec![
            ResponseItem::user("hello"),
            ResponseItem::assistant("hi"),
            ResponseItem::FunctionCall {
                call_id: "call_1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"/tmp/x"}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "call_1".into(),
                output: "contents".into(),
                is_error: false,
                images: Vec::new(),
            },
            ResponseItem::Reasoning {
                content: "thinking".into(),
            },
        ];

        for item in items {
            let json = serde_json::to_string(&item).expect("serializes");
            let back: ResponseItem = serde_json::from_str(&json).expect("deserializes");
            assert_eq!(
                serde_json::to_string(&back).expect("re-serializes"),
                json,
                "item did not round-trip: {json}"
            );
        }
    }

    #[test]
    fn call_id_is_exposed_only_for_tool_items() {
        let call = ResponseItem::FunctionCall {
            call_id: "call_9".into(),
            name: "shell".into(),
            arguments: "{}".into(),
        };
        assert_eq!(call.call_id(), Some("call_9"));
        assert_eq!(ResponseItem::user("hi").call_id(), None);
    }
}

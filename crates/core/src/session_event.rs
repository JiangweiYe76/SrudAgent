//! One session event: what a session's durable log holds.
//!
//! One JSON object per line, appended. The log is the authority for a session —
//! the in-memory history and any index are projections of it, and a restart
//! rebuilds them by reading it back.
//!
//! # Why not the history items themselves
//!
//! [`ResponseItem`] is what the model sees, and it is not what the log needs to
//! hold:
//!
//! - **The log carries more than the wire does.** A turn's start and end have no
//!   `session/update` representation — the end closes the `session/prompt`
//!   response instead of streaming — but recovery needs both recorded, or a log
//!   that stops mid-turn cannot say whether it did.
//! - **History items carry no id.** Locating one item inside a session needs the
//!   turn it belongs to, and grouping the chunks of one message needs a message
//!   id. Neither exists on [`ResponseItem`].
//!
//! # Shape
//!
//! ```text
//! {"time":"2026-10-03T21:28:14.123Z","event":{"type":"session","session_id":"…","cwd":"…","version":1}}
//! {"time":"…","event":{"type":"system","content":"# Role\n\n…"}}
//! {"time":"…","event":{"type":"title","title":"Fix the timestamp"}}
//! {"time":"…","event":{"type":"model","model":"deepseek/deepseek-chat"}}
//! {"time":"…","event":{"type":"turn_started","turn_id":1}}
//! {"time":"…","event":{"type":"item","turn_id":1,"message_id":"…","item":{…}}}
//! {"time":"…","event":{"type":"turn_ended","turn_id":1,"reason":"interrupted"}}
//! {"time":"…","event":{"type":"turn_discarded","turn_id":1}}
//! ```
//!
//! # Records that take something back
//!
//! The log only grows, so a turn's output is discarded by writing a record that
//! says so rather than by cutting its lines out. A reader takes the latest record
//! of each kind — a title, a model, and the last turn that is still kept — and
//! the turns a discard names are left out of both the history and the
//! conversation. The lines stay: the log is what happened, and what happened
//! includes an answer the user asked to have again.
//!
//! `version` is on the first record rather than in the filename: a reader has to
//! open the file to learn how to read it, so that is where the answer belongs.
//!
//! # What is in an `Item`
//!
//! Anything that enters the model's history, recorded as it enters it — which
//! includes content that is not conversation. The env-context block is a
//! [`ResponseItem::Message`] the user never typed, and it is recorded as one,
//! recognised by the same [`crate::context::is_item`] sniff the runtime uses.
//! Keeping it ordinary means the log has no case for it; the cost is that a
//! reader wanting to tell context from conversation has to look at the content.
//!
//! The system instruction is also not an `Item`, and is recorded once as
//! [`SessionEvent::System`] before the first request the model reads it in. The
//! title is likewise its own record, since it changes after the session is
//! written.

use std::path::PathBuf;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use srud_sandbox::SandboxLevel;

use crate::types::{ResponseItem, TurnEndReason, TurnId};

/// Identifies one model's message within a turn.
///
/// The same value on every chunk of that message, so a consumer can tell where
/// one message ends and the next begins. A streaming client accumulates by id; a
/// reader of the log groups by it to rebuild the same message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(pub String);

impl MessageId {
    /// Mints a fresh, random id.
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}

impl Default for MessageId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// When one step's tokens arrived, measured from the moment the step began.
///
/// A record is stamped with the moment it reaches the file, and a step's message
/// is written only after its stream ends. That stamp therefore says when the
/// answer finished, not when it started. The two ends of the stream are recorded
/// here so a reader can tell a slow first token from slow generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTiming {
    /// Milliseconds from the step's start to its first token.
    ///
    /// A token is the first of the answer's text, its reasoning, or the name of a
    /// tool it calls: a model that thinks before answering starts producing at
    /// the first thought, and one that only calls a tool starts at the name.
    pub first_token_ms: u64,
    /// Milliseconds from the first token to the last one.
    ///
    /// The span the tokens actually arrived over: it excludes everything before
    /// the first token and the tool calls the step went on to run.
    pub decode_ms: u64,
}

/// The format version written into every new log.
///
/// Bumped when a change makes older logs unreadable or ambiguous. A reader that
/// finds a version it does not know must not guess: the records it cannot
/// interpret are skipped rather than assumed, so an unknown version degrades to
/// a partially-read log instead of a wrong one.
pub const FORMAT_VERSION: u32 = 1;

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    /// The session's first record. Written once, when the session is created.
    Session {
        /// The session this log belongs to.
        session_id: crate::types::SessionId,
        /// The directory the session works in.
        cwd: PathBuf,
        /// The [`FORMAT_VERSION`] this log was written at.
        version: u32,
    },

    /// The system instruction, written once above the turns.
    ///
    /// Not an [`Item`](Self::Item): in a model request this is a field beside the
    /// conversation rather than a message inside it, so recording it as one would
    /// leave a reader lifting it back out before it could rebuild a request. How
    /// it reaches the wire — a `role: system` message, or a top-level field — is
    /// the adapter's business, and the two adapters differ.
    ///
    /// Written once because it is constant, and constant because a provider
    /// caches a request by its prefix: an instruction that moved would cost the
    /// cache on every request. A reader rebuilding a request takes the last of
    /// these, which is what lets a record of a *changed* instruction — a tool
    /// removed, a skill unloaded — be added later without touching this format.
    System {
        /// The rendered instruction, as sent.
        content: String,
    },

    /// The session's display title, as last set.
    ///
    /// Written whenever the title changes — the first prompt naming the session,
    /// or a client renaming it — and a reader takes the last one. `None` is a
    /// title cleared, which is not the same as no title record at all.
    ///
    /// Its own record rather than a field on [`Session`](Self::Session): a title
    /// changes after the session exists, and an append-only log cannot go back and
    /// edit the first line.
    Title {
        /// The title, or `None` when it was cleared.
        title: Option<String>,
    },

    /// The model this session runs on, as last chosen.
    ///
    /// Written whenever the choice changes, and a reader takes the last one.
    /// `None` clears it, which is not the same as no record at all.
    ///
    /// Recorded because the answer is not derivable and not constant: the user
    /// can switch models mid-conversation, and the history it produced was
    /// produced by whichever one was selected then. Without this, resuming a
    /// session would silently run it on today's default, over a conversation
    /// another model wrote.
    ///
    /// Like [`Title`](Self::Title) this is session scope rather than turn scope:
    /// it changes between turns, and it is read before any turn runs.
    ///
    /// The value is a `providerId/modelId` reference, and it is deliberately
    /// **not** checked for resolution on the way out. A session whose provider
    /// has since been deleted still ran on what it ran on, and rewriting the
    /// record to say otherwise would be a lie about the history beside it.
    Model {
        /// The model reference, or `None` when it was cleared.
        model: Option<String>,
    },

    /// The thinking level this session sends, as last chosen.
    ///
    /// Written whenever the choice changes, and a reader takes the last one.
    /// `None` clears it, which is not the same as no record at all.
    ///
    /// Its own record rather than a field on [`Model`](Self::Model) because the
    /// level is chosen independently of the model and outlives a model switch
    /// that still offers it. The value is the model-agnostic level, not the
    /// endpoint's wire value: the latter belongs to the model that declared it,
    /// and a session that resumes under another model has to be re-projected.
    Thinking {
        /// The level, or `None` when the session holds no level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<String>,
    },

    /// The sandbox level this session runs under, as last chosen.
    ///
    /// Written whenever the choice changes, and a reader takes the last one.
    /// A session that never wrote one runs on the default level, which is why
    /// an absent record is not the same as a cleared selection.
    Sandbox {
        /// The level in effect.
        mode: SandboxLevel,
    },

    /// Whether this session asks before running a tool that is not read-only,
    /// as last chosen.
    ///
    /// Written whenever the choice changes, and a reader takes the last one.
    /// A session that never wrote one asks, which is why an absent record
    /// reads as `true` rather than as "no preference".
    Approval {
        /// Whether a gated tool call waits for the user.
        ask: bool,
    },

    /// A turn began. Has no wire counterpart.
    TurnStarted {
        /// Which turn.
        turn_id: TurnId,
    },

    /// A step began: one model request and the tool batch it issues.
    ///
    /// A turn holds one or more steps. `step` is the one-based index within the
    /// turn, so [`Item`](Self::Item) and [`UsageRecorded`](Self::UsageRecorded)
    /// records can name the step they belong to instead of relying on their
    /// position in the log.
    StepStarted {
        /// Which turn.
        turn_id: TurnId,
        /// One-based step index within the turn.
        step: u32,
    },

    /// A step ended. Every record between its start and this one belongs to it.
    StepEnded {
        /// Which turn.
        turn_id: TurnId,
        /// The step this closes.
        step: u32,
        /// When its tokens arrived, when it produced any.
        ///
        /// Absent for a step whose request failed or was interrupted before the
        /// stream produced a token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<StepTiming>,
    },

    /// One entry of the recorded history.
    ///
    /// Recorded before the event that announces it, so anything a consumer has
    /// seen is already durable.
    Item {
        /// The turn this belongs to.
        turn_id: TurnId,
        /// The step that produced it, when it belongs to one. User input and
        /// steered messages sit between steps and carry none.
        #[serde(skip_serializing_if = "Option::is_none")]
        step: Option<u32>,
        /// Which message, for the entries that are one. `None` for a tool call,
        /// which is identified by the call id in the item itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<MessageId>,
        /// The entry itself.
        item: ResponseItem,
    },

    /// A turn ended.
    ///
    /// A turn that was cut short — interrupted, or lost to a crash — is recorded
    /// here when the log is next read, so a log never stops in the middle of a
    /// turn without saying why.
    TurnEnded {
        /// Which turn.
        turn_id: TurnId,
        /// Why it stopped.
        reason: TurnEndReason,
        /// The failure as the model client reported it, when the turn failed
        /// because of one.
        ///
        /// Optional: absent on every other end, and absent on a record that never
        /// carried one. A reader shows such a turn as one that stopped without
        /// saying why, rather than inventing a cause.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// One model request's token counts, as the provider reported them.
    ///
    /// Not a history entry: it describes what a request cost, not what the
    /// conversation contains. Written after the step's assistant message, so a
    /// reader sees each request's cost where the request happened.
    UsageRecorded {
        /// Which turn.
        turn_id: TurnId,
        /// The step whose request reported these counts.
        #[serde(skip_serializing_if = "Option::is_none")]
        step: Option<u32>,
        /// The counts themselves.
        usage: crate::client::TokenUsage,
    },

    /// A turn's output was discarded, and the message it answered is kept.
    ///
    /// The turn's records stay in the log and stop counting: its items leave the
    /// history the model is sent and the conversation a client is replayed. What
    /// it was asked — the user's message and the images sent with it — stays,
    /// because the turn that replaces it answers those same words and records no
    /// input of its own.
    ///
    /// A steer recorded inside the turn is part of what the answer added, so it
    /// goes with it: the replacement starts from the message the turn opened
    /// with, not from a steer that was said in the middle of the answer.
    ///
    /// Its own record rather than a flag on [`TurnEnded`](Self::TurnEnded),
    /// because a turn ends when it stops and is discarded when the user asks
    /// again: the two happen at different times, and a turn can be discarded
    /// without ever having been closed normally.
    TurnDiscarded {
        /// Which turn.
        turn_id: TurnId,
    },

    /// The conversation was compacted into a summary.
    ///
    /// Everything recorded before this point stops being history: the model is
    /// sent the summary instead, followed by whatever the session records next.
    /// The records themselves stay in the log, which holds what happened rather
    /// than only what is still sent.
    ///
    /// Session scope rather than turn scope: compaction happens between turns,
    /// and the summary is not something either turn said.
    Compaction {
        /// The summary that stands in for the history before this record.
        summary: String,
    },
}

/// One line of the log: an event, and when it was written.
///
/// The time sits beside the event rather than inside each of its variants, so
/// every record carries one without the variants declaring it — and so
/// [`SessionEvent`] stays a value that serialises on its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Logged {
    /// When the line was written.
    ///
    /// Millisecond precision, fixed, so a log read as text is also in
    /// chronological order: a variable-width timestamp does not sort as text once
    /// one line carries a fractional second and another does not.
    #[serde(serialize_with = "write_millis")]
    pub time: DateTime<Utc>,
    /// What happened.
    pub event: SessionEvent,
}

impl Logged {
    /// Stamps an event with the moment it is written.
    ///
    /// Truncated where the clock is read rather than where the line is
    /// serialised: the log holds milliseconds, and a stand-in keeping nanoseconds
    /// would disagree with the file it stands in for.
    #[must_use]
    pub fn now(event: SessionEvent) -> Self {
        Self {
            time: DateTime::from_timestamp_millis(Utc::now().timestamp_millis())
                .expect("a millisecond timestamp is in range"),
            event,
        }
    }
}

/// Writes a timestamp as UTC with fixed millisecond precision.
fn write_millis<S>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl SessionEvent {
    /// Builds the session's first record.
    #[must_use]
    pub fn session(session_id: crate::types::SessionId, cwd: PathBuf) -> Self {
        Self::Session {
            session_id,
            cwd,
            version: FORMAT_VERSION,
        }
    }

    /// Builds the record of the system instruction.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    /// Builds a title change. `None` records a cleared title.
    #[must_use]
    pub fn title(title: Option<String>) -> Self {
        Self::Title { title }
    }

    /// Builds a model change. `None` records a cleared selection.
    #[must_use]
    pub fn model(model: Option<String>) -> Self {
        Self::Model { model }
    }

    /// Builds a thinking-level change. `None` records a cleared selection.
    #[must_use]
    pub fn thinking(level: Option<String>) -> Self {
        Self::Thinking { level }
    }

    /// Builds a sandbox-level record.
    #[must_use]
    pub fn sandbox(mode: SandboxLevel) -> Self {
        Self::Sandbox { mode }
    }

    /// Builds an approval-choice record.
    #[must_use]
    pub fn approval(ask: bool) -> Self {
        Self::Approval { ask }
    }

    /// Builds a history-entry record.
    ///
    /// The entry belongs to no step: a user message or a steer sits between
    /// steps rather than inside one.
    #[must_use]
    pub fn item(turn_id: TurnId, message_id: Option<MessageId>, item: ResponseItem) -> Self {
        Self::Item {
            turn_id,
            step: None,
            message_id,
            item,
        }
    }

    /// Builds a history-entry record that names the step that produced it.
    #[must_use]
    pub fn item_in_step(
        turn_id: TurnId,
        step: u32,
        message_id: Option<MessageId>,
        item: ResponseItem,
    ) -> Self {
        Self::Item {
            turn_id,
            step: Some(step),
            message_id,
            item,
        }
    }

    /// Builds the record that discards a turn's output.
    #[must_use]
    pub fn turn_discarded(turn_id: TurnId) -> Self {
        Self::TurnDiscarded { turn_id }
    }

    /// Builds the record that replaces the history with a summary of it.
    #[must_use]
    pub fn compaction(summary: impl Into<String>) -> Self {
        Self::Compaction {
            summary: summary.into(),
        }
    }

    /// The turn this record belongs to, if it belongs to one.
    ///
    /// The session's own record, the system instruction, the title, the model,
    /// the thinking level, the sandbox level, the approval choice, and the
    /// compaction summary do not: all eight are written at session scope,
    /// outside any turn.
    #[must_use]
    pub fn turn_id(&self) -> Option<TurnId> {
        match self {
            Self::Session { .. }
            | Self::System { .. }
            | Self::Title { .. }
            | Self::Model { .. }
            | Self::Thinking { .. }
            | Self::Sandbox { .. }
            | Self::Approval { .. }
            | Self::Compaction { .. } => None,
            Self::TurnStarted { turn_id }
            | Self::StepStarted { turn_id, .. }
            | Self::StepEnded { turn_id, .. }
            | Self::Item { turn_id, .. }
            | Self::TurnEnded { turn_id, .. }
            | Self::UsageRecorded { turn_id, .. }
            | Self::TurnDiscarded { turn_id } => Some(*turn_id),
        }
    }

    /// The history entry this record carries, if it carries one.
    #[must_use]
    pub fn history_item(&self) -> Option<&ResponseItem> {
        match self {
            Self::Item { item, .. } => Some(item),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::types::{Role, SessionId};

    /// A fixed instant, so a test asserting on a rendered time has one to assert
    /// against.
    fn when() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 3, 15, 7, 23).unwrap()
    }

    #[test]
    fn the_first_record_names_the_session_and_the_format() {
        let entry = SessionEvent::session(SessionId::new(), PathBuf::from("/w"));
        let value = serde_json::to_value(&entry).unwrap();

        assert_eq!(value["type"], "session");
        assert_eq!(value["cwd"], "/w");
        assert_eq!(value["version"], FORMAT_VERSION);
    }

    #[test]
    fn a_line_carries_the_time_beside_the_event() {
        // The shape a reader depends on: the event keeps its own tag, the time is
        // fixed-width UTC beside it, and a line read back is the line written.
        let line = Logged::now(SessionEvent::system("# Role"));
        let value = serde_json::to_value(&line).unwrap();

        assert_eq!(value["event"]["type"], "system");
        assert_eq!(value["event"]["content"], "# Role");
        let time = value["time"].as_str().unwrap();
        assert_eq!(
            time.len(),
            "2026-10-03T21:28:14.123Z".len(),
            "fixed millisecond precision, so lines sort as text: {time}"
        );
        assert!(time.ends_with('Z'), "UTC, and the offset says so: {time}");

        let back: Logged = serde_json::from_value(value).unwrap();
        assert_eq!(back, line, "a line read back is the line written");
    }

    #[test]
    fn every_record_round_trips_through_json() {
        let turn_id = TurnId(1);
        let entries = vec![
            SessionEvent::session(SessionId::new(), PathBuf::from("/w")),
            SessionEvent::system("# Role\n\nYou are Srud."),
            SessionEvent::title(Some("Fix the timestamp".into())),
            SessionEvent::model(Some("deepseek/deepseek-chat".into())),
            SessionEvent::TurnStarted { turn_id },
            SessionEvent::item(
                turn_id,
                Some(MessageId::new()),
                ResponseItem::assistant("hi"),
            ),
            // A tool call has no message id: its call id identifies it.
            SessionEvent::item(
                turn_id,
                None,
                ResponseItem::FunctionCall {
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"/etc/hosts"}"#.into(),
                },
            ),
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Interrupted,
                error: None,
            },
            SessionEvent::turn_discarded(turn_id),
        ];

        for entry in entries {
            let json = serde_json::to_string(&entry).expect("serialises");
            let back: SessionEvent = serde_json::from_str(&json).expect("deserialises");
            assert_eq!(back, entry, "did not round-trip: {json}");
        }
    }

    #[test]
    fn the_tag_is_what_names_each_record() {
        // The reader dispatches on this, so it has to be present and stable, and
        // the fields beside it are what a reader then reads.
        let turn_id = TurnId(1);
        let cases = [
            (
                SessionEvent::system("# Role\n\nYou are Srud."),
                "system",
                vec!["content"],
            ),
            (
                SessionEvent::title(Some("Fix the timestamp".into())),
                "title",
                vec!["title"],
            ),
            (
                SessionEvent::model(Some("openai/gpt-4o".into())),
                "model",
                vec!["model"],
            ),
            (
                SessionEvent::TurnStarted { turn_id },
                "turn_started",
                vec!["turn_id"],
            ),
            (
                SessionEvent::TurnEnded {
                    turn_id,
                    reason: TurnEndReason::Completed,
                    error: None,
                },
                "turn_ended",
                vec!["turn_id", "reason"],
            ),
            (
                SessionEvent::item(turn_id, None, ResponseItem::assistant("x")),
                "item",
                vec!["turn_id", "item"],
            ),
            (
                SessionEvent::turn_discarded(turn_id),
                "turn_discarded",
                vec!["turn_id"],
            ),
        ];

        for (entry, tag, fields) in cases {
            let value = serde_json::to_value(&entry).unwrap();
            assert_eq!(value["type"], tag);

            // The tag plus exactly the fields this variant carries: no more, so a
            // reader can tell the variants apart without consulting the schema,
            // and no fewer, so nothing is silently dropped on the way to disk.
            let object = value.as_object().unwrap();
            let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let mut expected = vec!["type"];
            expected.extend(fields);
            expected.sort_unstable();
            assert_eq!(keys, expected, "{value}");
        }
    }

    #[test]
    fn a_turn_end_carries_what_the_client_said_when_it_failed() {
        // The reason says a turn broke; the sentence says why. Only the second
        // one tells a rejected key from an exhausted quota.
        let entry = SessionEvent::TurnEnded {
            turn_id: TurnId(1),
            reason: TurnEndReason::Error,
            error: Some("model request rejected: 429 Too Many Requests".into()),
        };
        let json = serde_json::to_string(&entry).unwrap();

        assert!(
            json.contains("\"error\":\"model request rejected"),
            "{json}"
        );
        let back: SessionEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, entry);
    }

    #[test]
    fn a_turn_end_that_carries_no_failure_text_still_reads() {
        // The field is optional, so a line without it is a whole record rather
        // than a damaged one. Reading it as damaged would cost a session for a
        // sentence it never had.
        let line = r#"{"type":"turn_ended","turn_id":1,"reason":"error"}"#;
        let event: SessionEvent = serde_json::from_str(line).expect("a record without it reads");

        let SessionEvent::TurnEnded { reason, error, .. } = event else {
            panic!("a turn end, not {event:?}");
        };
        assert_eq!(reason, TurnEndReason::Error);
        assert_eq!(error, None, "nothing was recorded, so nothing is claimed");
    }

    #[test]
    fn a_record_without_a_message_id_omits_the_field() {
        // Written rather than null: an absent field is the statement "this is not
        // part of a message", and `null` would be a different claim.
        let entry = SessionEvent::item(TurnId(1), None, ResponseItem::assistant("x"));
        let json = serde_json::to_string(&entry).unwrap();

        assert!(!json.contains("message_id"), "{json}");
        let back: SessionEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.history_item(), Some(&ResponseItem::assistant("x")));
    }

    #[test]
    fn a_record_at_session_scope_belongs_to_no_turn() {
        // The reader reconstructs a session by walking records in order, so it
        // has to be able to tell which records open a turn. These are written at
        // session scope and must not be attributed to one.
        for outside in [
            SessionEvent::session(SessionId::new(), PathBuf::from("/w")),
            SessionEvent::system("# Role"),
            SessionEvent::title(Some("A title".into())),
            SessionEvent::title(None),
            SessionEvent::model(Some("openai/gpt-4o".into())),
            SessionEvent::model(None),
        ] {
            assert_eq!(outside.turn_id(), None, "{outside:?}");
        }

        let turn_id = TurnId(1);
        assert_eq!(
            SessionEvent::TurnStarted { turn_id }.turn_id(),
            Some(turn_id)
        );
        assert_eq!(
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            }
            .turn_id(),
            Some(turn_id)
        );
        assert_eq!(
            SessionEvent::turn_discarded(turn_id).turn_id(),
            Some(turn_id),
            "a discard belongs to the turn whose output it takes back"
        );
    }

    #[test]
    fn a_discard_names_the_turn_it_takes_back() {
        // The record carries the turn and nothing else: what the reader needs is
        // the id, and every other property of the turn is already in the log.
        let turn_id = TurnId(1);
        let value = serde_json::to_value(SessionEvent::turn_discarded(turn_id)).unwrap();

        assert_eq!(value["type"], "turn_discarded");
        assert_eq!(value["turn_id"].as_u64(), Some(1));
        let back: SessionEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, SessionEvent::turn_discarded(turn_id));
    }

    #[test]
    fn a_cleared_title_is_written_rather_than_omitted() {
        // `null` is the statement "this session has no title". Omitting the field
        // would read as "this record says nothing about the title", which under
        // latest-wins would leave the previous one standing.
        let value = serde_json::to_value(SessionEvent::title(None)).unwrap();

        assert_eq!(value["type"], "title");
        assert!(value["title"].is_null(), "{value}");
        let back: SessionEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, SessionEvent::title(None));
    }

    #[test]
    fn a_model_choice_is_recorded_with_its_reference() {
        // The model is not derivable and not constant: the history beside this
        // record was produced by whichever model was selected when it was
        // written, so a reader has to be able to tell which one that was.
        let value =
            serde_json::to_value(SessionEvent::model(Some("deepseek/deepseek-chat".into())))
                .unwrap();

        assert_eq!(value["type"], "model");
        assert_eq!(value["model"], "deepseek/deepseek-chat");
        let back: SessionEvent = serde_json::from_value(value).unwrap();
        assert_eq!(
            back,
            SessionEvent::model(Some("deepseek/deepseek-chat".into()))
        );
    }

    #[test]
    fn a_cleared_model_is_written_rather_than_omitted() {
        // The same rule the title follows: `null` is the statement "this session
        // has no model record", where omitting the field would say "this record
        // says nothing about the model" and leave the previous one standing.
        let value = serde_json::to_value(SessionEvent::model(None)).unwrap();

        assert_eq!(value["type"], "model");
        assert!(value["model"].is_null(), "{value}");
        let back: SessionEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, SessionEvent::model(None));
    }

    #[test]
    fn a_message_id_is_stable_across_serialisation() {
        // The whole point of the id: every chunk of one message repeats it, so a
        // consumer can group them. A value that changed per chunk would group
        // nothing.
        let id = MessageId::new();
        let first = SessionEvent::item(TurnId(1), Some(id.clone()), ResponseItem::assistant("a"));
        let second = SessionEvent::item(TurnId(1), Some(id.clone()), ResponseItem::assistant("b"));

        let ids: Vec<_> = [&first, &second]
            .iter()
            .map(|entry| {
                serde_json::to_value(entry).unwrap()["message_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(ids[0], ids[1], "the same message keeps one id");
    }

    #[test]
    fn the_env_context_block_survives_as_ordinary_content() {
        // It is recorded as a user message, so the log needs no case for it: it
        // round-trips as the content it is, and the reader recognises it the
        // same way the runtime does.
        let entry = SessionEvent::item(
            TurnId(1),
            None,
            ResponseItem::Message {
                role: Role::User,
                content: crate::context::render(
                    std::path::Path::new("/w"),
                    None,
                    crate::SandboxLevel::default(),
                    when().into(),
                ),
            },
        );

        let json = serde_json::to_string(&entry).unwrap();
        let back: SessionEvent = serde_json::from_str(&json).unwrap();
        let item = back.history_item().unwrap();

        assert!(
            crate::context::is_item(item),
            "recognised after a round-trip"
        );
    }
}

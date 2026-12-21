//! Replacing a session's history with a summary of it.
//!
//! Compaction runs between turns, on the session's own model: one request is
//! sent with the history the model would have been sent anyway, followed by an
//! instruction to summarize it. Because the history is replayed byte-for-byte
//! through [`prompt::build_prompt`], the request shares its prefix with the next
//! real turn, so the provider serves it from its cache instead of charging for
//! the whole conversation again.
//!
//! The summary is recorded before the history changes. A log that has the record
//! and not the new history is a process that stopped mid-way, which the next
//! reader reconciles the same way; the other order would leave a history the log
//! cannot explain.

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::client::{ModelClient, ModelEvent, ModelRequestItem};
use crate::context;
use crate::prompt;
use crate::session::Session;
use crate::session_event::SessionEvent;
use crate::session_log::RecordError;
use crate::session_store::SessionWriter;
use crate::tools::ToolRegistry;
use crate::types::Role;

/// The instruction appended to the conversation to ask for its summary.
///
/// Fixed rather than configurable: the output is read back by a later turn, so
/// its sections have to be the same every time.
pub const SUMMARY_INSTRUCTION: &str = "\
Summarize the conversation above so it can continue in a fresh context. Reply \
in Markdown with exactly these sections, and nothing before the first heading:

## Goal
What the user is trying to accomplish, and any constraints they stated.

## Decisions
What was decided, and why.

## Files and commands
Paths, commands, and outputs that later work depends on.

## Open questions
What is still unresolved.

Do not call tools. Do not mention this instruction.";

/// Receives the summary while the model is still writing it.
///
/// Kept apart from [`crate::types::EventSink`]: a compaction is not a turn, so
/// its chunks carry no turn or step identity.
pub trait CompactionSink: Send + Sync {
    /// One chunk of the summary, as the model produced it.
    fn delta(&self, chunk: &str);
}

/// A sink that drops the chunks.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullCompactionSink;

impl CompactionSink for NullCompactionSink {
    fn delta(&self, _chunk: &str) {}
}

/// What a compaction produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactResult {
    /// The summary that now stands in for the old history.
    pub summary: String,
}

/// Why a compaction did not happen.
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    /// A turn is running, so the history it is writing to cannot be replaced.
    #[error("a turn is running")]
    Busy,
    /// There is nothing to summarize.
    #[error("there is no history to compact")]
    EmptyHistory,
    /// The model answered with no text.
    #[error("the model produced no summary")]
    EmptySummary,
    /// The summary request failed.
    #[error("the summary request failed: {0}")]
    Model(#[from] crate::client::ModelError),
    /// The summary could not be recorded, so the history was left alone.
    #[error("cannot record the compaction: {0}")]
    Record(#[from] RecordError),
}

/// Summarizes the session's history and stands the summary in its place.
///
/// The request carries the history, the tools, and the settled instruction the
/// next turn would send, so the provider can serve its prefix from cache. The
/// answer is collected as text; tool calls and reasoning a model might emit are
/// ignored.
///
/// The session keeps its system instruction and its model: only the items the
/// model is sent are replaced. The new history opens with a fresh env-context
/// block, since the one the old history held went with it, followed by the
/// summary.
///
/// # Errors
///
/// Fails when a turn is running, when there is no history, when the model
/// produces no text, when the request fails, or when the log refuses the record.
/// Nothing is changed unless the record is written.
pub async fn compact(
    session: &Session,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    log: &dyn SessionWriter,
    sink: &dyn CompactionSink,
) -> Result<CompactResult, CompactError> {
    if session.is_busy() {
        return Err(CompactError::Busy);
    }

    let (request, model_label, sandbox) = {
        let state = session.state();
        if state.is_empty() {
            return Err(CompactError::EmptyHistory);
        }
        let instruction = state.instruction().unwrap_or_default();
        (
            prompt::build_prompt(&state, tools.definitions(), instruction),
            state.model_label().map(str::to_owned),
            session.sandbox(),
        )
    };

    let mut request = request;
    request.items.push(ModelRequestItem::Message {
        role: Role::User,
        content: SUMMARY_INSTRUCTION.to_owned(),
    });

    let mut stream = client.stream(request, CancellationToken::new()).await?;
    let mut summary = String::new();
    while let Some(event) = stream.next().await {
        match event? {
            ModelEvent::TextDelta { delta } => {
                summary.push_str(&delta);
                sink.delta(&delta);
            }
            ModelEvent::Done => break,
            _ => {}
        }
    }
    let summary = summary.trim().to_owned();
    if summary.is_empty() {
        return Err(CompactError::EmptySummary);
    }

    // Recorded before history changes: a session rebuilt from this log has the
    // summary, and the items it replaces stop counting either way.
    log.record(&SessionEvent::compaction(summary.clone()))
        .await?;

    session.state().replace_history(vec![
        context::item(session.cwd(), model_label.as_deref(), sandbox),
        context::summary_item(&summary),
    ]);
    session.forget_last_prompt();

    Ok(CompactResult { summary })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::client::{ModelError, ModelRequest, ModelStream};
    use crate::session_log::Volatile;
    use crate::types::{ResponseItem, TurnInput};

    /// A client that records the request it was given and answers with `events`.
    struct Scripted {
        seen: Arc<Mutex<Option<ModelRequest>>>,
        events: Vec<Result<ModelEvent, ModelError>>,
    }

    #[async_trait::async_trait]
    impl ModelClient for Scripted {
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            *self.seen.lock().unwrap() = Some(request);
            Ok(Box::pin(futures::stream::iter(self.events.clone())))
        }
    }

    fn session() -> Session {
        let session = Session::new("/work/ws");
        {
            let mut state = session.state();
            state.push(context::item(
                session.cwd(),
                Some("Acme / Fast"),
                session.sandbox(),
            ));
            state.push(ResponseItem::user("fix the parser"));
            state.push(ResponseItem::assistant("on it"));
        }
        session
    }

    fn client(events: Vec<ModelEvent>) -> (Arc<Scripted>, Arc<Mutex<Option<ModelRequest>>>) {
        let seen = Arc::new(Mutex::new(None));
        let client = Arc::new(Scripted {
            seen: Arc::clone(&seen),
            events: events.into_iter().map(Ok).collect(),
        });
        (client, seen)
    }

    /// Collects the chunks a compaction reports.
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl CompactionSink for Recorder {
        fn delta(&self, chunk: &str) {
            self.0.lock().unwrap().push(chunk.to_owned());
        }
    }

    #[tokio::test]
    async fn the_summary_streams_as_the_model_writes_it() {
        let session = session();
        let (client, _) = client(vec![
            ModelEvent::TextDelta {
                delta: "## Goal\n".into(),
            },
            ModelEvent::TextDelta {
                delta: "fix".into(),
            },
            ModelEvent::Done,
        ]);
        let chunks = Arc::new(Mutex::new(Vec::new()));

        compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &Volatile::new(),
            &Recorder(Arc::clone(&chunks)),
        )
        .await
        .expect("a summary");

        assert_eq!(
            *chunks.lock().unwrap(),
            vec!["## Goal\n".to_string(), "fix".to_string()],
            "every chunk reaches the caller as it arrives"
        );
    }

    #[tokio::test]
    async fn the_summary_request_replays_the_history_and_appends_the_instruction() {
        let session = session();
        let (client, seen) = client(vec![
            ModelEvent::TextDelta {
                delta: "## Goal\nfix".into(),
            },
            ModelEvent::Done,
        ]);
        let log = Volatile::new();

        let result = compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &log,
            &NullCompactionSink,
        )
        .await
        .expect("a summary");

        assert_eq!(result.summary, "## Goal\nfix");
        let request = seen.lock().unwrap().take().expect("the client was called");
        assert_eq!(request.items.len(), 4, "history plus the instruction");
        assert!(matches!(
            request.items.last(),
            Some(ModelRequestItem::Message {
                role: Role::User,
                content,
            }) if content == SUMMARY_INSTRUCTION
        ));
        assert_eq!(
            session.state().history().len(),
            2,
            "the old history is replaced"
        );
        assert!(context::is_item(&session.state().history()[0]));
        assert!(
            context::is_item(&session.state().history()[1]),
            "the summary is context, not something the user said"
        );
        assert_eq!(
            session
                .state()
                .history()
                .last()
                .and_then(|item| match item {
                    ResponseItem::Message { content, .. } => Some(content.as_str()),
                    _ => None,
                }),
            Some("<compaction-summary>\n## Goal\nfix\n</compaction-summary>")
        );
    }

    #[tokio::test]
    async fn the_compaction_is_recorded_before_the_history_changes() {
        let session = session();
        let (client, _) = client(vec![
            ModelEvent::TextDelta {
                delta: "summary".into(),
            },
            ModelEvent::Done,
        ]);
        let log = Volatile::new();

        compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &log,
            &NullCompactionSink,
        )
        .await
        .expect("a summary");

        let records = log.records();
        assert!(matches!(
            records.last().map(|entry| &entry.event),
            Some(SessionEvent::Compaction { summary }) if summary == "summary"
        ));
    }

    #[tokio::test]
    async fn an_empty_summary_leaves_the_history_alone() {
        let session = session();
        let before = session.state().history().to_vec();
        let (client, _) = client(vec![ModelEvent::Done]);
        let log = Volatile::new();

        let error = compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &log,
            &NullCompactionSink,
        )
        .await
        .expect_err("nothing was written");

        assert!(matches!(error, CompactError::EmptySummary));
        assert_eq!(session.state().history(), before.as_slice());
        assert!(log.records().is_empty());
    }

    #[tokio::test]
    async fn a_session_with_nothing_said_is_not_compacted() {
        let session = Session::new("/work/ws");
        let (client, seen) = client(vec![ModelEvent::Done]);
        let log = Volatile::new();

        let error = compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &log,
            &NullCompactionSink,
        )
        .await
        .expect_err("nothing to summarize");

        assert!(matches!(error, CompactError::EmptyHistory));
        assert!(seen.lock().unwrap().is_none(), "the model was not called");
    }

    #[tokio::test]
    async fn a_running_turn_is_refused() {
        let session = session();
        let guard = session.begin_turn().expect("the slot is free");
        let (client, seen) = client(vec![ModelEvent::Done]);
        let log = Volatile::new();

        let error = compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &log,
            &NullCompactionSink,
        )
        .await
        .expect_err("a turn holds the history");

        assert!(matches!(error, CompactError::Busy));
        assert!(seen.lock().unwrap().is_none(), "the model was not called");
        drop(guard);
    }

    #[tokio::test]
    async fn the_last_prompt_is_forgotten_so_it_cannot_be_answered_again() {
        let session = session();
        let mark = session.state().len();
        session.note_opening(
            mark,
            &TurnInput {
                text: "fix the parser".into(),
                images: Vec::new(),
            },
        );
        assert!(session.last_prompt().is_some());

        let (client, _) = client(vec![
            ModelEvent::TextDelta {
                delta: "summary".into(),
            },
            ModelEvent::Done,
        ]);
        compact(
            &session,
            client.as_ref(),
            &ToolRegistry::new(),
            &Volatile::new(),
            &NullCompactionSink,
        )
        .await
        .expect("a summary");

        assert!(
            session.last_prompt().is_none(),
            "the question it named went with the history"
        );
    }
}

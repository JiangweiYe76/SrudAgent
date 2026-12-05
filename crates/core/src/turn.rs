//! The turn loop.
//!
//! [`run_turn`] is the only writer of session history and the only emitter of
//! [`Event`]s. Every exit path funnels through a single `TurnComplete`, so a
//! turn always ends exactly once, and no other code competes to emit.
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

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use chrono::Local;
use futures::StreamExt;

use crate::client::{ModelClient, ModelError, ModelEvent, ModelRequest, TokenUsage};
use crate::context;
use crate::prompt;
use crate::session::Session;
use crate::session_event::{MessageId, StepTiming};
use crate::session_log::{entry_for, entry_in_step, RecordError, SessionLog};
use crate::session_store::unanswered_text;
use crate::tools::{failure_text, ToolContext, ToolError, ToolOutcome, ToolRegistry};
use crate::types::{Event, EventSink, ResponseItem, Role, TurnEndReason, TurnId, TurnInput};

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
/// Carried out of [`run_step`] rather than collapsed into a [`TurnEndReason`]
/// because the reason alone cannot tell a rejected request from a broken
/// transport, and the words that can are the only place the cause survives.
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

/// One turn's recording, in the only order these three things may happen.
///
/// Held for the length of a turn so that the write and the announcement cannot be
/// reached independently: [`Journal::record`] is the one path from a history entry
/// to an event, so a caller cannot announce something it has not recorded.
///
/// Not every record is announced. The env-context block is context the model
/// reads rather than something the user said, and a turn's end is announced by
/// the caller that closes it. Those pass no event, and that is the whole meaning
/// of the parameter being optional.
pub struct Journal<'a> {
    session: &'a Session,
    log: &'a dyn SessionLog,
    sink: &'a dyn EventSink,
    turn_id: TurnId,
    /// The step currently being recorded, or zero when none is open.
    ///
    /// Stored as an atomic because the journal is shared by reference across
    /// await points and therefore has to be `Sync`.
    step: AtomicU32,
}

impl<'a> Journal<'a> {
    /// Starts a turn's recording.
    pub fn new(
        session: &'a Session,
        log: &'a dyn SessionLog,
        sink: &'a dyn EventSink,
        turn_id: TurnId,
    ) -> Self {
        Self {
            session,
            log,
            sink,
            turn_id,
            step: AtomicU32::new(0),
        }
    }

    fn current_step(&self) -> Option<u32> {
        match self.step.load(Ordering::Relaxed) {
            0 => None,
            step => Some(step),
        }
    }

    /// Records and announces the start of one step.
    ///
    /// Every record written until [`Journal::end_step`] belongs to it: the
    /// step's items and its usage report are tagged with this index, so a
    /// reader reads boundaries directly rather than inferring them from item
    /// order.
    ///
    /// # Errors
    ///
    /// If the log refuses the record. Nothing is announced in that case.
    pub async fn begin_step(&self, step: u32) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::StepStarted {
                turn_id: self.turn_id,
                step,
            })
            .await?;
        self.step.store(step, Ordering::Relaxed);
        self.sink.emit(Event::StepStarted {
            turn_id: self.turn_id,
            step,
        });
        Ok(())
    }

    /// Records and announces the end of one step.
    ///
    /// Written even when the step failed or was interrupted: a reader needs to
    /// know where the step stopped, and a log that stops in the middle of one
    /// would otherwise look like a step still running.
    ///
    /// `timing` is what the step's stream reported, absent when it produced no
    /// token. It rides here so a reader can tell a slow first token from slow
    /// generation.
    ///
    /// # Errors
    ///
    /// If the log refuses the record.
    pub async fn end_step(&self, step: u32, timing: Option<StepTiming>) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::StepEnded {
                turn_id: self.turn_id,
                step,
                timing,
            })
            .await?;
        self.step.store(0, Ordering::Relaxed);
        self.sink.emit(Event::StepEnded {
            turn_id: self.turn_id,
            step,
        });
        Ok(())
    }

    /// Records a history entry, then announces whatever the entry produced.
    ///
    /// The event is optional because not every entry produces one: the
    /// env-context block is context the model reads rather than something the
    /// user said, and there is nothing to show for it.
    ///
    /// # Errors
    ///
    /// Fails if the record could not be written. The history is **not** updated
    /// and the event is **not** emitted in that case: a turn that has announced
    /// something the log does not hold cannot be recovered from the log, which is
    /// the whole reason the write comes first.
    pub async fn record(
        &self,
        message_id: Option<MessageId>,
        item: ResponseItem,
        event: Option<Event>,
    ) -> Result<(), RecordError> {
        let record = match self.current_step() {
            Some(step) => entry_in_step(self.turn_id, step, message_id, item.clone()),
            None => entry_for(self.turn_id, message_id, item.clone()),
        };
        self.log.record(&record).await?;

        self.session.state().push(item);
        if let Some(event) = event {
            self.sink.emit(event);
        }
        Ok(())
    }

    /// Records a tool result and announces it, for a call already recorded.
    ///
    /// Separate from [`Journal::record`] only because the outcome is moved into the
    /// event while its output is cloned into the history entry — the two need the
    /// same value and only one of them can have it. Spelled out here rather than left
    /// to a `clone` at the call site, where the reason for the pair would not be.
    ///
    /// # Errors
    ///
    /// As [`Journal::record`].
    pub async fn record_result(
        &self,
        call_id: String,
        name: String,
        outcome: ToolOutcome,
    ) -> Result<(), RecordError> {
        self.record(
            None,
            ResponseItem::FunctionCallOutput {
                // Cloned rather than moved: the same id goes on the wire, and the
                // pair is what a consumer upserts on — a result whose id differed
                // from its request's would land as a separate call.
                call_id: call_id.clone(),
                output: outcome.output.clone(),
                is_error: outcome.is_error,
            },
            Some(Event::ToolCallEnd {
                call_id,
                name,
                result: outcome,
            }),
        )
        .await
    }

    /// Records the turn's opening and announces it.
    ///
    /// Announced as well as recorded, unlike the records that follow: the protocol
    /// has no `session/update` for a turn starting, so this event exists only to
    /// tell a consumer which turn the events after it belong to. Dropping it
    /// leaves every one of them unattributed.
    ///
    /// # Errors
    ///
    /// If the log refuses the record. Nothing has been announced at this point, so
    /// there is nothing to take back.
    pub async fn open_turn(&self) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::TurnStarted {
                turn_id: self.turn_id,
            })
            .await?;
        self.sink.emit(Event::TurnStarted {
            turn_id: self.turn_id,
        });
        Ok(())
    }

    /// Records the system instruction, which belongs to no turn.
    ///
    /// Recorded and never announced: the protocol has nowhere to put it, and a
    /// consumer has no use for the agent's own prefix. It goes in the log because
    /// a reader rebuilding a model request needs it, and the request cannot be
    /// rebuilt without it.
    ///
    /// Written above the first turn rather than inside it because it is the
    /// session's prefix, not part of any turn's conversation — and because a
    /// reader should not have to know that only the first turn's copy counts.
    ///
    /// # Errors
    ///
    /// If the log refuses the record. The turn has not opened and nothing has been
    /// announced, so refusing here leaves no trace to take back.
    pub async fn record_system(&self, content: &str) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::system(content))
            .await
    }

    /// Records one request's token counts and announces them.
    ///
    /// Separate from [`Journal::record`]: the counts are not a history entry —
    /// they describe what a request cost, and must not enter the conversation
    /// the next request is built from.
    ///
    /// `timing` rides with the counts, when the step timed its tokens, so a
    /// consumer reads what a request cost and how fast it answered together.
    ///
    /// # Errors
    ///
    /// As [`Journal::record`]. The turn loop treats a refusal as a loss of
    /// diagnostics, not of the turn: the counts are the provider's statement
    /// about a request that already happened.
    pub async fn record_usage(
        &self,
        usage: TokenUsage,
        timing: Option<StepTiming>,
    ) -> Result<(), RecordError> {
        let step = self.current_step();
        self.log
            .record(&crate::session_event::SessionEvent::UsageRecorded {
                turn_id: self.turn_id,
                step,
                usage,
            })
            .await?;
        self.sink.emit(Event::UsageRecorded {
            step: step.unwrap_or_default(),
            usage,
            timing,
        });
        Ok(())
    }

    /// Records the turn's end and then announces it.
    ///
    /// `error` is the client's own words when a model request failed, and is
    /// absent for every other way a turn ends. It is recorded beside the reason
    /// rather than instead of it: the reason says a turn broke, and the sentence
    /// says why.
    ///
    /// # Errors
    ///
    /// As [`Journal::record`]. A turn whose end cannot be recorded still ends —
    /// the caller falls back to announcing it without a record, which leaves the
    /// log one record short rather than leaving the turn open.
    pub async fn end(
        &self,
        reason: TurnEndReason,
        error: Option<String>,
    ) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::TurnEnded {
                turn_id: self.turn_id,
                reason,
                error,
            })
            .await?;
        Ok(())
    }

    /// Records that this turn's output was discarded, then announces it so the
    /// consumer drops what it was shown.
    ///
    /// Both steps, rather than either alone: a record with no announcement leaves
    /// a reload of the session disagreeing with the screen, and an announcement
    /// with no record comes back on the next load as an answer the user asked to
    /// have again.
    ///
    /// # Errors
    ///
    /// As [`Journal::record`]. Nothing is emitted in that case; the caller
    /// reports the turn as one that could not be discarded rather than leaving the
    /// session and its log describing different conversations.
    pub async fn discard(&self) -> Result<(), RecordError> {
        self.log
            .record(&crate::session_event::SessionEvent::turn_discarded(
                self.turn_id,
            ))
            .await?;
        self.sink.emit(Event::TurnDiscarded {
            turn_id: self.turn_id,
        });
        Ok(())
    }

    /// The turn being recorded.
    #[must_use]
    pub fn turn_id(&self) -> TurnId {
        self.turn_id
    }

    /// The session whose history this journal extends.
    ///
    /// Read-only: the turn loop may look at the session to build the next model
    /// request, but only [`Journal::record`] writes to it.
    #[must_use]
    pub fn session(&self) -> &'a Session {
        self.session
    }

    /// The event sink.
    ///
    /// Exposed for **streamed** events only — the chunks of a message as they
    /// arrive. A chunk is not a record: it is a fragment of one, and there is
    /// nothing to write until the message closes. Anything that represents a
    /// whole history entry goes through [`Journal::record`] instead, which is what
    /// puts it on disk first.
    #[must_use]
    pub fn sink(&self) -> &'a dyn EventSink {
        self.sink
    }
}

/// Runs one turn to completion.
///
/// The loop owns sequencing; the caller supplies the pieces it needs.
///
/// # Errors
///
/// Returns [`TurnError::Busy`] if the session already has an active turn, and
/// [`TurnError::Unrecordable`] if the session's log refused a record the turn
/// could not do without. A turn that ends because the model failed is not an
/// error at this level: it reports [`TurnEndReason::Error`] through the terminator
/// event and the returned [`TurnResult`], because the turn did complete — it just
/// failed.
pub async fn run_turn(
    session: &Session,
    input: TurnInput,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    log: &dyn SessionLog,
    sink: &dyn EventSink,
) -> Result<TurnResult, TurnError> {
    run_turn_with(
        session,
        input,
        TurnOptions::default(),
        client,
        tools,
        log,
        sink,
    )
    .await
}

/// Runs one turn, optionally answering a message already in the history.
///
/// `opening` means what it does in [`TurnOptions`]: `Some` answers a message
/// the previous turn already put in the history.
///
/// # Errors
///
/// As [`run_turn`].
pub async fn run_turn_after(
    session: &Session,
    input: TurnInput,
    opening: Option<usize>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    log: &dyn SessionLog,
    sink: &dyn EventSink,
) -> Result<TurnResult, TurnError> {
    let options = TurnOptions {
        opening,
        ..TurnOptions::default()
    };
    run_turn_with(session, input, options, client, tools, log, sink).await
}

/// How a turn answers, and what it is told beyond its own input.
///
/// `opening` is a [`crate::SessionState::len`] the previous turn recorded once
/// its input was in the history. `Some` says the message this turn answers is
/// already there: nothing is recorded for the input — no user message and no
/// images — because the turn before it wrote those, and writing them again would
/// put the same words in the conversation twice.
///
/// `sections` join the system instruction after the blocks the runtime builds
/// for itself, such as the skill catalog: they describe configuration that is
/// not history, so they belong with the other blocks rather than in the turn's
/// input.
#[derive(Clone, Copy, Default)]
pub struct TurnOptions<'a> {
    /// The history mark this turn answers, when its input is already recorded.
    pub opening: Option<usize>,
    /// Blocks the caller adds to the system instruction.
    pub sections: &'a [prompt::Section],
    /// The model this turn runs on, as the model itself should read it.
    ///
    /// Written into the session's opening context block, and reported as a
    /// change on the first turn that runs under a different one.
    pub model: Option<&'a str>,
    /// Whether this turn answers background job completions instead of a user
    /// message.
    ///
    /// Such a turn has no input to record: what it answers is the completion
    /// block the job board queued. A wake turn with no completion waiting
    /// records nothing and drives no request.
    pub wake: bool,
}

/// Runs one turn with the options the caller chooses.
///
/// # Errors
///
/// As [`run_turn`].
pub async fn run_turn_with(
    session: &Session,
    input: TurnInput,
    options: TurnOptions<'_>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    log: &dyn SessionLog,
    sink: &dyn EventSink,
) -> Result<TurnResult, TurnError> {
    let sections = options.sections;
    let opening = options.opening;
    let model = options.model;
    let wake = options.wake;

    let guard = session.begin_turn().ok_or(TurnError::Busy)?;
    let cancel = guard.cancellation();
    let turn_id = session.allocate_turn();
    let journal = Journal::new(session, log, sink, turn_id);

    // The sandbox level is read once, at the turn's start. A setting changed
    // while this turn is running applies to the next one, so every tool call in
    // this turn runs under the same boundary.
    let sandbox = journal.session().sandbox().policy(journal.session().cwd());

    // The sections are chosen here and handed down, rather than rebuilt inside
    // `drive`, so the instruction recorded and the instruction sent are rendered
    // from one value. Built in both places they would agree only until one of them
    // was changed, and a log holding a different prefix from the one sent is worse
    // than no log at all.
    //
    // Skills join the instruction the same way the other blocks do: each
    // model-visible skill is advertised by name and description, never its body.
    // Discovered where the session works, so a workspace's `.srud/skills` takes
    // part from its first turn.
    let mut blocks = prompt::default_sections();
    let catalog = crate::skills::render_catalog(&crate::skills::discover(&crate::skills::roots(
        journal.session().cwd(),
    )));
    if !catalog.is_empty() {
        blocks.push(prompt::Section::new("Skills", catalog));
    }
    // Blocks the caller supplied come last: what a session's own configuration
    // says belongs after what the runtime says for every session.
    blocks.extend_from_slice(sections);

    // The instruction is settled on the turn that first renders it. It opens every
    // request, so a prefix that moved would cost the provider's cache on every
    // request; what later differs is described as a change rather than written
    // into what the model was sent.
    let rendered = prompt::render_instructions(&blocks);
    // Read before the match: a guard held across the record below would make the
    // turn's future non-`Send`, and the state lock must not span an await anyway.
    let settled = journal.session().state().instruction().map(str::to_owned);
    let instruction = match settled {
        Some(settled) => settled,
        None => {
            // Written once, above every turn. Emptiness is the test for whether
            // this is the first: nothing is recorded before the turn's own
            // opening, so an empty history means no turn has contributed an item
            // yet. If a turn opens and then fails to record an item, the history
            // stays empty while the log already holds a turn, and the next turn
            // writes a second instruction — the reader takes the last, and the
            // bytes are the same either way.
            //
            // A turn that opens on a message already said is not the first: its
            // history holds what that message opened with, instruction and context
            // block included.
            let first = journal.session().state().is_empty();
            if first {
                journal
                    .record_system(&rendered)
                    .await
                    .map_err(TurnError::Unrecordable)?;
            }
            journal.session().state().set_instruction(rendered.clone());
            rendered
        }
    };

    // Recomputed every turn: a skill or a server can appear or vanish between
    // turns, and the instruction the model was sent cannot say so. The request
    // keeps the settled text regardless.
    //
    // A session restored from a log holds the instruction but not the blocks it
    // was rendered from, so its first turn takes the current render as the
    // baseline rather than reporting every block as new.
    let now = Local::now();
    let (previous, previous_model, last_time) = {
        let state = journal.session().state();
        (
            state.sections().map(<[_]>::to_vec),
            state
                .model_label()
                .map(str::to_owned)
                .or_else(|| context::last_model(state.history())),
            context::last_time(state.history()),
        )
    };
    let mut changes = previous.map_or_else(Vec::new, |previous| {
        prompt::context_changes(&previous, &blocks, last_time, now)
    });
    if let (Some(previous), Some(current)) = (previous_model.as_deref(), model) {
        if previous != current {
            changes.push(prompt::ContextChange::ModelChanged {
                name: current.to_owned(),
            });
        }
    }
    {
        let mut state = journal.session().state();
        state.set_sections(blocks.clone());
        state.set_model_label(model.map(str::to_owned));
    }

    // Everything up to the model's first request is recorded before it is announced.
    // Any failure here leaves a turn that opened in the log and never closed,
    // which every later reader would treat as unfinished — so the two openings are
    // handled together, and a failure in either closes the turn before reporting.
    let opened = if wake {
        open_wake(&journal, &changes).await
    } else {
        match opening {
            Some(_) => reopen(&journal).await.map(|()| Opened::Answered),
            None => open(&journal, &input, &changes, model)
                .await
                .map(|()| Opened::Answered),
        }
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(err) => {
            // Nothing was announced, so nothing is announced here either: the caller
            // is told instead.
            let _ = journal.end(TurnEndReason::Error, None).await;
            return Err(TurnError::Unrecordable(err));
        }
    };
    // A wake turn another consumer already emptied has nothing to answer. It
    // closes without a request rather than sending the model an inputless one.
    if opened == Opened::Empty {
        let _ = journal.end(TurnEndReason::Completed, None).await;
        sink.emit(Event::TurnComplete {
            turn_id,
            reason: TurnEndReason::Completed,
        });
        return Ok(TurnResult {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        });
    }

    let failure = drive(&journal, client, tools, &cancel, &instruction, &sandbox).await;

    // The end is announced even when it could not be recorded. A log one record
    // short is recoverable; a turn left open on the wire is not, because the
    // caller waits on this turn to close.
    let _ = journal.end(failure.reason, failure.detail.clone()).await;

    sink.emit(Event::TurnComplete {
        turn_id,
        reason: failure.reason,
    });

    Ok(TurnResult {
        turn_id,
        reason: failure.reason,
        error: failure.detail,
    })
}

/// Records one context block and announces it.
///
/// The announcement carries the block's own text so a consumer can show it where
/// it was recorded; nothing is announced ahead of the record that holds it.
async fn record_context(journal: &Journal<'_>, block: ResponseItem) -> Result<(), RecordError> {
    let event = context::text_of(&block).map(|text| Event::ContextBlock {
        content: text.to_owned(),
    });
    journal.record(None, block, event).await
}

/// What a turn's opening left to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    /// The history gained something the model must answer.
    Answered,
    /// A wake turn found no completion waiting.
    Empty,
}

/// A turn's opening when it answers background job completions.
///
/// There is no user input to record: the block the job board queued is the
/// input. A change to what the settled instruction describes is still recorded
/// ahead of it, so a skill or server that moved while the session was idle is
/// reported on this turn rather than silently folded into the baseline.
///
/// The mark is taken after both blocks, so a re-answer keeps them and replaces
/// only the reply.
///
/// # Errors
///
/// Fails if the log refuses any record.
async fn open_wake(
    journal: &Journal<'_>,
    changes: &[prompt::ContextChange],
) -> Result<Opened, RecordError> {
    journal.open_turn().await?;
    if !changes.is_empty() {
        record_context(journal, context::update_item(changes)).await?;
    }
    let notices = journal.session().jobs().take_notices();
    if notices.is_empty() {
        return Ok(Opened::Empty);
    }
    record_context(journal, context::job_result_item(&notices)).await?;
    journal
        .session()
        .note_opening(journal.session().state().len(), &TurnInput::default());
    Ok(Opened::Answered)
}

/// A turn's opening: the record that starts it, then what the user said.
///
/// The turn's own record is announced as well as written. It has no
/// `session/update` of its own — the protocol has no wire form for a turn starting
/// — but the sink needs the event to attribute everything after it: a consumer is
/// told which turn a chunk belongs to by way of this, and one that never arrives
/// leaves every later event unattributed and dropped.
///
/// The session's own record is **not** written here. It belongs to creating the
/// session, not to running a turn: a log that reopened with a header on every turn
/// would give a reader as many candidates for "where this session started" as the
/// session had turns.
///
/// # Errors
///
/// Fails if the log refuses any of the records. A first turn writes the context
/// block, which is written once and never again; a later turn writes a change
/// block when something the instruction describes has moved.
async fn open(
    journal: &Journal<'_>,
    input: &TurnInput,
    changes: &[prompt::ContextChange],
    model: Option<&str>,
) -> Result<(), RecordError> {
    journal.open_turn().await?;

    // Where this session runs is recorded once, in front of the first thing said
    // in it. The directory is the same for every turn, so a block ahead of each
    // one is read again for nothing — and its time is then the time the session
    // began rather than the time of the turn being answered. No event is emitted
    // for it: it is context, not something the user said.
    if journal.session().state().is_empty() {
        record_context(journal, context::item(journal.session().cwd(), model)).await?;
    } else if !changes.is_empty() {
        // What the settled instruction no longer describes is recorded ahead of
        // the input it applies to, and only when something moved: a block saying
        // nothing would be read for nothing.
        record_context(journal, context::update_item(changes)).await?;
    }

    // A steer the previous turn never got to — it was interrupted or failed
    // first — was said before this input, so it is recorded ahead of it. Steers
    // that arrive from here on wait for a boundary inside the turn instead.
    drain_steers(journal).await?;

    // The user's input is recorded next so every later request carries it.
    journal
        .record(
            None,
            prompt::user_item(&input.text),
            Some(Event::UserMessage {
                content: input.text.clone(),
            }),
        )
        .await?;

    // Images follow the text they were sent with and stay silent: the client
    // already holds them, and a second announcement would render them twice.
    for image in &input.images {
        journal
            .record(None, prompt::image_item(image), None)
            .await?;
    }

    // Recorded once the input is in the history, so this is where a discard
    // cuts back to: the question stays, and everything the answer added goes.
    // A mark taken before the input would cut the question as well, and the
    // turn that asks again records no input of its own — it would answer words
    // the history no longer holds.
    journal
        .session()
        .note_opening(journal.session().state().len(), input);

    Ok(())
}

/// A turn's opening when the message it answers is already in the history.
///
/// Nothing is recorded: the message the discarded turn answered and the images
/// sent with it are what the history ends with, and writing them again would put
/// the same words in the conversation twice. A steer the discarded turn recorded
/// inside itself went with its answer, so it is not put back either.
///
/// The turn's own record is written, because the log is how a reader reconstructs
/// which turn produced which entries — a second request answered under no turn at
/// all would be entries no turn names, and the next repair would have nothing to
/// attribute them to.
///
/// # Errors
///
/// Fails if the log refuses the turn's record.
async fn reopen(journal: &Journal<'_>) -> Result<(), RecordError> {
    journal.open_turn().await
}

/// Records the steered messages waiting for a boundary.
///
/// They are claimed as ordinary user entries — written to the log first, then
/// pushed into history — which is what makes a steer a durable part of the
/// conversation rather than a memory-only insert. The claim is silent: the
/// steer was announced when it arrived, and announcing it again here would put
/// the message on the wire twice.
///
/// A message that could not be recorded is put back at the head of the queue,
/// ahead of any steer that arrived meanwhile, so the failure costs a turn
/// rather than losing what the user said.
///
/// # Errors
///
/// Fails if the log refuses any of the records. Nothing is left half-claimed:
/// the refused message and everything after it go back to waiting.
async fn drain_steers(journal: &Journal<'_>) -> Result<(), RecordError> {
    let steered = journal.session().take_steers();
    for (index, text) in steered.iter().enumerate() {
        if let Err(err) = journal.record(None, prompt::user_item(text), None).await {
            journal.session().requeue_steers(steered[index..].to_vec());
            return Err(err);
        }
    }
    Ok(())
}

/// Records background jobs that finished since the previous request.
///
/// The block sits at a step boundary, behind whatever the previous step
/// produced, so the model reads a completion after the work that started it.
async fn drain_job_notices(journal: &Journal<'_>) -> Result<(), RecordError> {
    let notices = journal.session().jobs().take_notices();
    if notices.is_empty() {
        return Ok(());
    }
    record_context(journal, context::job_result_item(&notices)).await
}

/// The loop proper, separated so the caller always emits a terminator.
async fn drive(
    journal: &Journal<'_>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    cancel: &tokio_util::sync::CancellationToken,
    instruction: &str,
    sandbox: &srud_sandbox::SandboxPolicy,
) -> TurnFailure {
    let mut step: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return TurnFailure::silent(TurnEndReason::Interrupted);
        }

        // Steered messages are claimed exactly here: at a boundary, after
        // whatever the last step produced, so the request built below carries
        // them behind the answer they respond to rather than ahead of it.
        if let Err(err) = drain_steers(journal).await {
            return TurnFailure::reported(&err);
        }
        if let Err(err) = drain_job_notices(journal).await {
            return TurnFailure::reported(&err);
        }

        step += 1;
        if let Err(err) = journal.begin_step(step).await {
            return TurnFailure::reported(&err);
        }

        // Measured from the step's start: the wait for the first token includes
        // everything the step does before the model answers.
        let mut timing = TokenTiming::new();

        let request = {
            let state = journal.session.state();
            prompt::build_prompt(&state, tools.definitions(), instruction)
        };

        let outcome = run_step(
            journal,
            client,
            tools,
            cancel,
            request,
            sandbox,
            &mut timing,
        )
        .await;

        // The step closes however it went, so a log that stops here still says
        // which step it stopped in rather than leaving one open forever.
        if let Err(err) = journal.end_step(step, timing.finish()).await {
            return TurnFailure::reported(&err);
        }

        match outcome {
            Ok(StepOutcome::Finished) => {
                // The model is only done if nothing is waiting for it: a steer
                // that arrived during this step is answered by another request
                // instead of being left behind when the turn closes. Sealing
                // refuses any steer that arrives after this point, so the caller
                // is told to retry it as a turn of its own.
                if journal.session().seal_turn() {
                    return TurnFailure::silent(TurnEndReason::Completed);
                }
                continue;
            }
            // Tool output is now in history, so another request is owed.
            Ok(StepOutcome::NeedsFollowUp) => continue,
            Err(failure) => return failure,
        }
    }
}

/// How one model round-trip ended.
enum StepOutcome {
    /// The model produced no tool calls, so nothing is outstanding.
    Finished,
    /// Tool output was recorded and another request is owed.
    NeedsFollowUp,
}

/// When the tokens of one step arrived, measured from the step's start.
///
/// Nothing else in the log says when an answer began: a record is stamped when
/// it is written, and a message is written only once its stream ends. The ends
/// of the stream are noted here as they happen and recorded with the step's
/// close.
struct TokenTiming {
    started: Instant,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl TokenTiming {
    /// Starts the clock, before the request is built.
    fn new() -> Self {
        Self {
            started: Instant::now(),
            first: None,
            last: None,
        }
    }

    /// Notes one token of the answer: its text, its reasoning, or a tool's name.
    fn token(&mut self) {
        let now = Instant::now();
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// Notes a tool call, which arrives complete.
    ///
    /// It closes the step's output: a call carries arguments the model has
    /// finished producing, so the moment it arrives is the moment the last token
    /// of that output did. The call's name already opened the output when the
    /// stream named it.
    fn trail(&mut self) {
        if self.first.is_some() {
            self.last = Some(Instant::now());
        }
    }

    /// The two spans, or `None` when no token arrived at all.
    fn finish(&self) -> Option<StepTiming> {
        let first = self.first?;
        let last = self.last?;
        Some(StepTiming {
            first_token_ms: millis(first.duration_since(self.started)),
            decode_ms: millis(last.duration_since(first)),
        })
    }
}

/// Milliseconds in a duration, saturating at the type's limit.
fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Runs one request/response round-trip, executing any tools it asked for.
async fn run_step(
    journal: &Journal<'_>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    cancel: &tokio_util::sync::CancellationToken,
    request: ModelRequest,
    sandbox: &srud_sandbox::SandboxPolicy,
    timing: &mut TokenTiming,
) -> Result<StepOutcome, TurnFailure> {
    // The wait for the provider's first byte is raced too: a connection that
    // never answers would otherwise hold the stop until the request times out,
    // and no timeout is set.
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnFailure::silent(TurnEndReason::Interrupted)),
        started = client.stream(request, cancel.clone()) => match started {
            Ok(stream) => stream,
            // The request never started: a rejected key, an exhausted quota, or a
            // provider that refused it. Its words are the only thing that tells
            // those apart.
            Err(error) => return Err(TurnFailure::reported(&error)),
        },
    };

    // One id per message, minted before the first chunk of it. Every chunk of this
    // message repeats it, so a consumer can tell where one message ends and the
    // next begins — which it cannot do from the text alone, since a delta carries
    // no boundary.
    let message_id = MessageId::new();
    // Reasoning is a separate message: it arrives as its own stream and a client
    // renders it apart from the answer, so sharing an id would group two things
    // the consumer already distinguishes.
    let thought_id = MessageId::new();

    // Accumulated so one recorded item closes the assistant message however
    // many chunks it arrived in.
    let mut message = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<PendingToolCall> = Vec::new();
    // Every call the model named, whole or not. A call reaches the client as soon
    // as its name does, which is before the arguments are complete, so a step that
    // ends early has calls on screen that never made it into the log.
    let mut announced: Vec<(String, String)> = Vec::new();
    // The last report wins: a provider that repeats usage across chunks should
    // be read at its final word, the same as any other aggregate.
    let mut usage: Option<TokenUsage> = None;

    loop {
        if cancel.is_cancelled() {
            // The calls named so far reached the client as pending ones, and none
            // will be recorded: a step stopped mid-stream never gets to the
            // recording it does after the stream ends. They are closed here so the
            // client does not keep showing a call that the log never took.
            close_announced(journal, &announced);
            // The partial message is flushed either way — a turn that was cut off
            // still said something, and the log should hold it. A refused flush
            // does not change why the turn is ending, and reporting it here would
            // report the interruption as something else.
            let _ = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
            flush_usage(journal, usage, timing.finish()).await;
            return Err(TurnFailure::silent(TurnEndReason::Interrupted));
        }

        // The token is raced against the next chunk rather than the chunk being
        // awaited alone: a provider that has gone quiet without closing the stream
        // leaves `next` pending, and a stop pressed then would wait for the
        // provider to speak again — which reads as a stop button that does nothing.
        // The stream is polled first, so a chunk that has already arrived is kept:
        // stopping ends the turn, it does not take back what was already said.
        let next = tokio::select! {
            biased;
            next = stream.next() => next,
            () = cancel.cancelled() => continue,
        };

        let Some(item) = next else {
            // The provider went away without signalling completion. The calls it
            // named are as unrecorded as they are after a stop, and a client left
            // with them pending reads the turn as still running.
            close_announced(journal, &announced);
            let _ = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
            flush_usage(journal, usage, timing.finish()).await;
            return Err(TurnFailure::reported(&ModelError::Truncated));
        };

        let event = match item {
            Ok(event) => event,
            Err(error) => {
                close_announced(journal, &announced);
                let _ =
                    flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
                flush_usage(journal, usage, timing.finish()).await;
                return Err(TurnFailure::reported(&error));
            }
        };

        match event {
            ModelEvent::TextDelta { delta } => {
                timing.token();
                message.push_str(&delta);
                journal.sink().emit(Event::AgentMessageDelta {
                    message_id: Some(message_id.clone()),
                    delta,
                });
            }
            ModelEvent::ThoughtDelta { delta } => {
                timing.token();
                reasoning.push_str(&delta);
                journal.sink().emit(Event::AgentThoughtDelta {
                    message_id: Some(thought_id.clone()),
                    delta,
                });
            }
            ModelEvent::ToolCallNamed { call_id, name } => {
                // A tool's name is the first token of a call: it arrives before
                // the arguments do, so a step that only calls a tool still has a
                // moment to start from.
                timing.token();
                if !announced.iter().any(|(known, _)| known == &call_id) {
                    announced.push((call_id.clone(), name.clone()));
                }
                journal.sink().emit(Event::ToolCallNamed { call_id, name });
            }
            ModelEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                timing.trail();
                tool_calls.push(PendingToolCall {
                    call_id,
                    name,
                    arguments,
                });
            }
            ModelEvent::Usage(reported) => usage = Some(reported),
            ModelEvent::Done => break,
        }
    }

    // Not ignored here, unlike the interrupted and errored paths above: this is the
    // turn's own output, and a log that refused it means the model answered into
    // nothing. Continuing would leave the turn looking answered on the wire and
    // unfinished in the log.
    if let Err(err) = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await
    {
        // Nothing was recorded, so nothing is answered in the log; the calls the
        // client was shown still have to be closed, or the turn ends with them
        // drawn as running.
        close_announced(journal, &announced);
        return Err(TurnFailure::reported(&err));
    }

    if tool_calls.is_empty() {
        // A name the model never followed with a whole call reached the client but
        // never the log, so nothing else would ever settle it.
        close_announced(journal, &announced);
        flush_usage(journal, usage, timing.finish()).await;
        return Ok(StepOutcome::Finished);
    }

    // Record every call this response produced before its cost, so the log
    // reads in the order the step happened: model output, then billing, then
    // execution.
    let mut recorded = Vec::with_capacity(tool_calls.len());
    for call in tool_calls {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
        if let Err(err) = record_tool_call(journal, &call, &arguments).await {
            // The calls before this one are in the history without an output, and
            // the names still announced will never be recorded. The first shape is
            // what a provider refuses, the second is what a client draws forever,
            // so both are closed before the turn reports the failure.
            record_unanswered(journal, recorded.into_iter().map(|(call, _)| call)).await;
            close_announced(journal, &announced);
            return Err(TurnFailure::reported(&err));
        }
        // The log has it now: closing it here would answer a call that is about to
        // run. What stays in `announced` is therefore exactly what the log lacks.
        announced.retain(|(known, _)| known != &call.call_id);
        recorded.push((call, arguments));
    }
    // Names the model never completed are still on screen and will never be
    // recorded, since only a whole call reaches the log.
    close_announced(journal, &announced);
    flush_usage(journal, usage, timing.finish()).await;

    let mut unrun = recorded.into_iter();
    while let Some((call, arguments)) = unrun.next() {
        if cancel.is_cancelled() {
            // Neither this call nor the ones behind it will run, and all of them
            // are already in the history. A provider refuses a request that
            // carries a call with no output, so a stop has to close the log the
            // same way a crash repair does — otherwise the next turn cannot be
            // sent at all.
            record_unanswered(
                journal,
                std::iter::once(call).chain(unrun.map(|(call, _)| call)),
            )
            .await;
            return Err(TurnFailure::silent(TurnEndReason::Interrupted));
        }
        if let Err(err) =
            run_recorded_tool_call(journal, tools, &call, arguments, cancel.clone(), sandbox).await
        {
            // A log that would not take this result will not take the ones behind
            // it either, but recording them is still the only chance the history
            // has of staying sendable, so it is attempted rather than assumed.
            // This call is among them: its own output is the one that was refused.
            record_unanswered(
                journal,
                std::iter::once(call).chain(unrun.map(|(call, _)| call)),
            )
            .await;
            return Err(TurnFailure::reported(&err));
        }
    }

    Ok(StepOutcome::NeedsFollowUp)
}

/// Closes calls a step announced but will not record.
///
/// An announcement is what puts a call on screen, and only a whole call is
/// recorded, so a name the step never follows with one leaves a row nothing would
/// ever settle — whether the step stops mid-stream or goes on to run the calls it
/// does have. Closed as a failure saying nothing came back.
///
/// Must only be given calls the log does not hold: a recorded call is closed by
/// its own result, and closing it here as well would answer it twice.
fn close_announced(journal: &Journal<'_>, announced: &[(String, String)]) {
    for (call_id, name) in announced {
        journal.sink().emit(Event::ToolCallEnd {
            call_id: call_id.clone(),
            name: name.clone(),
            result: ToolOutcome::failure(unanswered_text(name)),
        });
    }
}

/// Answers every recorded call the step will not run.
///
/// The call whose own result was refused is included: nothing of a refused record
/// reached the log, so answering it again is what keeps it from being the one bare
/// `FunctionCall` left behind.
///
/// Best-effort: the turn is already ending, and a log that refuses these records
/// is the reason it is. When the records do land, every `FunctionCall` in the
/// history keeps its `FunctionCallOutput`, so the next request is built from a
/// conversation the provider will accept.
async fn record_unanswered(
    journal: &Journal<'_>,
    calls: impl IntoIterator<Item = PendingToolCall>,
) {
    for call in calls {
        let outcome = ToolOutcome::failure(unanswered_text(&call.name));
        let _ = journal
            .record_result(call.call_id, call.name, outcome)
            .await;
    }
}

/// Records the step's token counts, if the provider reported any.
///
/// Best-effort: a refused record costs the diagnostics of one request, not the
/// turn — the counts describe a request that already happened, and the
/// conversation is already durable by the time this runs.
async fn flush_usage(journal: &Journal<'_>, usage: Option<TokenUsage>, timing: Option<StepTiming>) {
    if let Some(usage) = usage {
        let _ = journal.record_usage(usage, timing).await;
    }
}

/// A tool call the model asked for, not yet executed.
struct PendingToolCall {
    call_id: String,
    name: String,
    arguments: String,
}

/// Records the assistant's reasoning and message, if either was produced.
///
/// **Reasoning first**, because that is the order they arrived in: a model thinks,
/// then answers, and a log that records the answer first describes a conversation
/// that did not happen.
///
/// The order is not cosmetic. `session/load` replays a log by walking it, and the
/// consumer opens a step from whichever chunk arrives first — so a log with the
/// answer before the thinking renders the reply above the reasoning that produced
/// it.
///
/// Reasoning is also never sent back to the model (`prompt::is_model_visible`), so
/// its position here cannot affect what the model sees on the next request. There
/// was nothing to preserve by recording it late.
///
/// # Errors
///
/// Fails if either record is refused. The caller treats that as the turn failing:
/// half an answer recorded is not an answer.
async fn flush_assistant(
    journal: &Journal<'_>,
    message_id: &MessageId,
    thought_id: &MessageId,
    message: &str,
    reasoning: &str,
) -> Result<(), RecordError> {
    if !reasoning.is_empty() {
        journal
            .record(
                Some(thought_id.clone()),
                ResponseItem::Reasoning {
                    content: reasoning.to_owned(),
                },
                None,
            )
            .await?;
    }
    if !message.is_empty() {
        journal
            .record(
                Some(message_id.clone()),
                ResponseItem::Message {
                    role: Role::Assistant,
                    content: message.to_owned(),
                },
                None,
            )
            .await?;
    }
    Ok(())
}

/// Records one tool call this step will run.
///
/// Recorded before the step's usage and before the tool runs: a log cut short
/// by a crash still says what the model asked for, and an unanswered call is
/// the one shape a model API will reject on resume.
///
/// # Errors
///
/// Fails if the call could not be recorded.
async fn record_tool_call(
    journal: &Journal<'_>,
    call: &PendingToolCall,
    arguments: &serde_json::Value,
) -> Result<(), RecordError> {
    journal
        .record(
            None,
            ResponseItem::FunctionCall {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
            Some(Event::ToolCallBegin {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: arguments.clone(),
            }),
        )
        .await
}

/// Executes one tool call whose request is already recorded.
///
/// # Errors
///
/// Fails if the result could not be recorded. The tool itself does not fail
/// this way: a tool that ran and failed returns an outcome, and that outcome
/// is recorded like any other.
async fn run_recorded_tool_call(
    journal: &Journal<'_>,
    tools: &ToolRegistry,
    call: &PendingToolCall,
    arguments: serde_json::Value,
    cancel: tokio_util::sync::CancellationToken,
    sandbox: &srud_sandbox::SandboxPolicy,
) -> Result<(), RecordError> {
    let ctx = ToolContext {
        cwd: journal.session().cwd().to_path_buf(),
        cancel: cancel.clone(),
        sandbox: sandbox.clone(),
        jobs: journal.session().jobs().clone(),
    };
    let outcome = match tools.dispatch(&call.name, &ctx, arguments).await {
        Ok(outcome) => outcome,
        Err(ToolError::NotFound(name)) => ToolOutcome::failure(failure_text(
            format!("There is no tool named `{name}`."),
            Some("Call one of the tools listed above. Nothing was run."),
        )),
        Err(err) => ToolOutcome::failure(failure_text(
            format!("The arguments were rejected before anything ran: {err}"),
            Some("Nothing was run. Fix the arguments and call the tool again."),
        )),
    };

    journal
        .record_result(call.call_id.clone(), call.name.clone(), outcome)
        .await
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

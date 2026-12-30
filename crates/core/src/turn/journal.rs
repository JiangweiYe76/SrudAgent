use std::sync::atomic::{AtomicU32, Ordering};

use crate::client::TokenUsage;
use crate::session::Session;
use crate::session_event::{MessageId, StepTiming};
use crate::session_log::{entry_for, entry_in_step, RecordError, SessionLog};
use crate::tools::ToolOutcome;
use crate::types::{Event, EventSink, ResponseItem, TurnEndReason, TurnId};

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
                images: outcome.images.clone(),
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
    /// Written once per session, before the first request the model reads it in,
    /// rather than as part of any turn's conversation: it is the session's prefix,
    /// and a reader should not have to know that only the first turn's copy counts.
    ///
    /// # Errors
    ///
    /// If the log refuses the record. The turn has already opened and announced
    /// its input by the time the instruction is settled, so the caller closes it
    /// with an error before reporting.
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

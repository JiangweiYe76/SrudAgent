use chrono::Local;
use tokio_util::sync::CancellationToken;

use crate::client::ModelClient;
use crate::context;
use crate::permission::PermissionGate;
use crate::prompt;
use crate::session::{ActiveTurnGuard, Session};
use crate::session_log::{RecordError, SessionLog};
use crate::tools::ToolRegistry;
use crate::types::{Event, EventSink, ResponseItem, TurnEndReason, TurnId, TurnInput};
use srud_sandbox::{SandboxLevel, SandboxPolicy};

use super::drive::drive;
use super::instructions;
use super::{Journal, TurnError, TurnResult};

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
#[derive(Clone, Copy)]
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
    /// How many read-only tool calls a step runs at the same time.
    ///
    /// Writes, executions, network calls, and tools of unknown risk always run
    /// one at a time; only consecutive read-only calls are batched. The value
    /// is clamped to `1..=MAX_PARALLEL_TOOL_CALLS`.
    pub max_parallel_tool_calls: usize,
    /// Asked before a tool call whose risk is not `ReadOnly`: a write, a
    /// command, a network call, or a tool that declares no risk.
    ///
    /// `None` lets every tool run, which is the behaviour a host without an
    /// approval flow wants. Read-only tools never ask either way.
    pub gate: Option<&'a dyn PermissionGate>,
}

impl Default for TurnOptions<'_> {
    fn default() -> Self {
        Self {
            opening: None,
            sections: &[],
            model: None,
            wake: false,
            max_parallel_tool_calls: super::DEFAULT_MAX_PARALLEL_TOOL_CALLS,
            gate: None,
        }
    }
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
    let opened = open_turn(
        session,
        input,
        OpenOptions {
            opening: options.opening,
            model: options.model,
            wake: options.wake,
        },
        Some(options.sections),
        log,
        sink,
    )
    .await?;
    opened
        .run(
            options.sections,
            client,
            tools,
            options.max_parallel_tool_calls,
            options.gate,
        )
        .await
}

/// What opening a turn is told before the parts its model request needs.
#[derive(Clone, Copy)]
pub struct OpenOptions<'a> {
    /// The history mark this turn answers, when its input is already recorded.
    pub opening: Option<usize>,
    /// The model this turn runs on, as the model itself should read it.
    ///
    /// Written into the session's opening context block, and reported as a
    /// change on the first turn that runs under a different one.
    pub model: Option<&'a str>,
    /// Whether this turn answers background job completions instead of a user
    /// message.
    pub wake: bool,
}

/// Opens a turn: records and announces what it answers, and returns the handle
/// that runs its requests.
///
/// What the model request needs beyond the input — the instruction blocks and
/// the tool set — is not an argument here. A caller that cannot name them yet
/// awaits whatever supplies them between this call and [`StartedTurn::run`],
/// while the turn's context block and input are already recorded and on the
/// wire.
///
/// `sections` are the blocks the turn settles its instruction with, when they
/// are known. `None` is for a turn that opens a session whose blocks no earlier
/// turn has settled: nothing is compared against them on that turn, so the
/// opening does not need them and the caller passes the blocks to
/// [`StartedTurn::run`] instead.
///
/// # Errors
///
/// As [`run_turn`].
pub async fn open_turn<'a>(
    session: &'a Session,
    input: TurnInput,
    options: OpenOptions<'_>,
    sections: Option<&[prompt::Section]>,
    log: &'a dyn SessionLog,
    sink: &'a dyn EventSink,
) -> Result<StartedTurn<'a>, TurnError> {
    let guard = session.begin_turn().ok_or(TurnError::Busy)?;
    let cancel = guard.cancellation();
    let turn_id = session.allocate_turn();
    let journal = Journal::new(session, log, sink, turn_id);

    // The sandbox level is read once, at the turn's start. A setting changed
    // while this turn is running applies to the next one, so every tool call in
    // this turn runs under the same boundary.
    let sandbox_level = journal.session().sandbox();
    let sandbox = sandbox_level.policy(journal.session().cwd());

    // Recomputed every turn: a skill or a server can appear or vanish between
    // turns, and the instruction the model was sent cannot say so. The request
    // keeps the settled text regardless.
    //
    // A session restored from a log holds the instruction but not the blocks it
    // was rendered from, so its first turn takes the current render as the
    // baseline rather than reporting every block as new.
    let now = Local::now();
    let (previous, previous_model, previous_sandbox, last_time) = {
        let state = journal.session().state();
        (
            state.sections().map(<[_]>::to_vec),
            state
                .model_label()
                .map(str::to_owned)
                .or_else(|| context::last_model(state.history())),
            context::last_sandbox(state.history()),
            context::last_time(state.history()),
        )
    };
    let built = sections.map(|sections| instructions::build(journal.session().cwd(), sections));
    if previous.is_some() {
        debug_assert!(
            built.is_some(),
            "a session with settled blocks names the sections it renders"
        );
    }
    let mut changes = match (previous.as_deref(), built.as_ref()) {
        (Some(previous), Some(current)) => {
            prompt::context_changes(previous, &current.blocks, last_time, now)
        }
        _ => Vec::new(),
    };
    let model = options.model;
    if let (Some(previous), Some(current)) = (previous_model.as_deref(), model) {
        if previous != current {
            changes.push(prompt::ContextChange::ModelChanged {
                name: current.to_owned(),
            });
        }
    }
    if previous_sandbox.unwrap_or(sandbox_level) != sandbox_level {
        changes.push(prompt::ContextChange::SandboxChanged {
            mode: sandbox_level,
        });
    }

    // Everything the turn answers with is recorded before it is announced. Any
    // failure here leaves a turn that opened in the log and never closed, which
    // every later reader would treat as unfinished — so the openings are handled
    // together, and a failure in either closes the turn before reporting.
    let opened = if options.wake {
        open_wake(&journal, &changes).await
    } else {
        match options.opening {
            Some(_) => reopen(&journal).await.map(|()| Opened::Answered),
            None => open(&journal, &input, &changes, model, sandbox_level)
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

    Ok(StartedTurn {
        session,
        sink,
        journal,
        _guard: guard,
        cancel,
        turn_id,
        sandbox,
        opened,
        model: model.map(str::to_owned),
        built,
    })
}

/// A turn whose opening is recorded and announced, waiting for the parts its
/// model request needs.
///
/// A handle dropped without [`StartedTurn::run`] releases the session for the
/// next turn and leaves the turn open in the log; [`StartedTurn::run`] is what
/// closes it.
pub struct StartedTurn<'a> {
    session: &'a Session,
    sink: &'a dyn EventSink,
    journal: Journal<'a>,
    /// Held for the turn's life: dropping it frees the session's turn slot.
    _guard: ActiveTurnGuard<'a>,
    cancel: CancellationToken,
    turn_id: TurnId,
    sandbox: SandboxPolicy,
    opened: Opened,
    /// The model label this turn names to the model.
    model: Option<String>,
    /// The blocks built when the caller named the sections at open.
    built: Option<instructions::Instructions>,
}

impl StartedTurn<'_> {
    /// Settles the instruction and runs the turn's requests.
    ///
    /// `sections` are the blocks the instruction is built from: those named at
    /// open are used as they are, and this call renders them from `sections`
    /// only when open was given none.
    ///
    /// # Errors
    ///
    /// [`TurnError::Unrecordable`] if the log refused the instruction record.
    pub async fn run(
        self,
        sections: &[prompt::Section],
        client: &dyn ModelClient,
        tools: &ToolRegistry,
        max_parallel_tool_calls: usize,
        gate: Option<&dyn PermissionGate>,
    ) -> Result<TurnResult, TurnError> {
        let StartedTurn {
            session,
            sink,
            journal,
            _guard,
            cancel,
            turn_id,
            sandbox,
            opened,
            model,
            built,
        } = self;

        // The instruction is rendered once and handed down, rather than rebuilt
        // inside `drive`, so the instruction recorded and the instruction sent
        // come from one value. A log holding a different prefix from the one
        // sent is worse than no log at all.
        let instructions = built.unwrap_or_else(|| instructions::build(session.cwd(), sections));
        let blocks = instructions.blocks;
        let rendered = instructions.rendered;
        // Read before the record below: a guard held across the await would make
        // the turn's future non-`Send`, and the state lock must not span an await
        // anyway.
        let settled = session.state().instruction().map(str::to_owned);
        let instruction = match settled {
            Some(settled) => settled,
            None => {
                // Written once per session, before the first request the model
                // reads it in. A log restored without one gets it on the next
                // turn; the reader takes the last record either way.
                if let Err(err) = journal.record_system(&rendered).await {
                    let _ = journal.end(TurnEndReason::Error, None).await;
                    return Err(TurnError::Unrecordable(err));
                }
                session.state().set_instruction(rendered.clone());
                rendered
            }
        };
        {
            let mut state = session.state();
            state.set_sections(blocks);
            state.set_model_label(model);
        }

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

        let policy = super::step::StepPolicy {
            sandbox: &sandbox,
            max_parallel_tool_calls,
            gate,
        };
        let failure = drive(&journal, client, tools, &cancel, &instruction, policy).await;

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
    sandbox: SandboxLevel,
) -> Result<(), RecordError> {
    journal.open_turn().await?;

    // Where this session runs is recorded once, in front of the first thing said
    // in it. The directory is the same for every turn, so a block ahead of each
    // one is read again for nothing — and its time is then the time the session
    // began rather than the time of the turn being answered. No event is emitted
    // for it: it is context, not something the user said.
    if journal.session().state().is_empty() {
        record_context(
            journal,
            context::item(journal.session().cwd(), model, sandbox),
        )
        .await?;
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
pub(super) async fn drain_steers(journal: &Journal<'_>) -> Result<(), RecordError> {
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
pub(super) async fn drain_job_notices(journal: &Journal<'_>) -> Result<(), RecordError> {
    let notices = journal.session().jobs().take_notices();
    if notices.is_empty() {
        return Ok(());
    }
    record_context(journal, context::job_result_item(&notices)).await
}

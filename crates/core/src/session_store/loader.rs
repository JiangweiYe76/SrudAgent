use std::io;
use std::path::{Path, PathBuf};

use srud_sandbox::SandboxLevel;

use crate::context;
use crate::session_event::SessionEvent;
use crate::types::{ResponseItem, Role, SessionId, TurnEndReason, TurnId};

use super::read::{read, ReadLog};

/// A session rebuilt from its log.
///
/// A log is a sequence of events; a session needs the history the model saw, and
/// a client being shown the session needs the conversation it was part of. Those
/// are not the same list — the env-context block is in one and not the other — so
/// both are built here rather than left to each caller to filter, and the repairs
/// that make them usable are decided once.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    /// The session the log names.
    pub session_id: SessionId,
    /// The directory the session works in.
    pub cwd: PathBuf,
    /// The format version the log was written at.
    ///
    /// Carried rather than checked: a newer log is read for what this build
    /// understands and the rest skipped, so the session is partially recovered
    /// instead of refused.
    pub version: u32,
    /// The title, as last set.
    pub title: Option<String>,
    /// The model the session runs on, as last chosen.
    ///
    /// Carried rather than resolved: the log says what the session ran on, and a
    /// provider that has since been deleted does not change what already
    /// happened. A caller offering the choice again is the one that decides how
    /// to present a reference that no longer resolves.
    pub model: Option<String>,
    /// The thinking level the session sends, as last chosen. `None` when the
    /// session never chose one, or when thinking stopped being controlled.
    pub thinking: Option<String>,
    /// The system instruction the log says was sent, as last recorded.
    ///
    /// A session started again from this log keeps this instruction rather than
    /// rendering a new one: it is the front of the request prefix, and the
    /// conversation it continues was cached on these bytes.
    pub instruction: Option<String>,
    /// The sandbox level the session runs under, as last chosen.
    pub sandbox: SandboxLevel,
    /// Whether the session asks before a tool that is not read-only, as last
    /// chosen. `true` when the log holds no record for it.
    pub approval: bool,
    /// The history the model should see next, oldest first.
    pub history: Vec<ResponseItem>,
    /// What a client replaying the session should be shown, oldest first.
    pub conversation: Vec<SessionEvent>,
    /// The summary the history was compacted into, when a compaction happened.
    ///
    /// The records before the compaction are not part of the history, but they
    /// are still replayed: the model no longer reads those turns, and a reader
    /// may still want them.
    pub compaction: Option<String>,
    /// How many turns a replayed conversation has before the compaction.
    ///
    /// A client places the summary after them: everything before is kept for
    /// reading, and everything after is what the model still receives.
    pub compaction_after_turns: Option<u32>,
    /// How each turn ended, oldest first.
    ///
    /// A client being shown a session has no `session/prompt` response to close
    /// its turns, so the ends are read from here: a turn left without an end
    /// record is in [`repairs`], and its reason is the one written there.
    pub turn_ends: Vec<TurnEnd>,
    /// Records to append before the session runs again, closing what the log left
    /// open.
    pub repairs: Vec<SessionEvent>,
    /// The turn id the session hands out next.
    ///
    /// Read from the log rather than restarted at one: turn ids are the session's
    /// running turn number, so a resumed session has to continue after the last
    /// turn the log holds.
    pub next_turn: TurnId,
}

/// How one recorded turn ended.
///
/// The reason and the model client's words travel together because a reader is
/// told both at once: a client replaying a session shows the failure where the
/// answer would have been, and needs the sentence next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    /// Which turn.
    pub turn_id: TurnId,
    /// Why it stopped.
    pub reason: TurnEndReason,
    /// The failure as the model client reported it, when it said anything.
    pub error: Option<String>,
}

/// Why a log could not be rebuilt into a session.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The log could not be read.
    #[error("cannot read the session log: {0}")]
    Io(#[from] io::Error),

    /// The log holds no session record, so it names no session.
    #[error("the session log has no session record")]
    NoSession,
}

/// Reads a session's log and rebuilds the session it describes.
///
/// For a session that stopped. What its log is missing was lost, so it is
/// repaired; a session that is still open wants [`load_running`], where what is
/// missing has simply not happened yet.
///
/// # Errors
///
/// Fails if the log cannot be read, or if it holds no session record — without
/// one there is no id and no directory to work in.
pub async fn load(path: impl AsRef<Path>) -> Result<Loaded, LoadError> {
    rebuild(&read(path).await?, true)
}

/// The turn number a log's session has reached, one past its highest.
///
/// Every record that names a turn counts, including turns that were discarded:
/// a discarded number is not handed out again, or a new turn would inherit the
/// record that took the old one back.
fn next_turn_of(log: &ReadLog) -> TurnId {
    let highest = log
        .entries
        .iter()
        .filter_map(|entry| entry.event.turn_id())
        .map(|id| id.0)
        .max()
        .unwrap_or(0);
    TurnId(highest.saturating_add(1))
}

/// Rebuilds a session that has not stopped.
///
/// Nothing is repaired: a turn with no end is one still running, and a call with
/// no result is one still out. This is what a client loading a session another
/// client already has open is shown.
///
/// # Errors
///
/// As [`load`].
pub async fn load_running(path: impl AsRef<Path>) -> Result<Loaded, LoadError> {
    rebuild(&read(path).await?, false)
}

/// Rebuilds the session a log describes.
///
/// `stopped` says whether a log that stops mid-turn is read as a session that
/// stopped, and so needs its gaps repaired, or as one that is still going.
pub(super) fn rebuild(log: &ReadLog, stopped: bool) -> Result<Loaded, LoadError> {
    let Some((session_id, cwd, version)) =
        log.entries.iter().find_map(|entry| match &entry.event {
            SessionEvent::Session {
                session_id,
                cwd,
                version,
            } => Some((*session_id, cwd.clone(), *version)),
            _ => None,
        })
    else {
        return Err(LoadError::NoSession);
    };

    // The summary the last compaction stood in for the history, when one ran.
    // The last compaction, and where its record sits. The summary stands in for
    // the history before it, while the conversation before it is still replayed:
    // the model no longer reads those turns, but a reader may still want them.
    let compaction_at = log
        .entries
        .iter()
        .rposition(|entry| matches!(entry.event, SessionEvent::Compaction { .. }));
    let compaction = compaction_at.and_then(|index| match &log.entries[index].event {
        SessionEvent::Compaction { summary } => Some(summary.clone()),
        _ => None,
    });

    let mut title = None;
    // The model the session runs on, as last chosen. Read here for the same
    // reason the title is: it changes after the session exists, so the last
    // record is the only one that says what is true now.
    let mut model = None;
    // The thinking level the session sends, as last chosen. Same rule: the last
    // record is what is true now.
    let mut thinking = None;
    // The system instruction, as last recorded. The last one wins: the format
    // allows a later record to replace a changed instruction, and a reader
    // rebuilding a request takes the one that was sent last.
    let mut instruction = None;
    // The sandbox level the session runs under, as last chosen. An absent record
    // means the session never wrote one, and the default level applies.
    let mut sandbox = SandboxLevel::default();
    // Whether the session asks before a non-read-only tool, as last chosen. An
    // absent record means the default applies: asking.
    let mut approval = true;
    // Every recorded entry, with the turn it was written in and where it sits.
    let mut items: Vec<(usize, TurnId, &SessionEvent)> = Vec::new();
    let mut turn_ends: Vec<TurnEnd> = Vec::new();
    let mut discarded: Vec<TurnId> = Vec::new();

    for (index, entry) in log.entries.iter().enumerate() {
        match &entry.event {
            SessionEvent::Title { title: last } => title = last.clone(),
            SessionEvent::Model { model: last } => model = last.clone(),
            SessionEvent::Thinking { level } => thinking = level.clone(),
            SessionEvent::System { content } => instruction = Some(content.clone()),
            SessionEvent::Sandbox { mode } => sandbox = *mode,
            SessionEvent::Approval { ask } => approval = *ask,
            // What the record says travels in `compaction` above; the record
            // itself is only the boundary history stops at.
            SessionEvent::Compaction { .. } => {}
            SessionEvent::TurnEnded {
                turn_id,
                reason,
                error,
            } => {
                // A turn ends once. A log carrying a second end for one is
                // damaged, and the first is the one that says what happened, so
                // a client is never shown two reasons for the same turn.
                if !turn_ends.iter().any(|end| end.turn_id == *turn_id) {
                    turn_ends.push(TurnEnd {
                        turn_id: *turn_id,
                        reason: *reason,
                        error: error.clone(),
                    });
                }
            }
            SessionEvent::TurnDiscarded { turn_id } => discarded.push(*turn_id),
            // Usage and step boundaries are not history — `history_item` keeps
            // them out of what the model is re-sent — but they belong to the
            // conversation: a client replaying the session wants each step's
            // cost and boundaries where they happened.
            SessionEvent::Item { turn_id, .. }
            | SessionEvent::UsageRecorded { turn_id, .. }
            | SessionEvent::StepStarted { turn_id, .. }
            | SessionEvent::StepEnded { turn_id, .. } => {
                items.push((index, *turn_id, &entry.event));
            }
            SessionEvent::Session { .. } | SessionEvent::TurnStarted { .. } => {}
        }
    }

    let mut kept: Vec<(usize, &SessionEvent)> = Vec::new();
    // The turns an entry still in the history belongs to, in the order they
    // appear: the only turns a reader can still be missing the end of.
    let mut held: Vec<TurnId> = Vec::new();
    // Set once a discarded turn's answer begins: everything from there on is
    // output that turn produced, and stops being read. Later turns still written
    // are their own history, and keep it.
    let mut cutting = false;
    for (index, turn_id, event) in &items {
        // A discarded turn gives back the message it answered and every image
        // that came with it, and nothing else. Its first other entry is the one
        // point in the history where what it was asked ends and what it answered
        // begins, so the cut is taken there rather than counted. A turn that
        // answered nothing gives nothing back: what it was asked stays, and there
        // is nothing after it to cut.
        let mine = discarded.contains(turn_id);
        let asked = !matches!(
            event,
            SessionEvent::StepStarted { .. } | SessionEvent::StepEnded { .. }
        ) && matches!(
            event.history_item(),
            None | Some(ResponseItem::Message {
                role: Role::User,
                ..
            }) | Some(ResponseItem::Image { .. })
        );
        // Nothing of a discarded turn is held, whether or not it was asked:
        // keeping the question is what lets the turn that replaces it answer the
        // same words, and closing the turn it came from would close a turn the
        // conversation no longer has.
        if !mine {
            cutting = false;
            kept.push((*index, event));
        } else if asked && !cutting {
            kept.push((*index, event));
        } else {
            cutting = true;
            continue;
        }
        if !held.contains(turn_id) {
            held.push(*turn_id);
        }
    }
    held.retain(|id| !discarded.contains(id));

    // Turns the log opened and never closed. A turn's end record can fail to
    // write while the turn itself still ends, so more than one can be open. Only
    // turns that still have an entry in the history count: a turn that was
    // discarded wrote nothing a reader still holds, and closing it would put a
    // boundary in a conversation that no longer has the turn.
    let open: Vec<TurnId> = held
        .into_iter()
        .filter(|id| !turn_ends.iter().any(|end| end.turn_id == *id))
        .fold(Vec::new(), |mut open, id| {
            if !open.contains(&id) {
                open.push(id);
            }
            open
        });

    // A session that has not stopped has nothing to repair: what the log is
    // missing is what has not happened yet.
    let kept_events: Vec<&SessionEvent> = kept.iter().map(|(_, event)| *event).collect();
    let repairs = if stopped {
        repairs(&kept_events, &open)
    } else {
        Vec::new()
    };

    // A turn that only the repairs closed still ended, and a client replaying it
    // is told so: otherwise the last turn of an interrupted session would have no
    // reason and would look like it were still running.
    turn_ends.extend(repairs.iter().filter_map(|event| match event {
        SessionEvent::TurnEnded {
            turn_id,
            reason,
            error,
        } => Some(TurnEnd {
            turn_id: *turn_id,
            reason: *reason,
            error: error.clone(),
        }),
        _ => None,
    }));

    // The repairs that carry an item are part of both the history and the
    // conversation; the one that only closes a turn is in neither, since a turn
    // boundary is not something the model or the client is shown.
    let repair_items = repairs
        .iter()
        .filter(|event| event.history_item().is_some());

    // The model reads the summary in place of everything before the last
    // compaction; a client still sees that part of the conversation.
    let mut history: Vec<ResponseItem> = kept
        .iter()
        .filter(|(index, _)| compaction_at.is_none_or(|at| *index > at))
        .map(|(_, event)| *event)
        .chain(repair_items)
        .filter_map(|event| event.history_item().cloned())
        .collect();
    // The summary replaces everything the compaction took with it, and a fresh
    // env-context block opens the reduced history: the one the old history held
    // went in the summary, and the model still needs to know where it works.
    if let Some(summary) = &compaction {
        history.insert(0, context::summary_item(summary));
        history.insert(0, context::item(&cwd, None, sandbox));
    }
    // Context blocks are part of what a client is shown: they describe the
    // session, and a transcript that dropped them would lose what the model was
    // told about where and when it was working.
    let conversation: Vec<SessionEvent> = kept
        .iter()
        .map(|(_, event)| (*event).clone())
        .chain(
            repairs
                .iter()
                .filter(|event| event.history_item().is_some())
                .cloned(),
        )
        .collect();

    // How many completed turns a client has before the compaction marker: the
    // turns whose entries sit before the record.
    let compaction_after_turns = compaction_at.map(|at| {
        let mut seen = std::collections::HashSet::new();
        for (index, event) in &kept {
            if *index >= at {
                continue;
            }
            if let Some(turn_id) = event.turn_id() {
                seen.insert(turn_id);
            }
        }
        seen.len() as u32
    });

    Ok(Loaded {
        session_id,
        cwd,
        version,
        title,
        model,
        thinking,
        instruction,
        sandbox,
        approval,
        history,
        conversation,
        compaction,
        compaction_after_turns,
        turn_ends,
        repairs,
        next_turn: next_turn_of(log),
    })
}

/// The records that close what the log left open.
///
/// A log stops where the process did, so what is missing is what was never
/// written: a turn with no end, which a reader cannot tell from a turn still
/// running, and a tool call with no result, which most model APIs refuse. A call
/// that was answered is left alone, since a result is recorded immediately after
/// its call and anything later belongs to a turn that got that far.
fn repairs(items: &[&SessionEvent], open: &[TurnId]) -> Vec<SessionEvent> {
    let answered: std::collections::HashSet<&str> = items
        .iter()
        .filter_map(|event| match event.history_item() {
            Some(ResponseItem::FunctionCallOutput { call_id, .. }) => Some(call_id.as_str()),
            _ => None,
        })
        .collect();

    let mut repairs: Vec<SessionEvent> = items
        .iter()
        .filter_map(|event| match event.history_item() {
            Some(ResponseItem::FunctionCall { call_id, name, .. })
                if !answered.contains(call_id.as_str()) =>
            {
                Some(SessionEvent::item(
                    // The call's turn, which the call itself was recorded inside.
                    event.turn_id().expect("a call is recorded inside a turn"),
                    None,
                    ResponseItem::FunctionCallOutput {
                        call_id: call_id.clone(),
                        output: unanswered_text(name),
                        is_error: true,
                        images: Vec::new(),
                    },
                ))
            }
            _ => None,
        })
        .collect();

    // Last, so the log ends with the turns closed rather than with a record
    // inside one.
    repairs.extend(open.iter().map(|turn_id| SessionEvent::TurnEnded {
        turn_id: *turn_id,
        reason: TurnEndReason::Interrupted,
        // Nothing was reported: the turn was cut short, not refused.
        error: None,
    }));
    repairs
}

/// What the model is told about a call whose result never arrived.
///
/// Different from a tool that ran and failed: nothing ran, and saying which is
/// what keeps the model from retrying something that was already attempted.
///
/// Shared with the turn loop instead of duplicated: a call left open by a stop
/// and one left open by a crash are the same gap in the log, so they get the
/// same answer.
pub(crate) fn unanswered_text(name: &str) -> String {
    crate::tools::failure_text(
        format!("The `{name}` call did not finish. The session stopped before it returned."),
        Some("The tool may or may not have run. Check before calling it again."),
    )
}

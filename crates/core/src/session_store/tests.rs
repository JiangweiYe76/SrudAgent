use std::path::PathBuf;

use super::loader::rebuild;
use super::*;
use crate::session_event::{Logged, MessageId, SessionEvent};
use crate::types::{ResponseItem, SessionId, TurnEndReason, TurnId};

/// A path under the system temp directory, unique to this test.
fn temp_log(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "srud-session-log-{}-{name}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

/// An empty log at a fresh path, and the path to read it back from.
async fn fresh(name: &str) -> (SessionLogWriter, PathBuf) {
    let path = temp_log(name);
    let writer = SessionLogWriter::create(&path)
        .await
        .expect("a log to open");
    (writer, path)
}

/// A turn id for a test to record against.
fn turn() -> TurnId {
    TurnId(1)
}

#[tokio::test]
async fn an_image_is_recorded_as_a_file_reference() {
    let (writer, path) = fresh("attachment").await;
    let _ = std::fs::remove_dir_all(path.with_extension("attachments"));
    let item = ResponseItem::Image {
        mime: "image/png".into(),
        data: "YWJj".into(),
        file: None,
    };

    writer
        .record(&SessionEvent::item(turn(), None, item))
        .await
        .expect("the record is written");

    let line = tokio::fs::read_to_string(&path).await.expect("the log");
    assert!(!line.contains("YWJj"), "the bytes left the log");
    assert!(
        line.contains(".png"),
        "the line names the attachment: {line}"
    );

    let log = read(&path).await.expect("the log reads back");
    let SessionEvent::Item { item, .. } = &log.entries[0].event else {
        panic!("expected an item");
    };
    let ResponseItem::Image { data, .. } = item else {
        panic!("expected an image");
    };
    assert_eq!(data, "YWJj", "the bytes come back on read");
}

#[tokio::test]
async fn writes_one_json_object_per_line() {
    let (writer, path) = fresh("lines").await;
    let turn_id = turn();

    writer
        .record(&SessionEvent::session(
            SessionId::new(),
            PathBuf::from("/w"),
        ))
        .await
        .expect("the first record");
    writer
        .record_item(turn_id, None, &ResponseItem::assistant("hi"))
        .await
        .expect("a record");
    writer
        .end_turn(turn_id, TurnEndReason::Completed)
        .await
        .expect("the end");

    let text = std::fs::read_to_string(&path).expect("the log on disk");
    let lines: Vec<_> = text.lines().collect();

    assert_eq!(lines.len(), 3, "one line per record: {text}");
    for line in &lines {
        serde_json::from_str::<Logged>(line)
            .unwrap_or_else(|e| panic!("not a record: {line}: {e}"));
    }
    assert!(text.ends_with('\n'), "every record ends its line");
}

#[tokio::test]
async fn reads_back_what_was_written() {
    let (writer, path) = fresh("roundtrip").await;
    let turn_id = turn();
    let message_id = MessageId::new();

    writer
        .record(&SessionEvent::session(
            SessionId::new(),
            PathBuf::from("/w"),
        ))
        .await
        .expect("the first record");
    writer
        .record_item(
            turn_id,
            Some(message_id.clone()),
            &ResponseItem::assistant("hi"),
        )
        .await
        .expect("a record");
    writer
        .end_turn(turn_id, TurnEndReason::Completed)
        .await
        .expect("the end");

    let log = read(&path).await.expect("a log to read");

    assert!(log.skipped.is_empty(), "nothing skipped: {:?}", log.skipped);
    assert_eq!(log.entries.len(), 3);
    assert_eq!(log.entries[1].line, 2, "lines are numbered from one");
    let item = log.entries[1].event.history_item().unwrap();
    assert_eq!(item, &ResponseItem::assistant("hi"));
}

#[tokio::test]
async fn a_restarted_session_keeps_the_instruction_the_log_recorded() {
    // The instruction is the front of the request prefix, so a session
    // started again from its log must send the bytes it was cached on
    // rather than render a new one.
    let (writer, path) = fresh("instruction").await;
    writer
        .record(&SessionEvent::session(
            SessionId::new(),
            PathBuf::from("/w"),
        ))
        .await
        .expect("the first record");
    writer
        .record(&SessionEvent::system("# Role\n\nfirst"))
        .await
        .expect("an instruction");
    writer
        .record(&SessionEvent::system("# Role\n\nsecond"))
        .await
        .expect("a later instruction");

    let loaded = load(&path).await.expect("a log to read");

    assert_eq!(
        loaded.instruction.as_deref(),
        Some("# Role\n\nsecond"),
        "the reader takes the last instruction, as the format says"
    );
}

#[tokio::test]
async fn origin_reads_the_session_record_from_the_head() {
    let (writer, path) = fresh("origin").await;
    let id = SessionId::new();

    writer
        .record(&SessionEvent::session(id, PathBuf::from("/w")))
        .await
        .expect("the first record");
    writer
        .record_item(turn(), None, &ResponseItem::assistant("hi"))
        .await
        .expect("a record");

    let origin = origin(&path).await.expect("an origin");

    assert_eq!(origin.session_id, id);
    assert_eq!(origin.cwd, PathBuf::from("/w"));
}

#[tokio::test]
async fn origin_of_a_log_that_names_no_session_says_so() {
    // Only the session record can name the session, and this log never
    // wrote one: skipping what does not parse must not invent an answer.
    let (writer, path) = fresh("origin-missing").await;
    writer
        .record_item(turn(), None, &ResponseItem::assistant("hi"))
        .await
        .expect("a record");

    let error = origin(&path).await.expect_err("no session record");

    assert!(matches!(error, LoadError::NoSession), "{error:?}");
}

#[tokio::test]
async fn the_time_is_kept_to_the_millisecond() {
    // Truncated as it is taken, so the instant a reader gets back is the one
    // written. Compared against a captured `Logged::now`, this would race the
    // clock the writer reads.
    let (writer, path) = fresh("time-roundtrip").await;

    writer
        .record(&SessionEvent::system("# Role"))
        .await
        .expect("a record");

    let log = read(&path).await.expect("a log to read");
    let time = log.entries[0].time;
    assert_eq!(
        time.timestamp_subsec_nanos() % 1_000_000,
        0,
        "nothing below a millisecond survives: {time:?}"
    );
}

#[tokio::test]
async fn a_record_is_on_disk_before_the_write_returns() {
    // The ordering rule rests on this: whatever the caller does next, the
    // record is already readable by a fresh reader.
    let (writer, path) = fresh("durable").await;
    let turn_id = turn();

    writer
        .end_turn(turn_id, TurnEndReason::Completed)
        .await
        .expect("the end");

    // Read through a separate handle — not the writer — so this sees what
    // is on disk rather than what the writer still holds.
    let log = read(&path).await.expect("a log to read");
    assert_eq!(log.entries.len(), 1);
    assert!(matches!(
        log.entries[0].event,
        SessionEvent::TurnEnded {
            reason: TurnEndReason::Completed,
            ..
        }
    ));
}

#[tokio::test]
async fn an_unreadable_line_does_not_cost_the_others() {
    // The format is versioned. A newer build may write a record this one has
    // never heard of, and losing the whole session over it would make the
    // format un-extendable.
    let path = temp_log("skip");
    {
        let writer = SessionLogWriter::create(&path)
            .await
            .expect("a log to open");
        writer
            .end_turn(turn(), TurnEndReason::Completed)
            .await
            .expect("before");
    }

    // Appended rather than written over: the point is that a line this build
    // cannot read sits *between* records it can.
    let mut text = std::fs::read_to_string(&path).unwrap();
    // A line this build understands the envelope of, wrapping an event type it
    // has never heard of: the format is versioned, so this is what a newer
    // build's record looks like, not corruption.
    text.push_str(
        "{\"time\":\"2026-10-03T21:28:14.123Z\",\"event\":{\"type\":\"from_the_future\",\"payload\":{\"x\":1}}}\n",
    );
    text.push_str(&format!(
        "{{\"time\":\"2026-10-03T21:28:14.124Z\",\"event\":{{\"type\":\"turn_ended\",\"turn_id\":{},\"reason\":\"interrupted\"}}}}\n",
        turn()
    ));
    std::fs::write(&path, text).unwrap();

    let log = read(&path).await.expect("a log to read");

    assert_eq!(log.entries.len(), 2, "the two known records survive");
    assert_eq!(log.skipped.len(), 1);
    assert_eq!(log.skipped[0].line, 2, "reported by position");
    assert_eq!(log.skipped[0].reason, SkipReason::Unrecognised);
    // The record after the unreadable line is still read, so one bad line
    // costs that line and not the rest of the session.
    assert!(matches!(
        log.entries[1].event,
        SessionEvent::TurnEnded {
            reason: TurnEndReason::Interrupted,
            ..
        }
    ));
}

#[tokio::test]
async fn a_truncated_line_does_not_cost_the_others() {
    // A process that died mid-write leaves a partial last line. It is the
    // common case of the one above, and it must not read as corruption.
    let (writer, path) = fresh("truncated").await;
    writer
        .record(&SessionEvent::session(
            SessionId::new(),
            PathBuf::from("/w"),
        ))
        .await
        .expect("the first record");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("{\"type\":\"item\",\"turn_id\":\"not-fini");
    std::fs::write(&path, text).unwrap();

    let log = read(&path).await.expect("a log to read");

    assert_eq!(log.entries.len(), 1, "the complete record survives");
    assert_eq!(log.skipped.len(), 1);
    assert!(
        log.skipped[0].text.ends_with("not-fini"),
        "the raw text is kept"
    );
}

#[tokio::test]
async fn appends_rather_than_replacing() {
    // A second writer on the same log must extend it. Overwriting would
    // lose the session it was asked to record.
    let path = temp_log("append");
    let first = SessionLogWriter::create(&path)
        .await
        .expect("a log to open");
    first
        .end_turn(turn(), TurnEndReason::Completed)
        .await
        .expect("the first end");

    let second = SessionLogWriter::create(&path)
        .await
        .expect("the same log again");
    second
        .end_turn(turn(), TurnEndReason::Interrupted)
        .await
        .expect("the second end");

    let log = read(&path).await.expect("a log to read");
    assert_eq!(log.entries.len(), 2, "both records are present");
    assert!(matches!(
        log.entries[1].event,
        SessionEvent::TurnEnded {
            reason: TurnEndReason::Interrupted,
            ..
        }
    ));
}

#[tokio::test]
async fn the_trailing_newline_is_not_a_record() {
    let (writer, path) = fresh("trailing").await;
    writer
        .end_turn(turn(), TurnEndReason::Completed)
        .await
        .expect("the end");

    let log = read(&path).await.expect("a log to read");

    assert_eq!(log.entries.len(), 1, "one record, no phantom second line");
    assert!(
        log.skipped.is_empty(),
        "the empty line is not a skipped one: {:?}",
        log.skipped
    );
}

#[tokio::test]
async fn creates_the_directories_it_needs() {
    // The log lives under a dated directory, so the caller should not have to
    // build that path itself.
    let path = temp_log("nested")
        .join("2026")
        .join("10")
        .join("03")
        .join("session.jsonl");
    let writer = SessionLogWriter::create(&path)
        .await
        .expect("a log to open");
    writer
        .end_turn(turn(), TurnEndReason::Completed)
        .await
        .expect("the end");

    assert_eq!(writer.path(), path.as_path());
    assert!(path.is_file(), "the log is where it was asked for");
    if let Some(root) = path.ancestors().nth(3) {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// A log built from events, as a reader would have found them.
fn log_of(events: Vec<SessionEvent>) -> ReadLog {
    ReadLog {
        entries: events
            .into_iter()
            .enumerate()
            .map(|(index, event)| ReadEntry {
                line: index + 1,
                time: chrono::Utc::now(),
                event,
            })
            .collect(),
        skipped: Vec::new(),
    }
}

/// A session record naming a session that works in `/w`.
fn opening() -> SessionEvent {
    SessionEvent::session(SessionId::new(), PathBuf::from("/w"))
}

/// A user message, as the loop records one.
fn said(turn_id: TurnId, text: &str) -> SessionEvent {
    SessionEvent::item(turn_id, None, ResponseItem::user(text))
}

/// An assistant message, as the loop records one.
fn answered(turn_id: TurnId, text: &str) -> SessionEvent {
    SessionEvent::item(
        turn_id,
        Some(MessageId::new()),
        ResponseItem::assistant(text),
    )
}

/// How a turn ended, with nothing said about why.
fn ended(turn_id: TurnId, reason: TurnEndReason) -> TurnEnd {
    TurnEnd {
        turn_id,
        reason,
        error: None,
    }
}

#[test]
fn a_compaction_replaces_the_history_recorded_before_it() {
    let (first, second) = (TurnId(1), TurnId(2));
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "hello"),
        answered(first, "first answer"),
        SessionEvent::TurnEnded {
            turn_id: first,
            reason: TurnEndReason::Completed,
            error: None,
        },
        SessionEvent::compaction("## Goal\nfix"),
        SessionEvent::TurnStarted { turn_id: second },
        said(second, "again"),
        answered(second, "second answer"),
        SessionEvent::TurnEnded {
            turn_id: second,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.compaction.as_deref(), Some("## Goal\nfix"));
    assert_eq!(
        loaded.history.len(),
        4,
        "an env block and the summary, then what came after: {:?}",
        loaded.history
    );
    assert!(
        crate::context::is_item(&loaded.history[0]),
        "the env block opens the reduced history"
    );
    assert!(
        crate::context::is_item(&loaded.history[1]),
        "the summary is context rather than something the user said"
    );
    assert_eq!(loaded.history[2], ResponseItem::user("again"));
    assert_eq!(loaded.history[3], ResponseItem::assistant("second answer"));
    assert_eq!(loaded.compaction_after_turns, Some(1));
    assert!(
        loaded.conversation.iter().any(|event| matches!(
            event,
            SessionEvent::Item {
                item: ResponseItem::Message { content, .. },
                ..
            } if content == "hello"
        )),
        "a client still sees the turns the compaction replaced"
    );
    assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
    assert_eq!(loaded.next_turn, TurnId(3), "turn numbering continues");
}

#[test]
fn the_last_compaction_is_the_one_the_history_starts_from() {
    let (first, second) = (TurnId(1), TurnId(2));
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "first"),
        answered(first, "first answer"),
        SessionEvent::compaction("first summary"),
        SessionEvent::TurnStarted { turn_id: second },
        said(second, "second"),
        answered(second, "second answer"),
        SessionEvent::compaction("second summary"),
    ]);

    let loaded = rebuild(&log, false).expect("a session");

    assert_eq!(loaded.compaction.as_deref(), Some("second summary"));
    assert_eq!(
        loaded.history.len(),
        2,
        "only the later summary stands: {:?}",
        loaded.history
    );
    assert_eq!(
        loaded.compaction_after_turns,
        Some(2),
        "both turns came before the later compaction"
    );
}

#[test]
fn a_discarded_turn_gives_back_its_message_and_keeps_the_answer_out() {
    // What regenerate needs from a reload: the question the second turn
    // answered is there once, and neither version of the answer is.
    let (first, second) = (TurnId(1), TurnId(2));
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "hello"),
        answered(first, "a discarded answer"),
        SessionEvent::TurnEnded {
            turn_id: first,
            reason: TurnEndReason::Completed,
            error: None,
        },
        SessionEvent::turn_discarded(first),
        SessionEvent::TurnStarted { turn_id: second },
        answered(second, "the answer"),
        SessionEvent::TurnEnded {
            turn_id: second,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.history,
        vec![
            ResponseItem::user("hello"),
            ResponseItem::assistant("the answer")
        ],
        "the question is kept and the discarded answer is not"
    );
    assert_eq!(
        loaded
            .conversation
            .iter()
            .filter(|event| matches!(event, SessionEvent::Item { .. }))
            .count(),
        2,
        "and a client replaying the session is shown the same two messages"
    );
    assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
    assert_eq!(
        loaded.turn_ends,
        vec![
            ended(first, TurnEndReason::Completed),
            ended(second, TurnEndReason::Completed)
        ],
        "both turns ended, whether or not one of them still counts"
    );
}

#[test]
fn a_discarded_turn_takes_the_images_it_was_sent_with() {
    // The images are content the user attached rather than something the
    // turn produced, and they belong to the message the new turn answers.
    let (first, second) = (TurnId(1), TurnId(2));
    let image = ResponseItem::Image {
        mime: "image/png".into(),
        data: "AAAA".into(),
        file: None,
    };
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "look"),
        SessionEvent::item(first, None, image.clone()),
        answered(first, "a discarded answer"),
        SessionEvent::turn_discarded(first),
        SessionEvent::TurnStarted { turn_id: second },
        answered(second, "the answer"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.history,
        vec![
            ResponseItem::user("look"),
            image,
            ResponseItem::assistant("the answer")
        ]
    );
}

#[test]
fn a_discard_with_nothing_to_take_back_keeps_the_message() {
    // A turn that answered nothing — cut off before its first chunk, or
    // refused before it asked — leaves the user's message and the images
    // beside it as the only entries it wrote. Those are not its output.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
        SessionEvent::turn_discarded(turn_id),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.history, vec![ResponseItem::user("hello")]);
    assert_eq!(
        loaded.conversation.len(),
        1,
        "the message is the conversation: {:?}",
        loaded.conversation
    );
}

#[test]
fn a_discarded_turn_is_not_left_open() {
    // Its end record failed to write while the turn still ended. A reader
    // that closed it would put a boundary in a conversation the turn is no
    // longer part of.
    let (first, second) = (TurnId(1), TurnId(2));
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "hello"),
        answered(first, "an answer"),
        SessionEvent::turn_discarded(first),
        SessionEvent::TurnStarted { turn_id: second },
        answered(second, "the answer"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.repairs,
        vec![SessionEvent::TurnEnded {
            turn_id: second,
            reason: TurnEndReason::Interrupted,
            error: None,
        }],
        "only the turn that is still in the conversation is closed"
    );
    assert_eq!(
        loaded.history,
        vec![
            ResponseItem::user("hello"),
            ResponseItem::assistant("the answer")
        ]
    );
}

#[test]
fn the_env_context_block_survives_a_discard() {
    // Written ahead of the first message and never repeated, so a discard
    // that cut back past it would leave the model without where it is working.
    let (first, second) = (TurnId(1), TurnId(2));
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        SessionEvent::item(
            first,
            None,
            crate::context::item(
                std::path::Path::new("/w"),
                None,
                crate::SandboxLevel::default(),
            ),
        ),
        said(first, "hello"),
        answered(first, "a discarded answer"),
        SessionEvent::turn_discarded(first),
        SessionEvent::TurnStarted { turn_id: second },
        answered(second, "the answer"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert!(
        crate::context::is_item(&loaded.history[0]),
        "the block is still there: {:?}",
        loaded.history[0]
    );
    assert_eq!(loaded.history.len(), 3, "{:?}", loaded.history);
    assert_eq!(
        loaded.conversation.len(),
        3,
        "and a client is shown it too: {:?}",
        loaded.conversation
    );
}

#[test]
fn a_finished_turn_rebuilds_without_repairs() {
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
        SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.cwd, PathBuf::from("/w"));
    assert_eq!(loaded.version, crate::session_event::FORMAT_VERSION);
    assert_eq!(loaded.history, vec![ResponseItem::user("hello")]);
    assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
}

#[test]
fn a_log_that_stopped_mid_turn_is_closed_as_interrupted() {
    // Without the synthetic end, a reader cannot tell a turn that was
    // interrupted from one still running.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.repairs,
        vec![SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Interrupted,
            error: None,
        }]
    );
}

#[test]
fn every_turn_left_open_is_closed() {
    // A turn's end record can fail to write while the turn itself still ends,
    // so a log can carry more than one turn that never closed.
    let first = TurnId(1);
    let second = TurnId(2);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "one"),
        SessionEvent::TurnStarted { turn_id: second },
        said(second, "two"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.repairs,
        vec![
            SessionEvent::TurnEnded {
                turn_id: first,
                reason: TurnEndReason::Interrupted,
                error: None,
            },
            SessionEvent::TurnEnded {
                turn_id: second,
                reason: TurnEndReason::Interrupted,
                error: None,
            },
        ]
    );
}

#[test]
fn a_call_with_no_result_is_answered() {
    // A model API refuses a call nothing answered, so a resumed session could
    // not send a request at all without this.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        SessionEvent::item(
            turn_id,
            None,
            ResponseItem::FunctionCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            },
        ),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    let repaired = loaded
        .repairs
        .iter()
        .find_map(|event| event.history_item())
        .expect("an answer was supplied");
    match repaired {
        ResponseItem::FunctionCallOutput {
            call_id, is_error, ..
        } => {
            assert_eq!(call_id, "call_1");
            assert!(is_error, "nothing ran, so the answer says so");
        }
        other => panic!("expected a tool result: {other:?}"),
    }
    // And the answer is part of the history the model will read.
    assert!(
        loaded.history.iter().any(|item| matches!(
            item,
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "call_1"
        )),
        "{:?}",
        loaded.history
    );
}

#[test]
fn an_answered_call_is_left_alone() {
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        SessionEvent::item(
            turn_id,
            None,
            ResponseItem::FunctionCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            },
        ),
        SessionEvent::item(
            turn_id,
            None,
            ResponseItem::FunctionCallOutput {
                call_id: "call_1".into(),
                output: "contents".into(),
                is_error: false,
                images: Vec::new(),
            },
        ),
        SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
    assert_eq!(loaded.history.len(), 2);
}

#[test]
fn the_conversation_carries_the_context_block_and_the_reasoning() {
    // A client folds the context block into its own card, so a replay has to
    // carry it; reasoning is model-invisible but rendered by the client, so
    // the two projections are not each other's complement.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        SessionEvent::item(
            turn_id,
            None,
            crate::context::item(
                std::path::Path::new("/w"),
                None,
                crate::SandboxLevel::default(),
            ),
        ),
        said(turn_id, "hello"),
        SessionEvent::item(
            turn_id,
            Some(MessageId::new()),
            ResponseItem::Reasoning {
                content: "thinking".into(),
            },
        ),
        SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    // The model sees the context; the client is shown it as well.
    assert_eq!(loaded.history.len(), 3, "{:?}", loaded.history);
    let shown: Vec<&ResponseItem> = loaded
        .conversation
        .iter()
        .filter_map(SessionEvent::history_item)
        .collect();
    assert_eq!(
        shown.len(),
        3,
        "the context block is replayed first: {shown:?}"
    );
    assert!(
        crate::context::is_item(shown[0]),
        "the block a client folds into its own card: {shown:?}"
    );
    assert_eq!(shown[1], &ResponseItem::user("hello"));
    assert_eq!(
        shown[2],
        &ResponseItem::Reasoning {
            content: "thinking".into()
        },
        "reasoning is model-invisible but the client renders it"
    );
}

#[test]
fn usage_records_replay_to_the_client_but_never_to_the_model() {
    // A restart must not blank the session's costs: the records ride into
    // the replayed conversation. They stay out of the model's history,
    // which is what `history_item` decides.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
        SessionEvent::UsageRecorded {
            turn_id,
            step: None,
            usage: crate::client::TokenUsage {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            },
        },
        SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert!(
        loaded
            .conversation
            .iter()
            .any(|event| matches!(event, SessionEvent::UsageRecorded { .. })),
        "the client must be shown the step's cost"
    );
    assert_eq!(loaded.history.len(), 1, "{:?}", loaded.history);
}

#[test]
fn the_last_title_wins() {
    let log = log_of(vec![
        opening(),
        SessionEvent::title(Some("first".into())),
        SessionEvent::title(Some("second".into())),
        SessionEvent::title(None),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.title, None, "a cleared title clears it");
}

#[test]
fn the_last_model_wins() {
    // A session can be switched mid-conversation, so a rebuild that took the
    // first record would run the session on a model it stopped using.
    let log = log_of(vec![
        opening(),
        SessionEvent::model(Some("openai/gpt-4o".into())),
        SessionEvent::model(Some("deepseek/deepseek-chat".into())),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.model.as_deref(), Some("deepseek/deepseek-chat"));
}

#[test]
fn a_session_without_a_model_record_has_none() {
    // Not every log has one: a session that never had a model chosen, or one
    // written before this record existed, reads as "no model recorded" rather
    // than as some default.
    let log = log_of(vec![opening(), said(TurnId(1), "hello")]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.model, None);
}

#[test]
fn a_cleared_model_clears_it() {
    let log = log_of(vec![
        opening(),
        SessionEvent::model(Some("openai/gpt-4o".into())),
        SessionEvent::model(None),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.model, None);
}

#[test]
fn a_model_reference_is_not_resolved_on_the_way_out() {
    // The log says what the session ran on. A provider the user has since
    // deleted does not change what already happened, so the record is
    // returned as written rather than dropped or rewritten.
    let log = log_of(vec![
        opening(),
        SessionEvent::model(Some("deleted-provider/gone".into())),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.model.as_deref(), Some("deleted-provider/gone"));
}

#[test]
fn the_last_thinking_level_wins() {
    // The level can change independently of the model, so a rebuild takes the
    // last record rather than the first.
    let log = log_of(vec![
        opening(),
        SessionEvent::thinking(Some("high".into())),
        SessionEvent::thinking(Some("low".into())),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.thinking.as_deref(), Some("low"));
}

#[test]
fn a_cleared_thinking_level_clears_it() {
    let log = log_of(vec![
        opening(),
        SessionEvent::thinking(Some("high".into())),
        SessionEvent::thinking(None),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.thinking, None);
}

#[test]
fn a_session_without_a_thinking_record_has_none() {
    let log = log_of(vec![opening(), said(TurnId(1), "hello")]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.thinking, None);
}

#[test]
fn the_next_turn_continues_after_a_discarded_one() {
    // A discarded number is spent: the turn that replaces the answer must not
    // wear the id its predecessor's discard record names.
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: TurnId(1) },
        said(TurnId(1), "hello"),
        SessionEvent::turn_discarded(TurnId(1)),
        SessionEvent::TurnStarted { turn_id: TurnId(2) },
        said(TurnId(2), "again"),
        SessionEvent::TurnEnded {
            turn_id: TurnId(2),
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(loaded.next_turn, TurnId(3));
}

#[test]
fn a_log_with_no_turns_starts_at_the_first() {
    let loaded = rebuild(&log_of(vec![opening()]), true).expect("a session");

    assert_eq!(loaded.next_turn, TurnId(1));
}

#[test]
fn a_running_session_is_not_repaired() {
    // Loading a session another client already has open: the turn with no end
    // is one still running, not one that stopped, so nothing is invented for
    // it.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
    ]);

    let loaded = rebuild(&log, false).expect("a session");

    assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
    assert_eq!(loaded.history.len(), 1, "and nothing was added to it");
}

#[test]
fn a_log_with_no_session_record_names_no_session() {
    let log = log_of(vec![SessionEvent::system("# Role")]);

    assert!(matches!(rebuild(&log, true), Err(LoadError::NoSession)));
}

#[test]
fn every_turn_says_how_it_ended() {
    // A client being shown the session has no prompt response to close its
    // turns with, so each reason has to be readable from here.
    let first = TurnId(1);
    let second = TurnId(2);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id: first },
        said(first, "one"),
        SessionEvent::TurnEnded {
            turn_id: first,
            reason: TurnEndReason::Completed,
            error: None,
        },
        SessionEvent::TurnStarted { turn_id: second },
        said(second, "two"),
        SessionEvent::TurnEnded {
            turn_id: second,
            reason: TurnEndReason::Interrupted,
            error: None,
        },
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.turn_ends,
        vec![
            ended(first, TurnEndReason::Completed),
            ended(second, TurnEndReason::Interrupted),
        ],
        "in the order the turns ran"
    );
}

#[test]
fn a_turn_only_the_repairs_closed_still_says_it_ended() {
    // Without this the last turn of a session that stopped mid-turn would be
    // shown with no reason at all, and would look like it were still running.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
    ]);

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.turn_ends,
        vec![ended(turn_id, TurnEndReason::Interrupted)],
        "the reason the repair gives it"
    );
}

#[test]
fn a_running_turn_says_nothing_about_how_it_will_end() {
    // Its end has not happened yet, so inventing one would report a turn as
    // over that is not.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
    ]);

    let loaded = rebuild(&log, false).expect("a session");

    assert!(loaded.turn_ends.is_empty(), "{:?}", loaded.turn_ends);
}

#[test]
fn a_turn_that_ended_twice_is_counted_once() {
    // Nothing writes a second end, so a log carrying one is damaged. The first
    // is kept, so a client is shown one reason per turn however many the log
    // claims.
    let turn_id = TurnId(1);
    let log = log_of(vec![
        opening(),
        SessionEvent::TurnStarted { turn_id },
        said(turn_id, "hello"),
        SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Completed,
            error: None,
        },
    ]);
    let mut log = log;
    log.entries.push(ReadEntry {
        line: 4,
        time: chrono::Utc::now(),
        event: SessionEvent::TurnEnded {
            turn_id,
            reason: TurnEndReason::Interrupted,
            error: None,
        },
    });

    let loaded = rebuild(&log, true).expect("a session");

    assert_eq!(
        loaded.turn_ends,
        vec![ended(turn_id, TurnEndReason::Completed)]
    );
}

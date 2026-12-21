use super::replay::StepTimings;
use super::tool::tool_call;
use super::*;
use serde_json::json;
use srud_core::client::TokenUsage;
use srud_core::session_event::{SessionEvent, StepTiming};
use srud_core::tools::ToolOutcome;
use srud_core::types::{Event, ImagePart, ResponseItem, TurnEndReason};
use srud_protocol::acp::{
    ContentBlock, Notification, SessionId, SessionNotification, SessionUpdate, TextContent,
    ToolCallContent, ToolCallLocation, ToolCallStatus, ToolKind,
};
use srud_protocol::error::INVALID_PARAMS;

fn session_id() -> SessionId {
    SessionId::new("s-1")
}

fn notify(event: Event) -> Notification<SessionNotification> {
    to_notification(
        &session_id(),
        "turn-1",
        None,
        event,
        Some(128_000),
        &mut ToolDiffIndex::default(),
    )
    .expect("event maps to a notification")
}

#[test]
fn turn_started_and_complete_are_not_updates() {
    use srud_core::types::TurnId;
    let turn_id = TurnId(1);
    assert_eq!(
        to_session_update(
            Event::TurnStarted { turn_id },
            None,
            &mut ToolDiffIndex::default()
        ),
        Some(Err(Skipped::TurnStarted))
    );
    assert_eq!(
        to_session_update(
            Event::TurnComplete {
                turn_id,
                reason: TurnEndReason::Completed,
            },
            None,
            &mut ToolDiffIndex::default()
        ),
        Some(Err(Skipped::TurnComplete))
    );
    assert!(to_notification(
        &session_id(),
        "t",
        None,
        Event::TurnStarted { turn_id },
        None,
        &mut ToolDiffIndex::default()
    )
    .is_none());
}

#[test]
fn a_step_boundary_is_not_an_update_but_its_index_rides_on_the_events_inside() {
    use srud_core::types::TurnId;
    let turn_id = TurnId(1);
    assert!(
        to_notification(
            &session_id(),
            "t",
            Some(1),
            Event::StepStarted { turn_id, step: 1 },
            None,
            &mut ToolDiffIndex::default()
        )
        .is_none(),
        "a step boundary has no update of its own"
    );

    let n = to_notification(
        &session_id(),
        "t",
        Some(1),
        Event::AgentMessageDelta {
            message_id: None,
            delta: "hi".into(),
        },
        None,
        &mut ToolDiffIndex::default(),
    )
    .expect("a delta maps to a notification");
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(value["params"]["_meta"]["srud"]["stepIndex"], json!(1));
}

#[test]
fn a_replayed_item_carries_the_step_it_belongs_to() {
    use srud_core::session_event::MessageId;
    use srud_core::types::TurnId;
    let turn_id = TurnId(1);
    let event = SessionEvent::item_in_step(
        turn_id,
        2,
        Some(MessageId::new()),
        ResponseItem::assistant("second step"),
    );
    let n = replay_notification(
        &session_id(),
        &event,
        Some(128_000),
        &mut ToolDiffIndex::default(),
        &StepTimings::default(),
    )
    .expect("a replayed item is shown");
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(value["params"]["_meta"]["srud"]["stepIndex"], json!(2));
}

#[test]
fn a_context_block_travels_as_a_user_message() {
    let n = notify(Event::ContextBlock {
        content: "<env-context-update>\n  <skill-added>demo01: testing</skill-added>\n\
                  </env-context-update>"
            .into(),
    });
    let SessionUpdate::UserMessageChunk(chunk) = &n.params.as_ref().unwrap().update else {
        panic!("expected a user_message_chunk");
    };
    let ContentBlock::Text(text) = &chunk.content else {
        panic!("expected text");
    };

    assert!(
        text.text.contains("<skill-added>demo01"),
        "the block travels as the model read it: {}",
        text.text
    );
}

#[test]
fn a_replayed_context_block_is_shown_too() {
    use srud_core::types::TurnId;
    let event = SessionEvent::item(
        TurnId(1),
        None,
        srud_core::context::item(
            std::path::Path::new("/w"),
            None,
            srud_core::SandboxLevel::default(),
        ),
    );

    let n = replay_notification(
        &session_id(),
        &event,
        None,
        &mut ToolDiffIndex::default(),
        &StepTimings::default(),
    )
    .expect("a context block is shown");

    assert!(
        matches!(
            n.params.as_ref().unwrap().update,
            SessionUpdate::UserMessageChunk(_)
        ),
        "a client renders it as its own card, not as a message bubble"
    );
}

#[test]
fn a_usage_report_becomes_a_usage_update_with_the_breakdown_in_meta() {
    let usage = TokenUsage {
        input_tokens: 1_000,
        output_tokens: 250,
        cached_input_tokens: 800,
        cache_write_input_tokens: 0,
        reasoning_output_tokens: 40,
    };
    let n = notify(Event::UsageRecorded {
        step: 1,
        usage,
        timing: Some(StepTiming {
            first_token_ms: 1_200,
            decode_ms: 2_400,
        }),
    });
    let SessionUpdate::UsageUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected a usage_update");
    };
    assert_eq!(update.used, 1_250, "input plus output is the occupancy");
    assert_eq!(update.size, 128_000);
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(
        value["params"]["_meta"]["srud"]["usage"]["cachedInputTokens"],
        json!(800)
    );
    assert_eq!(
        value["params"]["_meta"]["srud"]["usage"]["reasoningOutputTokens"],
        json!(40)
    );
    assert_eq!(
        value["params"]["_meta"]["srud"]["timing"]["firstTokenMs"],
        json!(1_200)
    );
    assert_eq!(
        value["params"]["_meta"]["srud"]["timing"]["decodeMs"],
        json!(2_400)
    );
}

#[test]
fn a_replayed_usage_record_becomes_the_same_usage_update() {
    let turn_id = srud_core::types::TurnId(1);
    let event = SessionEvent::UsageRecorded {
        turn_id,
        step: Some(1),
        usage: TokenUsage {
            input_tokens: 500,
            output_tokens: 100,
            cached_input_tokens: 300,
            cache_write_input_tokens: 0,
            reasoning_output_tokens: 0,
        },
    };
    let n = replay_notification(
        &session_id(),
        &event,
        Some(128_000),
        &mut ToolDiffIndex::default(),
        &StepTimings::default(),
    )
    .expect("a replayed usage record is shown");
    let SessionUpdate::UsageUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected a usage_update");
    };
    assert_eq!(update.used, 600);
    assert_eq!(update.size, 128_000);
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(
        value["params"]["_meta"]["srud"]["usage"]["cachedInputTokens"],
        json!(300)
    );
    assert_eq!(
        value["params"]["_meta"]["srud"]["turnId"],
        json!(turn_id.to_string())
    );
    // Without a configured window the replayed record stays unshown, as
    // the live one would have.
    assert!(replay_notification(
        &session_id(),
        &event,
        None,
        &mut ToolDiffIndex::default(),
        &StepTimings::default()
    )
    .is_none());
}

#[test]
fn a_replayed_usage_record_carries_the_timing_of_the_step_it_closed() {
    // A step's timing is recorded on its end record, which the replay reads
    // after the usage record a client shows it with.
    let turn_id = srud_core::types::TurnId(1);
    let usage = SessionEvent::UsageRecorded {
        turn_id,
        step: Some(1),
        usage: TokenUsage::default(),
    };
    let ended = SessionEvent::StepEnded {
        turn_id,
        step: 1,
        timing: Some(StepTiming {
            first_token_ms: 1_200,
            decode_ms: 2_400,
        }),
    };
    let timings = step_timings(&[usage.clone(), ended]);

    let n = replay_notification(
        &session_id(),
        &usage,
        Some(128_000),
        &mut ToolDiffIndex::default(),
        &timings,
    )
    .expect("a replayed usage record is shown");
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(
        value["params"]["_meta"]["srud"]["timing"]["firstTokenMs"],
        json!(1_200)
    );
    assert_eq!(
        value["params"]["_meta"]["srud"]["timing"]["decodeMs"],
        json!(2_400)
    );
}

#[test]
fn a_replayed_image_becomes_a_user_message_chunk() {
    let event = SessionEvent::item(
        srud_core::types::TurnId(1),
        Some(srud_core::session_event::MessageId::new()),
        ResponseItem::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            file: None,
        },
    );
    let n = replay_notification(
        &session_id(),
        &event,
        Some(128_000),
        &mut ToolDiffIndex::default(),
        &StepTimings::default(),
    )
    .expect("a replayed image is shown");
    let SessionUpdate::UserMessageChunk(chunk) = &n.params.as_ref().unwrap().update else {
        panic!("expected a user_message_chunk");
    };
    let ContentBlock::Image(image) = &chunk.content else {
        panic!("expected an image block");
    };
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.data, "AAAA");
}

#[test]
fn a_usage_report_without_a_configured_window_is_not_shown() {
    assert_eq!(
        to_session_update(
            Event::UsageRecorded {
                step: 1,
                usage: TokenUsage::default(),
                timing: None,
            },
            None,
            &mut ToolDiffIndex::default()
        ),
        Some(Err(Skipped::NoContextWindow))
    );
    assert!(to_notification(
        &session_id(),
        "t",
        None,
        Event::UsageRecorded {
            step: 1,
            usage: TokenUsage::default(),
            timing: None,
        },
        None,
        &mut ToolDiffIndex::default()
    )
    .is_none());
}

#[test]
fn message_deltas_map_to_chunk_variants() {
    let n = notify(Event::AgentMessageDelta {
        message_id: None,
        delta: "hello".into(),
    });
    assert!(matches!(
        n.params.as_ref().unwrap().update,
        SessionUpdate::AgentMessageChunk(_)
    ));
    let n = notify(Event::AgentThoughtDelta {
        message_id: None,
        delta: "think".into(),
    });
    assert!(matches!(
        n.params.as_ref().unwrap().update,
        SessionUpdate::AgentThoughtChunk(_)
    ));
    let n = notify(Event::UserMessage {
        content: "hi".into(),
    });
    assert!(matches!(
        n.params.as_ref().unwrap().update,
        SessionUpdate::UserMessageChunk(_)
    ));
}

#[test]
fn a_named_tool_call_carries_no_input_and_leaves_the_status_at_pending() {
    // ACP's default status is `Pending`, documented as a call whose input is
    // still streaming, and it is skipped on the wire because it is the default.
    // So a client reads the absence as "not runnable yet" with no SrudAgent
    // extension involved.
    let n = notify(Event::ToolCallNamed {
        call_id: "tc_1".into(),
        name: "write".into(),
    });
    let value = serde_json::to_value(n.params.as_ref().unwrap()).unwrap();
    let SessionUpdate::ToolCall(call) = n.params.unwrap().update else {
        panic!("expected a tool_call");
    };

    assert_eq!(call.name.as_deref(), Some("write"));
    assert_eq!(call.raw_input, None, "no arguments have arrived yet");
    assert_eq!(call.status, ToolCallStatus::Pending);
    assert!(
        value.get("status").is_none(),
        "and so the field is absent rather than spelled out: {value}"
    );
    assert_eq!(value.get("rawInput"), None, "{value}");
}

#[test]
fn tool_call_begin_carries_input_and_in_progress_status() {
    let n = notify(Event::ToolCallBegin {
        call_id: "c1".into(),
        name: "echo".into(),
        arguments: json!({ "text": "hi" }),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("an update: the call was announced before it had arguments");
    };
    assert_eq!(update.fields.name.as_deref(), Some("echo"));
    assert_eq!(update.fields.status, Some(ToolCallStatus::InProgress));
    assert_eq!(update.fields.raw_input, Some(json!({ "text": "hi" })));
}

#[test]
fn a_replayed_call_arrives_whole_where_a_live_one_arrives_in_two() {
    // A replayed call comes from the log with nothing before it, so it is one
    // `tool_call`; live it is announced and then filled in. Both are well
    // formed, and the frontend handles each on its own terms.
    assert!(matches!(
        tool_call("c1".into(), "echo".into(), json!({ "text": "hi" })),
        SessionUpdate::ToolCall(_)
    ));
    let live = notify(Event::ToolCallBegin {
        call_id: "c1".into(),
        name: "echo".into(),
        arguments: json!({ "text": "hi" }),
    });
    assert!(matches!(
        live.params.unwrap().update,
        SessionUpdate::ToolCallUpdate(_)
    ));
}

#[test]
fn tool_call_end_maps_outcome_to_status_and_content() {
    let n = notify(Event::ToolCallEnd {
        call_id: "c1".into(),
        name: "echo".into(),
        result: ToolOutcome::success("out"),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(update.fields.raw_output, Some(json!({ "is_error": false })));

    let n = notify(Event::ToolCallEnd {
        call_id: "c1".into(),
        name: "echo".into(),
        result: ToolOutcome::failure("boom"),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
}

#[test]
fn tool_call_arguments_carry_the_presentation_fields() {
    let n = notify(Event::ToolCallBegin {
        call_id: "c1".into(),
        name: "edit".into(),
        arguments: json!({
            "path": "/home/maria/weather.py",
            "edits": [{ "old_string": "timeout = 0", "new_string": "timeout = 30" }],
        }),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(update.fields.kind, Some(ToolKind::Edit));
    assert_eq!(update.fields.title.as_deref(), Some("Edit weather.py"));
    assert_eq!(
        update.fields.locations,
        Some(vec![ToolCallLocation::new("/home/maria/weather.py")])
    );
    let Some(content) = &update.fields.content else {
        panic!("an edit call carries its diff");
    };
    let [ToolCallContent::Diff(diff)] = content.as_slice() else {
        panic!("one diff block per replacement: {content:?}");
    };
    assert_eq!(diff.path, std::path::Path::new("/home/maria/weather.py"));
    assert_eq!(diff.old_text.as_deref(), Some("timeout = 0"));
    assert_eq!(diff.new_text, "timeout = 30");

    // The wire spelling of the category is the protocol's snake_case.
    let value = serde_json::to_value(n.params.as_ref().unwrap()).unwrap();
    assert_eq!(value["update"]["kind"], json!("edit"));
}

#[test]
fn a_tool_result_resends_the_diffs_its_update_would_drop() {
    // A `tool_call_update` replaces the content collection, so the result
    // has to carry the diff blocks again or the settled call loses them.
    let mut diffs = ToolDiffIndex::default();
    let begin = to_session_update(
        Event::ToolCallBegin {
            call_id: "c1".into(),
            name: "edit".into(),
            arguments: json!({
                "path": "weather.py",
                "edits": [{ "old_string": "a", "new_string": "b" }],
            }),
        },
        None,
        &mut diffs,
    );
    assert!(begin.is_some());

    let end = to_session_update(
        Event::ToolCallEnd {
            call_id: "c1".into(),
            name: "edit".into(),
            result: ToolOutcome::success("done"),
        },
        None,
        &mut diffs,
    )
    .expect("an end maps")
    .expect("and is shown");
    let SessionUpdate::ToolCallUpdate(update) = &end else {
        panic!("expected ToolCallUpdate");
    };
    let Some(content) = &update.fields.content else {
        panic!("the settled call keeps its diff");
    };
    let [ToolCallContent::Diff(_), ToolCallContent::Content(text)] = content.as_slice() else {
        panic!("diffs first, then the output text: {content:?}");
    };
    assert!(
        matches!(text.content, ContentBlock::Text(_)),
        "the second block is the output"
    );
}

#[test]
fn a_tool_result_carries_images_after_its_text() {
    let n = notify(Event::ToolCallEnd {
        call_id: "c1".into(),
        name: "read_image".into(),
        result: ToolOutcome::success("loaded")
            .with_images(vec![ImagePart::inline("image/png", "AAAA")]),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected ToolCallUpdate");
    };
    let content = update.fields.content.as_ref().expect("the result content");
    let [ToolCallContent::Content(text), ToolCallContent::Content(image)] = content.as_slice()
    else {
        panic!("text first, then the image: {content:?}");
    };
    assert!(matches!(text.content, ContentBlock::Text(_)));
    let ContentBlock::Image(image) = &image.content else {
        panic!("expected an image block");
    };
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.data, "AAAA");
}

#[test]
fn a_write_call_reports_no_diff() {
    // A `write` replaces a whole file and its arguments do not say whether
    // one was there; a missing `oldText` claims "new file", which an
    // overwrite is not. No diff beats a diff that lies.
    let n = notify(Event::ToolCallBegin {
        call_id: "c1".into(),
        name: "write".into(),
        arguments: json!({ "path": "note.txt", "content": "hello" }),
    });
    let SessionUpdate::ToolCallUpdate(update) = &n.params.as_ref().unwrap().update else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(update.fields.content, Some(Vec::new()));
}

#[test]
fn a_named_call_reports_kind_before_the_arguments_arrive() {
    let n = notify(Event::ToolCallNamed {
        call_id: "tc_1".into(),
        name: "grep".into(),
    });
    let SessionUpdate::ToolCall(call) = &n.params.as_ref().unwrap().update else {
        panic!("expected a tool_call");
    };
    assert_eq!(call.kind, ToolKind::Search);
    assert_eq!(
        call.title, "Search",
        "no arguments yet: the verb stands in until they name a subject"
    );
}

#[test]
fn notification_carries_turn_id_under_meta_srud() {
    let n = notify(Event::AgentMessageDelta {
        message_id: None,
        delta: "x".into(),
    });
    let value = serde_json::to_value(&n).unwrap();
    assert_eq!(value["method"], json!("session/update"));
    assert_eq!(value["params"]["sessionId"], json!("s-1"));
    assert_eq!(value["params"]["_meta"]["srud"]["turnId"], json!("turn-1"));
    assert_eq!(
        value["params"]["update"]["sessionUpdate"],
        json!("agent_message_chunk")
    );
}

#[test]
fn prompt_outcome_matches_the_mapping_table() {
    use srud_protocol::acp::StopReason;
    let wire = prompt_outcome(TurnEndReason::Completed, None).unwrap();
    assert_eq!(wire.stop_reason, StopReason::EndTurn);
    assert_eq!(wire.meta, None);
    let wire = prompt_outcome(TurnEndReason::Interrupted, None).unwrap();
    assert_eq!(wire.stop_reason, StopReason::Cancelled);
    let wire = prompt_outcome(TurnEndReason::Blocked, None).unwrap();
    assert_eq!(wire.stop_reason, StopReason::EndTurn);
    assert_eq!(
        wire.meta
            .as_ref()
            .and_then(|m| m.turn_end_reason.as_deref()),
        Some("blocked")
    );
    let err = prompt_outcome(TurnEndReason::Error, None).unwrap_err();
    assert_eq!(i32::from(err.code), srud_protocol::error::INTERNAL_ERROR);
}

#[test]
fn a_failed_turn_carries_what_the_client_said() {
    // Without this the client can only say that something went wrong: the
    // reason the provider gave is the one thing that tells a rejected key
    // from an exhausted quota.
    let err = prompt_outcome(
        TurnEndReason::Error,
        Some("429 Too Many Requests: rate limit reached"),
    )
    .unwrap_err();

    assert_eq!(i32::from(err.code), srud_protocol::error::INTERNAL_ERROR);
    assert_eq!(err.message, "429 Too Many Requests: rate limit reached");
    assert_eq!(
        err.data,
        Some(serde_json::json!({
            "detail": "429 Too Many Requests: rate limit reached",
        }))
    );
}

#[test]
fn prompt_parts_accepts_text_images_and_resource_links_and_rejects_audio() {
    let blocks = vec![
        ContentBlock::Text(TextContent::new("hello")),
        ContentBlock::Image(srud_protocol::acp::ImageContent::new("d", "image/png")),
    ];
    let parts = prompt_parts(&blocks).unwrap();
    assert_eq!(parts.text, "hello");
    assert_eq!(
        parts.images,
        vec![srud_core::types::ImagePart::inline("image/png", "d")]
    );

    let blocks = vec![
        ContentBlock::Text(TextContent::new("look")),
        ContentBlock::ResourceLink(srud_protocol::acp::ResourceLink::new(
            "document.pdf",
            "file:///home/user/document.pdf",
        )),
    ];
    let parts = prompt_parts(&blocks).unwrap();
    assert_eq!(
        parts.text,
        "look\n[document.pdf](file:///home/user/document.pdf)"
    );

    let blocks = vec![
        ContentBlock::Text(TextContent::new("a")),
        ContentBlock::Audio(srud_protocol::acp::AudioContent::new("d", "audio/wav")),
    ];
    let err = prompt_parts(&blocks).unwrap_err();
    assert_eq!(i32::from(err.code), INVALID_PARAMS);
    assert!(err.message.contains("Audio"));
}

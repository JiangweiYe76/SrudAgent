//! Building the ACP updates that show a tool call.

use std::collections::HashMap;

use srud_protocol::acp::{
    ContentBlock, ImageContent, SessionUpdate, TextContent, ToolCall, ToolCallContent,
    ToolCallDiff, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};

/// The update announcing a tool call whose arguments are still arriving.
///
/// Carries no `rawInput` and leaves `status` at ACP's default, which is
/// `Pending` — documented as a call whose input is still streaming, and omitted
/// from the wire because it is the default. So a client reads the absence as
/// "this call is not runnable yet" without a SrudAgent extension, and a client
/// that has never heard of this update still gets a well-formed `tool_call` it
/// can show.
pub(super) fn tool_call_named(call_id: String, name: String) -> SessionUpdate {
    let title = tool_title(&name, &serde_json::Value::Null);
    SessionUpdate::ToolCall(
        ToolCall::new(call_id, title)
            .name(name.clone())
            .kind(tool_kind(&name)),
    )
}

/// The update announcing a tool call.
///
/// A `tool_call` rather than an update, for a client that has to handle this and
/// the replayed form of it as the same thing: a replayed call arrives whole, from
/// the log, with no earlier announcement to attach to. Live, [`tool_call_input`]
/// follows an announcement instead.
pub(super) fn tool_call(
    call_id: String,
    name: String,
    arguments: serde_json::Value,
) -> SessionUpdate {
    let title = tool_title(&name, &arguments);
    let kind = tool_kind(&name);
    let locations = tool_locations(&arguments);
    let content = tool_diffs(&name, &arguments);
    SessionUpdate::ToolCall(
        ToolCall::new(call_id, title)
            .name(name)
            .kind(kind)
            .status(ToolCallStatus::InProgress)
            .raw_input(arguments)
            .locations(locations)
            .content(content),
    )
}

/// The tool call a permission request names.
///
/// Carries the same title, kind and arguments as the call's own update, so a
/// client that shows the request can render it from the request alone.
pub(crate) fn permission_tool_call(
    call_id: String,
    name: String,
    arguments: serde_json::Value,
) -> ToolCallUpdate {
    let title = tool_title(&name, &arguments);
    let kind = tool_kind(&name);
    ToolCallUpdate::new(
        call_id,
        ToolCallUpdateFields::new()
            .name(name)
            .kind(kind)
            .title(title)
            .raw_input(arguments),
    )
}

/// The update carrying a named call's arguments, live.
///
/// An update rather than a second `tool_call`, because the call already exists:
/// `Event::ToolCallNamed` announced it before the arguments were whole. Sending
/// the whole call twice would leave a client that treats the update as creating
/// something with two of them.
pub(super) fn tool_call_input(
    call_id: String,
    name: String,
    arguments: serde_json::Value,
) -> SessionUpdate {
    let title = tool_title(&name, &arguments);
    let kind = tool_kind(&name);
    let locations = tool_locations(&arguments);
    let content = tool_diffs(&name, &arguments);
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        call_id,
        ToolCallUpdateFields::new()
            .name(name)
            .kind(kind)
            .title(title)
            .status(ToolCallStatus::InProgress)
            .locations(locations)
            .content(content)
            .raw_input(arguments),
    ))
}

/// The arguments as a client should read them.
///
/// The log keeps them as the model produced them — a string, so a crash preserves
/// exactly what was asked for — and a client renders the object. Arguments that do
/// not parse are sent as null rather than omitted: the call happened either way,
/// and the tool is the one that has to say the arguments were wrong.
pub(super) fn raw_arguments(arguments: &str) -> serde_json::Value {
    serde_json::from_str(arguments).unwrap_or(serde_json::Value::Null)
}

/// Diffs built from a call's arguments, held until its result message.
///
/// A `tool_call_update` replaces the content collection rather than extending
/// it, so the update settling a call would drop the diff blocks its arguments
/// message carried. The result re-sends those blocks alongside the output
/// text; this index is the memory that makes that possible, because the events
/// settling a call carry its output but not its arguments.
#[derive(Debug, Default)]
pub struct ToolDiffIndex {
    diffs: HashMap<String, Vec<ToolCallContent>>,
}

impl ToolDiffIndex {
    /// Calls without diffs store nothing, so the index holds only edits in
    /// flight.
    pub(super) fn store(&mut self, call_id: &str, diffs: Vec<ToolCallContent>) {
        if !diffs.is_empty() {
            self.diffs.insert(call_id.to_owned(), diffs);
        }
    }

    pub(super) fn take(&mut self, call_id: &str) -> Vec<ToolCallContent> {
        self.diffs.remove(call_id).unwrap_or_default()
    }
}

/// The presentation category of a tool, from its programmatic name.
///
/// ACP uses this only for display — icons and grouping — so a tool this build
/// does not know falls back to `Other` rather than being refused.
fn tool_kind(name: &str) -> ToolKind {
    match name {
        "read" => ToolKind::Read,
        "edit" | "write" => ToolKind::Edit,
        "shell" => ToolKind::Execute,
        "grep" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

/// A one-line title describing a call for a human reading the transcript.
///
/// Built from the tool name and whichever arguments have arrived: a call whose
/// arguments are still streaming is titled from its name alone, and the update
/// carrying the arguments refines the title. ACP holds `title` to be the
/// agent's own words about what it is doing, separate from the programmatic
/// `name`.
fn tool_title(name: &str, arguments: &serde_json::Value) -> String {
    let arg = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
    let file = |path: &str| {
        std::path::Path::new(path).file_name().map_or_else(
            || path.to_owned(),
            |part| part.to_string_lossy().into_owned(),
        )
    };
    match name {
        "read" => arg("path").map_or_else(|| "Read".to_owned(), |p| format!("Read {}", file(p))),
        "edit" => arg("path").map_or_else(|| "Edit".to_owned(), |p| format!("Edit {}", file(p))),
        "write" => arg("path").map_or_else(|| "Write".to_owned(), |p| format!("Write {}", file(p))),
        "shell" => arg("command").map_or_else(|| "Run".to_owned(), |c| format!("Run {}", clip(c))),
        "grep" => {
            arg("pattern").map_or_else(|| "Search".to_owned(), |p| format!("Search {}", clip(p)))
        }
        "skill" => arg("name").map_or_else(|| "Skill".to_owned(), |n| format!("Skill {n}")),
        _ => name.to_owned(),
    }
}

/// The part of a long command or pattern a title can show.
fn clip(text: &str) -> String {
    const MAX: usize = 48;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let head: String = text.chars().take(MAX).collect();
    format!("{head}...")
}

/// The file a call works on, as a jump anchor for the client.
fn tool_locations(arguments: &serde_json::Value) -> Vec<ToolCallLocation> {
    match arguments.get("path").and_then(serde_json::Value::as_str) {
        Some(path) if !path.is_empty() => vec![ToolCallLocation::new(path)],
        _ => Vec::new(),
    }
}

/// The file change an `edit` call makes, as ACP diff blocks.
///
/// One block per replacement, `oldText`/`newText` the matched and the
/// replacing text rather than the whole file: a client renders a diff of the
/// pair, and the arguments carry exactly these fragments. A `replace_all` call
/// reports its fragment once even though it lands in several places — the
/// tool's reply is what says how many.
///
/// No other tool sends a diff from arguments alone. A `write` replaces a whole
/// file, and the arguments do not say whether one was there, while a missing
/// `oldText` means "new file" in the protocol — which an overwrite is not.
pub(super) fn tool_diffs(name: &str, arguments: &serde_json::Value) -> Vec<ToolCallContent> {
    if name != "edit" {
        return Vec::new();
    }
    let (Some(path), Some(edits)) = (
        arguments.get("path").and_then(serde_json::Value::as_str),
        arguments.get("edits").and_then(serde_json::Value::as_array),
    ) else {
        return Vec::new();
    };
    edits
        .iter()
        .filter_map(|edit| {
            let old_text = edit.get("old_string")?.as_str()?;
            let new_text = edit.get("new_string")?.as_str()?;
            Some(ToolCallContent::Diff(
                ToolCallDiff::new(path, new_text).old_text(old_text),
            ))
        })
        .collect()
}

/// The update settling a tool call.
///
/// As [`tool_call`], and for the same reason.
///
/// `content` is the call's diff blocks followed by the output text. The blocks
/// ride along here because this update replaces the content collection rather
/// than extending it — see [`ToolDiffIndex`] for where they are kept.
pub(super) fn tool_result(
    call_id: String,
    output: String,
    images: &[srud_core::types::ImagePart],
    is_error: bool,
    mut content: Vec<ToolCallContent>,
) -> SessionUpdate {
    let status = if is_error {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };
    content.push(ToolCallContent::Content(
        srud_protocol::acp::ToolCallContentBlock::new(ContentBlock::Text(TextContent::new(output))),
    ));
    content.extend(
        images
            .iter()
            .filter(|image| image.is_resolved())
            .map(|image| {
                ToolCallContent::Content(srud_protocol::acp::ToolCallContentBlock::new(
                    ContentBlock::Image(ImageContent::new(image.data.clone(), image.mime.clone())),
                ))
            }),
    );
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        call_id,
        ToolCallUpdateFields::new()
            .status(status)
            .content(content)
            .raw_output(serde_json::json!({ "is_error": is_error })),
    ))
}

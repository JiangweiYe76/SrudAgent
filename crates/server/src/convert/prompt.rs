//! Converting between ACP prompt payloads and the agent's own types.

use srud_core::types::TurnEndReason;
use srud_protocol::acp::{AcpError, ContentBlock};
use srud_protocol::error::INVALID_PARAMS;
use srud_protocol::srud::turn_end::{map_turn_end_reason, TurnEndWire};

/// Maps a turn's end reason onto the `session/prompt` outcome.
///
/// `Error` has no result to carry — it becomes a JSON-RPC error, matching the
/// protocol crate's mapping table where only the three result-bearing reasons
/// flow through `map_turn_end_reason`. The returned [`TurnEndWire`] may carry
/// a `_meta.srud` marker (e.g. the blocked reason) for the response.
///
/// `error` is the client's own words for the failure, when it said any. It goes
/// into both halves of the error object: the message is what a client can show
/// without knowing anything about SrudAgent, and `data.detail` is the same text
/// under a key a client can read without parsing a sentence.
pub fn prompt_outcome(reason: TurnEndReason, error: Option<&str>) -> Result<TurnEndWire, AcpError> {
    use srud_protocol::srud::turn_end::SrudTurnEndReason;
    let srud = match reason {
        TurnEndReason::Completed => SrudTurnEndReason::Completed,
        TurnEndReason::Interrupted => SrudTurnEndReason::Interrupted,
        TurnEndReason::Blocked => SrudTurnEndReason::Blocked,
        TurnEndReason::Error => {
            return Err(match error {
                Some(detail) => AcpError::new(srud_protocol::error::INTERNAL_ERROR, detail)
                    .data(serde_json::json!({ "detail": detail })),
                None => AcpError::new(
                    srud_protocol::error::INTERNAL_ERROR,
                    "the turn ended with an internal error",
                ),
            })
        }
    };
    Ok(map_turn_end_reason(srud))
}

/// A prompt block that the declared capabilities do not accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedContent {
    /// An audio block, refused while `promptCapabilities.audio` is false.
    Audio,
    /// Any other block the agent does not read, such as an embedded resource.
    Other(&'static str),
}

/// The parts of a prompt the agent accepts.
#[derive(Debug, Default)]
pub struct PromptParts {
    /// The text blocks and resource links, joined in the order they arrived.
    pub text: String,
    /// The image blocks, in the order they arrived.
    pub images: Vec<srud_core::types::ImagePart>,
}

/// Splits a prompt into the text and images the agent accepts.
///
/// Resource links need no capability and carry no content, so they join the
/// text as a Markdown reference the model can follow with its own tools.
///
/// Returns an error naming the first block the agent cannot accept — dropping
/// multimodal input silently would make the model answer a prompt the user
/// never sent.
pub fn prompt_parts(blocks: &[ContentBlock]) -> Result<PromptParts, AcpError> {
    let mut parts = PromptParts::default();
    for block in blocks {
        match block {
            ContentBlock::Text(content) => {
                if !parts.text.is_empty() {
                    parts.text.push('\n');
                }
                parts.text.push_str(&content.text);
            }
            ContentBlock::ResourceLink(content) => {
                if !parts.text.is_empty() {
                    parts.text.push('\n');
                }
                parts
                    .text
                    .push_str(&format!("[{}]({})", content.name, content.uri));
            }
            ContentBlock::Image(content) => parts.images.push(srud_core::types::ImagePart::inline(
                content.mime_type.clone(),
                content.data.clone(),
            )),
            block => {
                let kind = match block {
                    ContentBlock::Audio(_) => UnsupportedContent::Audio,
                    ContentBlock::Resource(_) => UnsupportedContent::Other("resource"),
                    _ => UnsupportedContent::Other("unknown"),
                };
                return Err(AcpError::new(
                    INVALID_PARAMS,
                    format!("this agent cannot accept {kind:?} prompts"),
                ));
            }
        }
    }
    Ok(parts)
}

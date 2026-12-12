//! Reads an image file and returns it beside a short description.

use base64::Engine;
use serde::Deserialize;

use crate::types::ImagePart;

use super::{failure_text, invalid_arguments, resolve, Tool, ToolContext, ToolError, ToolOutcome};

/// The name the model calls.
const NAME: &str = "read_image";

/// What the model is told the tool does.
const DESCRIPTION: &str = "\
Read an image file and return the image itself (png, jpeg, gif, or webp). \
`path` may be absolute or relative to the working directory. Use this when \
the answer depends on what the image shows; to read text files, use `read`. \
To show the image to the user, write it into your reply as `![description](path)` \
with the same path.";

/// The largest image one call accepts, so a single file cannot flood the context.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// The arguments the model sends.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    /// Absolute, or relative to the working directory.
    path: String,
}

/// Reads image files from the session's working directory.
pub struct ReadImageTool;

#[async_trait::async_trait]
impl Tool for ReadImageTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute, or relative to the working directory."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        let args: Args = serde_json::from_value(arguments)
            .map_err(|err| invalid_arguments(NAME, err.to_string()))?;
        let path = resolve(ctx, &args.path);
        let shown = path.display();

        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                return Ok(ToolOutcome::failure(failure_text(
                    format!("{shown} is not a file."),
                    Some("Name a regular file, or list the directory instead."),
                )));
            }
            Err(err) => {
                return Ok(ToolOutcome::failure(failure_text(
                    format!("{shown} could not be opened: {err}."),
                    Some("Check the path and try again."),
                )));
            }
        };

        if metadata.len() > MAX_BYTES {
            return Ok(ToolOutcome::failure(failure_text(
                format!(
                    "{shown} is {} bytes, larger than the {MAX_BYTES}-byte image budget.",
                    metadata.len()
                ),
                Some("Shrink the image, or inspect a smaller region of it."),
            )));
        }

        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                return Ok(ToolOutcome::failure(failure_text(
                    format!("{shown} could not be read: {err}."),
                    Some("Check the path and try again."),
                )));
            }
        };

        let Some(mime) = media_type(&bytes) else {
            return Ok(ToolOutcome::failure(failure_text(
                format!("{shown} is not a supported image."),
                Some("read_image accepts png, jpeg, gif, and webp files."),
            )));
        };

        let data = base64::prelude::BASE64_STANDARD.encode(&bytes);
        let summary = format!(
            "Loaded image {shown} ({mime}, {} bytes). The image itself is attached to this result.",
            bytes.len()
        );

        Ok(ToolOutcome::success(summary).with_images(vec![ImagePart::inline(mime, data)]))
    }
}

/// The MIME type a supported image's signature declares.
///
/// The signature is what a file is; an extension is only what it is called. The
/// desktop host reads this too, so a file handed to the webview is labelled by
/// its bytes rather than by its name.
pub fn media_type(bytes: &[u8]) -> Option<&'static str> {
    let png = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&png) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobBoard;
    use crate::sandbox::SandboxPolicy;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("srud-read-image-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture directory");
        dir
    }

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            cwd: dir.to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            sandbox: SandboxPolicy::Unrestricted,
            jobs: JobBoard::new(),
        }
    }

    /// The smallest valid PNG signature, enough to identify the format.
    const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01];

    #[tokio::test]
    async fn a_png_comes_back_as_an_image() {
        let dir = scratch("png");
        std::fs::write(dir.join("shot.png"), PNG).expect("fixture image");

        let outcome = ReadImageTool
            .call(&ctx(&dir), serde_json::json!({ "path": "shot.png" }))
            .await
            .expect("the arguments match the schema");

        assert!(!outcome.is_error, "{}", outcome.output);
        assert!(outcome.output.contains("image/png"));
        let [image] = outcome.images.as_slice() else {
            panic!("expected one image, got {:?}", outcome.images);
        };
        assert_eq!(image.mime, "image/png");
        assert_eq!(
            base64::prelude::BASE64_STANDARD
                .decode(&image.data)
                .expect("valid base64"),
            PNG
        );
    }

    #[tokio::test]
    async fn a_text_file_is_refused() {
        let dir = scratch("text");
        std::fs::write(dir.join("note.txt"), "plain text").expect("fixture file");

        let outcome = ReadImageTool
            .call(&ctx(&dir), serde_json::json!({ "path": "note.txt" }))
            .await
            .expect("the arguments match the schema");

        assert!(outcome.is_error);
        assert!(outcome.images.is_empty());
        assert!(outcome.output.contains("not a supported image"));
    }

    #[tokio::test]
    async fn a_missing_file_is_reported() {
        let dir = scratch("missing");

        let outcome = ReadImageTool
            .call(&ctx(&dir), serde_json::json!({ "path": "gone.png" }))
            .await
            .expect("the arguments match the schema");

        assert!(outcome.is_error);
        assert!(outcome.images.is_empty());
        assert!(outcome.output.contains("could not be opened"));
    }
}

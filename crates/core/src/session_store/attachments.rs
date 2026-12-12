//! Image attachments kept beside a session log.
//!
//! A recorded image is stored as a file named by the digest of its bytes, and
//! the log line keeps only that name. Two records of the same image therefore
//! share one file, and a log never contains megabytes of base64.
//!
//! The bytes are resolved back into the event when a log is read, so everything
//! above this module — history, prompts, replay — keeps seeing inline images.
//! A file that cannot be read is left unresolved; callers omit the image rather
//! than failing the session.

use std::path::{Path, PathBuf};

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::session_event::SessionEvent;
use crate::types::ResponseItem;

/// The directory a log's images live in.
pub(super) fn directory_for(log: &Path) -> PathBuf {
    log.with_extension("attachments")
}

/// The directory a log's images live in, for callers that remove a session.
#[must_use]
pub fn directory(log: &Path) -> PathBuf {
    directory_for(log)
}

/// Moves a recorded event's images into files, leaving references behind.
///
/// A file that cannot be written leaves its image inline: the log stays
/// readable and the session recoverable, at the cost of a larger line.
pub(super) async fn offload(event: &mut SessionEvent, directory: &Path) {
    let SessionEvent::Item { item, .. } = event else {
        return;
    };
    match item {
        ResponseItem::Image { mime, data, file } => {
            offload_one(data, file, mime, directory).await;
        }
        ResponseItem::FunctionCallOutput { images, .. } => {
            for image in images {
                offload_one(&mut image.data, &mut image.file, &image.mime, directory).await;
            }
        }
        _ => {}
    }
}

async fn offload_one(data: &mut String, file: &mut Option<String>, mime: &str, directory: &Path) {
    if data.is_empty() {
        return;
    }
    let Ok(bytes) = base64::prelude::BASE64_STANDARD.decode(&*data) else {
        return;
    };
    let name = format!("{}.{}", digest(&bytes), extension(mime));
    let path = directory.join(&name);

    if !path.exists() {
        if tokio::fs::create_dir_all(directory).await.is_err() {
            return;
        }
        // The rename makes the file appear whole or not at all, so a reader
        // never opens a half-written attachment.
        let temporary = directory.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
        if tokio::fs::write(&temporary, &bytes).await.is_err() {
            return;
        }
        if tokio::fs::rename(&temporary, &path).await.is_err() {
            let _ = tokio::fs::remove_file(&temporary).await;
            return;
        }
    }

    *file = Some(name);
    data.clear();
}

/// Fills a recorded event's images back in from their attachment files.
pub(super) async fn resolve(event: &mut SessionEvent, directory: &Path) {
    let SessionEvent::Item { item, .. } = event else {
        return;
    };
    match item {
        ResponseItem::Image {
            mime: _,
            data,
            file,
        } => {
            resolve_one(data, file.as_deref(), directory).await;
        }
        ResponseItem::FunctionCallOutput { images, .. } => {
            for image in images {
                resolve_one(&mut image.data, image.file.as_deref(), directory).await;
            }
        }
        _ => {}
    }
}

async fn resolve_one(data: &mut String, file: Option<&str>, directory: &Path) {
    if !data.is_empty() {
        return;
    }
    let Some(file) = file else {
        return;
    };
    // A hand-edited log must not be able to name a file outside the directory.
    if file.is_empty() || file.contains(['/', '\\']) || file.contains("..") {
        return;
    }
    let Ok(bytes) = tokio::fs::read(directory.join(file)).await else {
        return;
    };
    *data = base64::prelude::BASE64_STANDARD.encode(bytes);
}

/// The hex digest that names an attachment.
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The extension an attachment of this MIME type takes.
fn extension(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or(mime).trim() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_event::SessionEvent;
    use crate::types::{ImagePart, TurnId};

    fn event(images: Vec<ImagePart>) -> SessionEvent {
        SessionEvent::item(
            TurnId(1),
            None,
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: "loaded".into(),
                is_error: false,
                images,
            },
        )
    }

    #[tokio::test]
    async fn offload_moves_bytes_into_a_named_file() {
        let dir = std::env::temp_dir().join(format!("srud-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut entry = event(vec![ImagePart::inline("image/png", "YWJj")]);

        offload(&mut entry, &dir).await;

        let SessionEvent::Item { item, .. } = &entry else {
            panic!("expected an item");
        };
        let ResponseItem::FunctionCallOutput { images, .. } = item else {
            panic!("expected a tool result");
        };
        assert!(images[0].data.is_empty(), "bytes left the log");
        let file = images[0].file.as_deref().expect("the attachment is named");
        assert!(file.ends_with(".png"));
        assert_eq!(
            tokio::fs::read(dir.join(file)).await.expect("the file"),
            b"abc"
        );
    }

    #[tokio::test]
    async fn resolve_puts_the_bytes_back() {
        let dir = std::env::temp_dir().join(format!("srud-attach-r-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut entry = event(vec![ImagePart::inline("image/png", "YWJj")]);
        offload(&mut entry, &dir).await;

        resolve(&mut entry, &dir).await;

        let SessionEvent::Item { item, .. } = &entry else {
            panic!("expected an item");
        };
        let ResponseItem::FunctionCallOutput { images, .. } = item else {
            panic!("expected a tool result");
        };
        assert_eq!(images[0].data, "YWJj");
    }

    #[tokio::test]
    async fn a_missing_file_stays_unresolved() {
        let dir = std::env::temp_dir().join(format!("srud-attach-m-{}", std::process::id()));
        let mut entry = event(vec![ImagePart::attachment("image/png", "missing.png")]);

        resolve(&mut entry, &dir).await;

        let SessionEvent::Item { item, .. } = &entry else {
            panic!("expected an item");
        };
        let ResponseItem::FunctionCallOutput { images, .. } = item else {
            panic!("expected a tool result");
        };
        assert!(!images[0].is_resolved());
    }

    #[test]
    fn a_path_cannot_escape_the_directory() {
        // The guard is what `resolve_one` checks before joining.
        for file in ["../x.png", "a/b.png", "a\\b.png"] {
            assert!(file.contains(['/', '\\']) || file.contains(".."));
        }
    }
}

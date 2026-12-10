use std::path::{Path, PathBuf};

use crate::config;

use super::error::ProviderError;
use super::types::Providers;
use super::validate::validate_document;
use super::FORMAT_VERSION;

/// Reads a provider file.
///
/// A file that is not there is an empty document: nothing is configured yet.
pub(super) fn read(path: &Path) -> Result<Providers, ProviderError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Providers::default())
        }
        Err(source) => {
            return Err(ProviderError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };

    let raw: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| ProviderError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    let version = raw.get("version").and_then(serde_json::Value::as_u64);
    if version != Some(u64::from(FORMAT_VERSION)) {
        return Err(ProviderError::Parse {
            path: path.to_path_buf(),
            message: format!("format version {version:?}, expected {FORMAT_VERSION}"),
        });
    }

    let providers: Providers =
        serde_json::from_value(raw).map_err(|error| ProviderError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    validate_document(&providers).map_err(|error| ProviderError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    Ok(providers)
}

/// Writes a provider file, readable only by its owner.
///
/// The keys in it are credentials, so the file the write lands in is the mode a
/// credential file belongs in: `0600` on unix, set explicitly rather than only
/// at creation, so a file that already existed with looser permissions is
/// tightened rather than left as it was.
pub(super) fn write(path: &Path, providers: &Providers) -> Result<(), ProviderError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ProviderError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    // The version is written from the constant rather than carried in the type:
    // what a file says it is can only be what this build writes.
    let mut document = serde_json::to_value(providers).map_err(|error| ProviderError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    document["version"] = serde_json::Value::from(FORMAT_VERSION);
    let text = serde_json::to_string_pretty(&document).map_err(|error| ProviderError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;

    // Written to a sibling temporary file and renamed over the target, so a
    // crash mid-write leaves the previous file whole rather than a half-written
    // credential document. Every writer holds the store's lock across this call,
    // so the temporary name cannot collide inside one process.
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp = PathBuf::from(&temp_name);

    let written = std::fs::write(&temp, &text)
        .map_err(|source| ProviderError::Io {
            path: temp.clone(),
            source,
        })
        .and_then(|()| restrict(&temp))
        .and_then(|()| {
            std::fs::rename(&temp, path).map_err(|source| ProviderError::Io {
                path: path.to_path_buf(),
                source,
            })
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Makes a file readable only by its owner.
fn restrict(path: &Path) -> Result<(), ProviderError> {
    config::restrict(path).map_err(|source| ProviderError::Io {
        path: path.to_path_buf(),
        source,
    })
}

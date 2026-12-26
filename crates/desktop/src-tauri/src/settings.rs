//! Settings that belong to this app rather than to a session.
//!
//! Stored as `settings.json` under the configuration directory, beside the
//! provider and MCP files. Keeping them there rather than in the webview's own
//! storage means they survive a data reset, travel with the rest of the
//! configuration, and can be edited or copied by hand.
//!
//! A file this build cannot read is reported and treated as absent: the window
//! starts on its defaults, and the file is replaced only once the user changes
//! something.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use srud_server::config;

/// The file the settings are stored in.
pub const SETTINGS_FILE: &str = "settings.json";

/// Which theme the window is drawn in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the operating system.
    #[default]
    System,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

/// How the window is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// The theme the window is drawn in.
    pub theme: Theme,
    /// A scale factor. Checked against the levels the settings panel offers
    /// when it is applied, so a value hand-edited to something in between
    /// falls back to the default rather than to a scale no button can show.
    pub zoom: f64,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            zoom: 1.0,
        }
    }
}

/// Everything `settings.json` holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The theme and the zoom.
    pub appearance: Appearance,
    /// Key bindings by action id. Stored as written: the webview is what
    /// parses a chord, so an entry it cannot read is ignored there rather than
    /// rejected here.
    pub shortcuts: BTreeMap<String, String>,
    /// How many read-only tool calls one step may run at the same time.
    #[serde(rename = "maxParallelToolCalls")]
    pub max_parallel_tool_calls: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            shortcuts: BTreeMap::new(),
            max_parallel_tool_calls: srud_core::DEFAULT_MAX_PARALLEL_TOOL_CALLS,
        }
    }
}

/// Reads the settings file.
///
/// `None` means there is nothing to read: no configuration directory, no file
/// yet, or a file this build cannot parse. All three leave the window on its
/// defaults without stopping it from starting.
#[must_use]
pub fn load() -> Option<Settings> {
    read(&path()?)
}

/// Writes the settings file.
///
/// Written to a sibling temporary file and renamed over the target, so a crash
/// mid-write leaves the previous file whole rather than a truncated document
/// the next launch would have to discard.
///
/// # Errors
///
/// Returns the filesystem error when the directory cannot be created or the
/// file cannot be written.
pub fn save(settings: &Settings) -> std::io::Result<()> {
    let Some(path) = path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "cannot locate the configuration directory",
        ));
    };
    write(&path, settings)
}

/// Where the settings file lives, when there is a configuration directory.
fn path() -> Option<PathBuf> {
    config::home().map(|home| home.join(SETTINGS_FILE))
}

/// Reads one settings file.
fn read(path: &Path) -> Option<Settings> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return None,
        Err(source) => {
            eprintln!("{} could not be read ({source})", path.display());
            return None;
        }
    };

    match serde_json::from_str(&text) {
        Ok(settings) => Some(settings),
        Err(error) => {
            eprintln!(
                "{} is not settings this build can read ({error}); starting from the defaults",
                path.display()
            );
            None
        }
    }
}

/// Writes one settings file.
fn write(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let text = serde_json::to_string_pretty(settings)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp = PathBuf::from(temp_name);

    let written = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path in a directory of this test's own, so tests can run together.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("srud-settings-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir.join(SETTINGS_FILE)
    }

    #[test]
    fn a_missing_file_leaves_the_defaults() {
        assert_eq!(read(&scratch("missing")), None);
    }

    #[test]
    fn what_was_written_is_read_back() {
        let path = scratch("round-trip");
        let settings = Settings {
            appearance: Appearance {
                theme: Theme::Dark,
                zoom: 1.5,
            },
            shortcuts: BTreeMap::from([("session.new".to_owned(), "mod+alt+n".to_owned())]),
            max_parallel_tool_calls: 4,
        };

        write(&path, &settings).expect("the file can be written");

        let text = std::fs::read_to_string(&path).expect("the file can be read");
        assert!(text.contains(r#""maxParallelToolCalls": 4"#));
        assert_eq!(read(&path), Some(settings));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_file_that_cannot_be_parsed_is_no_settings() {
        let path = scratch("broken");
        std::fs::write(&path, "{ not json").expect("a file");

        assert_eq!(read(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn what_the_file_leaves_out_takes_its_default() {
        let path = scratch("partial");
        std::fs::write(&path, r#"{"appearance":{"theme":"light"}}"#).expect("a file");

        assert_eq!(
            read(&path),
            Some(Settings {
                appearance: Appearance {
                    theme: Theme::Light,
                    zoom: 1.0,
                },
                shortcuts: BTreeMap::new(),
                max_parallel_tool_calls: srud_core::DEFAULT_MAX_PARALLEL_TOOL_CALLS,
            })
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_unknown_field_is_ignored_rather_than_fatal() {
        let path = scratch("unknown");
        std::fs::write(
            &path,
            r#"{"appearance":{"theme":"dark","zoom":2},"from_a_newer_build":true}"#,
        )
        .expect("a file");

        assert_eq!(
            read(&path).map(|settings| settings.appearance.zoom),
            Some(2.0)
        );
        let _ = std::fs::remove_file(&path);
    }
}

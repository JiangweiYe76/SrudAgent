//! Session working-directory resolution.

use super::*;

/// The directory per-session workspaces are created under, inside the
/// configuration directory.
pub(super) const WORKSPACES_DIR: &str = "workspaces";

/// The workspace for a session that named no directory of its own.
pub(super) fn workspace_for(
    id: srud_core::types::SessionId,
) -> Result<PathBuf, config::ConfigError> {
    config::home()
        .map(|home| home.join(WORKSPACES_DIR).join(id.to_string()))
        .ok_or(config::ConfigError::NoHome)
}

/// Whether `cwd` is one of the workspaces under this agent's configuration
/// directory.
///
/// The workspaces root is the agent's own registry: a directory directly in it
/// is one this agent made — for the session being removed, or for a source
/// whose fork stands there now — and is the agent's to remove when nothing
/// works in it anymore. Anything elsewhere is the user's.
pub(super) fn is_our_workspace(cwd: &Path) -> bool {
    config::home()
        .map(|home| home.join(WORKSPACES_DIR))
        .is_some_and(|root| cwd.parent() == Some(root.as_path()))
}

/// The directory a client named, if it named one the session can work in.
///
/// ACP makes the working directory part of `session/new`, requires it to be an
/// absolute path, and requires the agent to use it for the session regardless
/// of where the agent itself was spawned:
/// <https://agentclientprotocol.com/protocol/session-setup#working-directory>
///
/// SrudAgent also keeps a session that works on its own, and this is where the
/// client's choice yields to it. A client that named nothing, a path that has
/// since been deleted, and a file where a directory belongs all mean the same
/// thing — the session has no working directory to work in — and each of them
/// gives the session a workspace of its own instead. That is a deliberate
/// departure from the rule above.
///
/// A relative path is refused rather than resolved. Resolving it against the
/// agent process's own directory would give an answer that holds only until the
/// agent is spawned somewhere else, which is the situation the same rule exists
/// to rule out.
pub(super) fn usable_directory(cwd: Option<PathBuf>) -> Option<PathBuf> {
    cwd.filter(|dir| dir.is_absolute() && dir.is_dir())
}

/// Whether two directories are the one directory.
///
/// Canonicalised when both can be, so a client naming `/w/` or a symlink to it
/// means the same directory as the written path. Compared as written when they
/// cannot: a workspace can be gone by the time its session is loaded, and then
/// the only thing to compare is the text.
pub(super) fn same_directory(recorded: &Path, requested: &Path) -> bool {
    match (recorded.canonicalize(), requested.canonicalize()) {
        (Ok(recorded), Ok(requested)) => recorded == requested,
        _ => recorded == requested,
    }
}

impl SessionManager {
    /// Whether any session other than the one owning the log at `except` works
    /// in `cwd`.
    ///
    /// Read from the map and the logs at the moment it matters rather than
    /// kept as a tally beside them: the logs are the record of who works
    /// where, and a second record of it would drift from them across a
    /// restart. A stored session counts even though nothing has opened it —
    /// its log is what holds its claim on the directory. The caller has
    /// already taken the session being removed out of the map.
    pub(super) async fn workspace_shared(&self, cwd: &Path, except: &Path) -> bool {
        let live = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .values()
            .any(|tracked| same_directory(tracked.entry.session.cwd(), cwd));
        if live {
            return true;
        }
        for path in log_files().await.unwrap_or_default() {
            if path.as_path() == except {
                continue;
            }
            if let Ok(origin) = srud_core::session_store::origin(&path).await {
                if same_directory(&origin.cwd, cwd) {
                    return true;
                }
            }
        }
        false
    }
}

//! The ACP v1 agent service for SrudAgent.
//!
//! This crate turns the core runtime into a protocol-compliant ACP agent:
//! it dispatches JSON-RPC requests, drives one [`run_turn`] per
//! `session/prompt`, and republishes the runtime's events as
//! `session/update` notifications.
//!
//! It is **transport-agnostic**: it listens on nothing. A host (the Tauri
//! shell, or a test) feeds it [`RpcRequest`] envelopes through
//! [`Agent::handle`] and receives the JSON-RPC reply, while
//! [`Agent::subscribe`] yields the outgoing notification stream.
//!
//! Behavioural boundaries:
//!
//! - The session registry is in memory, so a restart empties it, and
//!   `session/load` and `session/resume` rebuild an entry from the log the
//!   session left behind. The `_srud/unstable/*` extensions that are not
//!   implemented answer `METHOD_NOT_FOUND`, and none of them is advertised in
//!   the capabilities.
//! - Approval — in the `workspace-write` mode, a tool call that is not
//!   read-only asks the client with `session/request_permission` and runs only
//!   after the client picks an allow option. Read-only tools never ask, and
//!   neither do the `read-only` and `full-access` modes. The client answers
//!   with [`Agent::handle_response`]. Full access adds no command policy:
//!   `shell` runs the command as written, and the operating system's own
//!   permissions are what remain.
//! - Prompts accept text, resource links and images; audio and embedded
//!   resources are rejected with `INVALID_PARAMS`, matching the declared
//!   prompt capabilities.
//!
//! What a host supplies and what it does not:
//!
//! - The model client — [`Agent::new`] takes one, so a test can hand over a
//!   scripted model and a live host can pick a provider. A host whose users
//!   choose between providers supplies [`Agent::with_providers`] instead, and
//!   the agent resolves each session's model from [`providers::ProviderStore`].
//! - Nothing else. The tool set comes from [`standard_tools`], because the
//!   tools are read by the turn loop, which runs here rather than in the host.

mod agent;
pub mod config;
mod convert;
mod events;
pub mod mcp_config;
pub mod providers;
mod sessions;
mod tools;
pub mod tools_config;

pub use agent::{Agent, MethodFuture, MethodHandler, MethodTable, ModelProviders, RpcReply};
pub use mcp_config::McpStore;
pub use providers::{Model, ModelFactory, Provider, ProviderError, ProviderStore, Providers};
pub use sessions::{CreateError, SessionManager};
pub use tools::standard_tools;
pub use tools_config::{load as load_tool_policy, ToolPolicyError};

/// Test support for the process-global environment.
///
/// Variables such as `HOME` are shared by every test in the binary, so a module
/// that saves them takes one lock for the length of its test: two locks in two
/// modules would let them save and restore over each other.
#[cfg(test)]
pub(crate) mod test_env {
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Blocks until this thread owns the environment.
    fn lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Holds the environment for one test, restoring the named variables when it
    /// is dropped.
    pub struct Guard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl Guard {
        /// Takes the environment and remembers the current value of each name.
        pub fn take(names: &[&'static str]) -> Self {
            let lock = lock();
            let saved = names
                .iter()
                .map(|name| (*name, env::var(name).ok()))
                .collect();
            Self { _lock: lock, saved }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            for (name, value) in self.saved.drain(..) {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
    }

    /// An empty directory of its own under the system temp directory.
    pub fn unique_dir(prefix: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{unique}", process::id()));
        fs::create_dir_all(&path).expect("a temporary directory");
        path
    }
}

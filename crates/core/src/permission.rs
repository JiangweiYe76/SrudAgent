//! Asking a gate before a tool call runs.
//!
//! The turn loop knows which tool is about to run and with what arguments; it
//! does not know who to ask. A host that wants approval supplies a
//! [`PermissionGate`], and tools whose [`Risk`] is anything other than
//! [`Risk::ReadOnly`] wait for its answer before they run. A call the gate
//! declines is recorded as a failed result without running, and the model
//! continues from there.

use serde_json::Value;

use crate::tools::Risk;

/// One tool call waiting for an answer.
#[derive(Debug, Clone)]
pub struct PermissionRequest {
    /// The call this is about.
    pub call_id: String,
    /// The tool's name.
    pub tool: String,
    /// The arguments the model produced.
    pub arguments: Value,
    /// What the tool was registered to do.
    pub risk: Risk,
}

/// The answer a gate gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Run the call.
    Allow,
    /// Refuse the call without running it.
    Deny,
}

/// Asked before a gated tool call runs.
///
/// The caller races the future against the turn's cancellation: dropping it
/// abandons the question, so an implementation undoes whatever it set up when
/// the future is dropped.
#[async_trait::async_trait]
pub trait PermissionGate: Send + Sync {
    /// Decides whether the call may run.
    async fn request(&self, request: PermissionRequest) -> PermissionDecision;
}

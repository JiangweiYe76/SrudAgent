//! The inputs one turn runs on.

use std::sync::Arc;

use srud_core::agent::AgentProfile;
use srud_core::prompt;
use srud_core::tools::ToolRegistry;
use srud_protocol::acp::SessionId;

use super::Agent;

/// What one turn is configured with, resolved from the session.
///
/// The profile is the agent's definition for this session: the instruction
/// blocks its servers contribute, the model it runs on, and the policy its
/// tools were kept under. `tools` is the resolved set that policy produced, so
/// a turn does not have to assemble it again.
pub(super) struct TurnPlan {
    /// The agent definition this turn runs.
    pub profile: AgentProfile,
    /// The tools this turn may call.
    pub tools: Arc<ToolRegistry>,
    /// The model as the model itself reads it.
    pub model_label: Option<String>,
}

impl TurnPlan {
    /// The instruction blocks this turn's profile contributes.
    #[must_use]
    pub fn sections(&self) -> &[prompt::Section] {
        &self.profile.instructions
    }
}

impl Agent {
    /// Resolves one turn's inputs.
    ///
    /// Read after the session's servers have settled: what a server contributes
    /// to the tool set and to the instruction is only known once it has
    /// connected, and the first turn waits for it.
    pub(super) fn turn_plan(&self, id: &SessionId) -> TurnPlan {
        TurnPlan {
            profile: AgentProfile {
                instructions: self.mcp_sections(id),
                model: self.sessions.model(id),
                tools: self.sessions.tool_policy(id).unwrap_or_default(),
            },
            tools: self.tools_for(id),
            model_label: self.model_label(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::support::{initialize, new_session, scripted};

    #[tokio::test]
    async fn a_plan_carries_the_session_tools_and_its_empty_definition() {
        let agent = Agent::new(scripted(Vec::new()), crate::standard_tools());
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let plan = agent.turn_plan(&session_id);

        assert!(plan.tools.contains("read"), "the agent's tools are used");
        assert_eq!(plan.profile.model, None, "no model was chosen");
        assert!(plan.profile.instructions.is_empty(), "no server spoke");
        assert!(plan.sections().is_empty());
    }
}

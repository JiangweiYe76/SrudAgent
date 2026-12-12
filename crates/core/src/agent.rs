//! The static description of an agent.
//!
//! A profile holds the parts of an agent that do not change from turn to turn:
//! the instruction blocks it runs with, the model it prefers, and which tools it
//! may keep. A [`crate::session::Session`] is the run: history, background work,
//! and cancellation.

use crate::prompt::Section;
use crate::tools::ToolPolicy;

/// What an agent is made of, apart from any one run of it.
///
/// The runtime's own instruction blocks open every session; a profile's
/// `instructions` join them, so a profile describes what is specific to this
/// agent rather than repeating what every agent is told.
#[derive(Debug, Clone, Default)]
pub struct AgentProfile {
    /// Instruction blocks this agent adds to the runtime's own.
    pub instructions: Vec<Section>,
    /// The model this agent runs on, as a `providerId/modelId` reference.
    ///
    /// `None` when the profile names no model, leaving the choice to the
    /// session that runs it.
    pub model: Option<String>,
    /// Which of the offered tools this agent keeps.
    pub tools: ToolPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_profile_adds_nothing() {
        let profile = AgentProfile::default();

        assert!(profile.instructions.is_empty());
        assert_eq!(profile.model, None);
        assert!(profile.tools.deny.is_empty());
        assert!(profile.tools.overridable.is_empty());
    }
}

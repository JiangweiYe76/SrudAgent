//! The system instruction a turn sends.

use std::path::Path;

use crate::prompt::{self, Section};

/// The instruction blocks and their rendered form.
pub(super) struct Instructions {
    /// The blocks the instruction is made of, kept for context-diff rendering.
    pub blocks: Vec<Section>,
    /// The rendered instruction sent to the model.
    pub rendered: String,
}

/// Builds the instruction from the runtime blocks, the skills visible from
/// `cwd`, and the caller's sections.
///
/// Skills are advertised by name and description, never their body. Discovered
/// where the session works, so a workspace's `.srud/skills` takes part from its
/// first turn. Caller sections come last: what a session's own configuration
/// says belongs after what the runtime says for every session.
pub(super) fn build(cwd: &Path, sections: &[Section]) -> Instructions {
    let mut blocks = prompt::default_sections();
    let catalog =
        crate::skills::render_catalog(&crate::skills::discover(&crate::skills::roots(cwd)));
    if !catalog.is_empty() {
        blocks.push(Section::new("Skills", catalog));
    }
    blocks.extend_from_slice(sections);
    let rendered = prompt::render_instructions(&blocks);
    Instructions { blocks, rendered }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_sections_come_after_the_runtime_blocks() {
        let built = build(
            Path::new("/nonexistent"),
            &[Section::new("Extra", "a caller block")],
        );

        assert!(built.rendered.starts_with("# Role"));
        assert!(built.rendered.ends_with("# Extra\n\na caller block"));
        assert_eq!(
            built.blocks.last().map(|section| section.title),
            Some("Extra")
        );
    }
}

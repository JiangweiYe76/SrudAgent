use crate::client::ModelClient;
use crate::prompt;
use crate::tools::ToolRegistry;
use crate::types::TurnEndReason;

use super::lifecycle::{drain_job_notices, drain_steers};
use super::step::{run_step, StepOutcome, StepPolicy, TokenTiming};
use super::{Journal, TurnFailure};

/// The loop proper, separated so the caller always emits a terminator.
pub(super) async fn drive(
    journal: &Journal<'_>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    cancel: &tokio_util::sync::CancellationToken,
    instruction: &str,
    sandbox: &srud_sandbox::SandboxPolicy,
    max_parallel_tool_calls: usize,
) -> TurnFailure {
    let mut step: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return TurnFailure::silent(TurnEndReason::Interrupted);
        }

        // Steered messages are claimed exactly here: at a boundary, after
        // whatever the last step produced, so the request built below carries
        // them behind the answer they respond to rather than ahead of it.
        if let Err(err) = drain_steers(journal).await {
            return TurnFailure::reported(&err);
        }
        if let Err(err) = drain_job_notices(journal).await {
            return TurnFailure::reported(&err);
        }

        step += 1;
        if let Err(err) = journal.begin_step(step).await {
            return TurnFailure::reported(&err);
        }

        // Measured from the step's start: the wait for the first token includes
        // everything the step does before the model answers.
        let mut timing = TokenTiming::new();

        let request = {
            let state = journal.session().state();
            prompt::build_prompt(&state, tools.definitions(), instruction)
        };

        let outcome = run_step(
            journal,
            client,
            tools,
            cancel,
            request,
            StepPolicy {
                sandbox,
                max_parallel_tool_calls,
            },
            &mut timing,
        )
        .await;

        // The step closes however it went, so a log that stops here still says
        // which step it stopped in rather than leaving one open forever.
        if let Err(err) = journal.end_step(step, timing.finish()).await {
            return TurnFailure::reported(&err);
        }

        match outcome {
            Ok(StepOutcome::Finished) => {
                // The model is only done if nothing is waiting for it: a steer
                // that arrived during this step is answered by another request
                // instead of being left behind when the turn closes. Sealing
                // refuses any steer that arrives after this point, so the caller
                // is told to retry it as a turn of its own.
                if journal.session().seal_turn() {
                    return TurnFailure::silent(TurnEndReason::Completed);
                }
                continue;
            }
            // Tool output is now in history, so another request is owed.
            Ok(StepOutcome::NeedsFollowUp) => continue,
            Err(failure) => return failure,
        }
    }
}

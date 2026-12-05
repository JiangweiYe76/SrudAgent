//! The `job_output` and `job_kill` tools: read and stop background work.

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::{failure_text, invalid_arguments, Tool, ToolContext, ToolError, ToolOutcome};
use crate::jobs::JobId;

/// The name the model calls to read a job's output.
pub const OUTPUT_NAME: &str = "job_output";

/// The name the model calls to stop a job.
pub const KILL_NAME: &str = "job_kill";

/// The most output one read hands back.
const MAX_READ_BYTES: usize = 32 * 1024;

/// The default wait when the model asks for one without a timeout.
const DEFAULT_WAIT_MS: u64 = 30_000;

/// The longest wait a model may ask for.
const MAX_WAIT_MS: u64 = 600_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    job_id: String,
    /// Whether to block until the job settles or the timeout passes.
    #[serde(default)]
    wait: bool,
    /// How long to wait, in milliseconds.
    timeout_ms: Option<u64>,
}

/// Reads output produced since the previous read.
#[derive(Debug)]
pub struct JobOutputTool;

#[async_trait::async_trait]
impl Tool for JobOutputTool {
    fn name(&self) -> &str {
        OUTPUT_NAME
    }

    fn description(&self) -> &str {
        "Read output from a background job. Each call returns what the job produced since the \
         previous read. Without `wait` it returns immediately. Set `wait` to block until the job \
         settles or the timeout expires; a timed-out wait leaves the job running. Do not poll \
         while a job is still running."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The id a shell result reported, such as `job-1`."
                },
                "wait": {
                    "type": "boolean",
                    "description": "Block until the job settles or the timeout expires. A timed-out wait leaves the job running."
                },
                "timeout_ms": {
                    "type": "number",
                    "description": "Max wait in milliseconds with `wait`. Defaults to 30000 and is capped at 600000."
                }
            },
            "required": ["job_id"],
            "additionalProperties": false
        })
    }

    async fn call(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        let args: Args = serde_json::from_value(arguments)
            .map_err(|err| invalid_arguments(OUTPUT_NAME, err.to_string()))?;
        let id: JobId = args
            .job_id
            .parse()
            .map_err(|err: crate::jobs::InvalidJobId| {
                invalid_arguments(OUTPUT_NAME, err.to_string())
            })?;
        let Some(output) = ctx.jobs.output(id) else {
            return Ok(no_such_job(id));
        };
        let summary = if args.wait {
            let timeout =
                Duration::from_millis(args.timeout_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS));
            match ctx.jobs.wait(id, timeout, &ctx.cancel).await {
                Some(summary) => summary,
                None => return Ok(no_such_job(id)),
            }
        } else {
            let Some(summary) = ctx.jobs.get(id) else {
                return Ok(no_such_job(id));
            };
            summary
        };

        if summary.status.is_terminal() {
            // The result below carries the completion, so the turn loop must not
            // add a second copy as a context block.
            ctx.jobs.discard_notice(id);
        }

        let read = output.read();
        let output = clip_end(&read.text, MAX_READ_BYTES);
        let truncated = read.text.len() > output.len();
        let reply = json!({
            "job": summary,
            "output": output,
            "truncated": truncated,
            "lossy": read.lossy,
        });
        Ok(ToolOutcome::success(reply.to_string()))
    }
}

/// Asks a job to stop.
#[derive(Debug)]
pub struct JobKillTool;

#[async_trait::async_trait]
impl Tool for JobKillTool {
    fn name(&self) -> &str {
        KILL_NAME
    }

    fn description(&self) -> &str {
        "Request cancellation of a background job. The job settles once its command exits."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The id a shell result reported, such as `job-1`."
                }
            },
            "required": ["job_id"],
            "additionalProperties": false
        })
    }

    async fn call(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        let args: Args = serde_json::from_value(arguments)
            .map_err(|err| invalid_arguments(KILL_NAME, err.to_string()))?;
        let id: JobId = args
            .job_id
            .parse()
            .map_err(|err: crate::jobs::InvalidJobId| {
                invalid_arguments(KILL_NAME, err.to_string())
            })?;
        let Some(summary) = ctx.jobs.get(id) else {
            return Ok(no_such_job(id));
        };

        // The model asked for this stop, so its own result is the delivery:
        // no completion notice follows.
        ctx.jobs.discard_notice(id);
        let requested = ctx.jobs.kill_with(id, "stopped by the model");
        let job = ctx.jobs.get(id).unwrap_or(summary);
        let reply = json!({
            "outcome": if requested { "cancellation-requested" } else { "already-finished" },
            "job": job,
        });
        Ok(ToolOutcome::success(reply.to_string()))
    }
}

fn no_such_job(id: JobId) -> ToolOutcome {
    ToolOutcome::failure(failure_text(
        format!("There is no job `{id}` in this session."),
        Some("Use the id a shell result reported, such as `job-1`."),
    ))
}

/// The last `limit` bytes of `text`, kept on a character boundary.
fn clip_end(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut at = text.len() - limit;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    text[at..].to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::jobs::{JobBoard, JobEnd, JobKind};
    use crate::sandbox::SandboxPolicy;
    use crate::tools::ToolRegistry;

    fn context() -> ToolContext {
        ToolContext {
            cwd: PathBuf::from("workspace"),
            cancel: CancellationToken::new(),
            sandbox: SandboxPolicy::Unrestricted,
            jobs: JobBoard::new(),
        }
    }

    async fn call(tool: &dyn Tool, ctx: &ToolContext, job_id: &str) -> ToolOutcome {
        tool.call(ctx, json!({ "job_id": job_id }))
            .await
            .expect("the arguments match the schema")
    }

    #[tokio::test]
    async fn reads_only_what_arrived_since_the_previous_read() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "printf");
        job.output.append("one");
        let tool = JobOutputTool;

        let first = call(&tool, &ctx, &job.id.to_string()).await;
        assert!(!first.is_error);
        let reply: serde_json::Value = serde_json::from_str(&first.output).expect("JSON");
        assert_eq!(reply["output"], "one");
        assert_eq!(reply["job"]["status"], "running");

        let second = call(&tool, &ctx, &job.id.to_string()).await;
        let reply: serde_json::Value = serde_json::from_str(&second.output).expect("JSON");
        assert_eq!(reply["output"], "");
    }

    #[tokio::test]
    async fn killing_a_job_fires_its_token() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "sleep 60");
        let tool = JobKillTool;

        let outcome = call(&tool, &ctx, &job.id.to_string()).await;
        assert!(!outcome.is_error);
        assert!(job.cancel.is_cancelled());
        let reply: serde_json::Value = serde_json::from_str(&outcome.output).expect("JSON");
        assert_eq!(reply["outcome"], "cancellation-requested");
    }

    #[tokio::test]
    async fn killing_a_job_suppresses_its_completion_notice() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "sleep 60");
        assert!(ctx.jobs.mark_background(job.id));

        let outcome = call(&JobKillTool, &ctx, &job.id.to_string()).await;
        assert!(!outcome.is_error);
        assert!(job.cancel.is_cancelled());

        ctx.jobs.finish(job.id, JobEnd::killed("stopped"));
        assert!(ctx.jobs.take_notices().is_empty());
    }

    #[tokio::test]
    async fn an_unknown_job_is_a_reported_failure() {
        let ctx = context();
        let outcome = call(&JobOutputTool, &ctx, "job-9").await;

        assert!(outcome.is_error);
        assert!(outcome.output.contains("no job"));
    }

    #[tokio::test]
    async fn a_finished_job_still_reports_its_state() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "ls");
        ctx.jobs
            .finish(job.id, JobEnd::completed().with_detail("exit code: 0"));

        let outcome = call(&JobOutputTool, &ctx, &job.id.to_string()).await;
        let reply: serde_json::Value = serde_json::from_str(&outcome.output).expect("JSON");
        assert_eq!(reply["job"]["status"], "completed");
        assert_eq!(reply["job"]["detail"], "exit code: 0");
    }

    #[tokio::test]
    async fn reading_a_finished_job_consumes_its_notice() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "sleep 1");
        assert!(ctx.jobs.mark_background(job.id));
        assert!(ctx.jobs.finish(job.id, JobEnd::completed()));

        let outcome = call(&JobOutputTool, &ctx, &job.id.to_string()).await;
        let reply: serde_json::Value = serde_json::from_str(&outcome.output).expect("JSON");
        assert_eq!(reply["job"]["status"], "completed");
        assert!(ctx.jobs.take_notices().is_empty());
    }

    #[tokio::test]
    async fn waiting_returns_the_terminal_state() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "sleep 1");
        let jobs = ctx.jobs.clone();
        let id = job.id;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            jobs.finish(id, JobEnd::completed().with_detail("exit code: 0"));
        });

        let outcome = JobOutputTool
            .call(
                &ctx,
                json!({ "job_id": id.to_string(), "wait": true, "timeout_ms": 1000 }),
            )
            .await
            .expect("the arguments match the schema");
        let reply: serde_json::Value = serde_json::from_str(&outcome.output).expect("JSON");
        assert_eq!(reply["job"]["status"], "completed");
        assert_eq!(reply["job"]["detail"], "exit code: 0");
    }

    #[tokio::test]
    async fn a_timed_out_wait_leaves_the_job_running() {
        let ctx = context();
        let job = ctx.jobs.start(JobKind::Shell, "sleep 1");

        let outcome = JobOutputTool
            .call(
                &ctx,
                json!({ "job_id": job.id.to_string(), "wait": true, "timeout_ms": 10 }),
            )
            .await
            .expect("the arguments match the schema");
        let reply: serde_json::Value = serde_json::from_str(&outcome.output).expect("JSON");
        assert_eq!(reply["job"]["status"], "running");

        ctx.jobs.finish(job.id, JobEnd::killed("test"));
    }

    #[tokio::test]
    async fn the_tools_are_registered_under_the_names_the_model_calls() {
        let registry = ToolRegistry::from_tools([
            crate::tools::RegisteredTool::builtin(
                crate::tools::Risk::ReadOnly,
                Arc::new(JobOutputTool),
            ),
            crate::tools::RegisteredTool::builtin(
                crate::tools::Risk::Executes,
                Arc::new(JobKillTool),
            ),
        ])
        .expect("the names differ");

        assert!(registry.contains(OUTPUT_NAME));
        assert!(registry.contains(KILL_NAME));
    }
}

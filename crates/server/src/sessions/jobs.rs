//! Reconstructs background jobs a restored history leaves running.

use serde_json::Value;
use srud_core::jobs::{JobEnd, JobId, JobKind};
use srud_core::types::{ResponseItem, Role};

use super::*;

/// The tool whose results can name a background job.
pub(super) const SHELL_TOOL: &str = "shell";

/// Reports the background jobs a rebuilt session can no longer run.
///
/// Jobs live in memory, so a session restored after a restart has none: its
/// history still says they were running, and a model trusting that would wait
/// on work that is gone. Each unresolved job is put back on the board already
/// finished, which queues the completion the model would have received had this
/// process seen it end. The next turn delivers it; loading a session wakes
/// nothing.
pub(super) fn seed_lost_jobs(session: &Session, history: &[ResponseItem]) {
    for (label, id) in unresolved_jobs(history) {
        session.jobs().restore(
            JobKind::Shell,
            label,
            id,
            JobEnd::killed("no longer available after restart"),
        );
    }
}

/// Background jobs the history leaves running, as `(command, id)`.
///
/// The tool's own reply is what says a job was left behind: `status: running`
/// with an id. An id a later completion block names, or one a `job_output` /
/// `job_kill` reply already reported as terminal or stopped, has been
/// delivered; only the rest are returned.
pub(super) fn unresolved_jobs(history: &[ResponseItem]) -> Vec<(String, JobId)> {
    let mut commands: HashMap<String, String> = HashMap::new();
    let mut running: Vec<(String, JobId)> = Vec::new();
    let mut delivered: HashSet<JobId> = HashSet::new();

    for item in history {
        match item {
            ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
            } if name == SHELL_TOOL => {
                let command = serde_json::from_str::<Value>(arguments)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                commands.insert(call_id.clone(), command);
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } => {
                let Ok(reply) = serde_json::from_str::<Value>(output) else {
                    continue;
                };
                if reply.get("status").and_then(Value::as_str) == Some("running") {
                    let Some(id) = reply
                        .get("job_id")
                        .and_then(Value::as_str)
                        .and_then(|text| text.parse::<JobId>().ok())
                    else {
                        continue;
                    };
                    let label = commands
                        .get(call_id)
                        .filter(|command| !command.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("{SHELL_TOOL} {id}"));
                    running.push((label, id));
                    continue;
                }
                // A job the model already read to its end, or asked to stop,
                // carries its own delivery. Reporting it lost on the next turn
                // would tell the model something it already knows.
                if let Some((id, status)) = reply_job(&reply) {
                    if reply.get("outcome").is_some()
                        || status.is_some_and(|status| status != "running")
                    {
                        delivered.insert(id);
                    }
                }
            }
            ResponseItem::Message {
                role: Role::User,
                content,
            } => delivered.extend(job_ids_in(content)),
            _ => {}
        }
    }

    running.retain(|(_, id)| !delivered.contains(id));
    running
}

/// The job id a completion block names.
pub(super) fn job_ids_in(content: &str) -> impl Iterator<Item = JobId> + '_ {
    const OPEN: &str = "<job id=\"";
    content.match_indices(OPEN).filter_map(move |(at, _)| {
        let rest = &content[at + OPEN.len()..];
        let end = rest.find('"')?;
        rest[..end].parse::<JobId>().ok()
    })
}

/// The job a tool reply names, and the status it reported.
///
/// Both `job_output` and `job_kill` answer with the job they read or stopped,
/// which is how a terminal state the model already saw stays out of the lost
/// set.
pub(super) fn reply_job(reply: &Value) -> Option<(JobId, Option<&str>)> {
    let job = reply.get("job")?;
    let id = job.get("id")?.as_str()?.parse::<JobId>().ok()?;
    Some((id, job.get("status").and_then(Value::as_str)))
}

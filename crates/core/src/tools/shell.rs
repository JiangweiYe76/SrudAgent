//! The `shell` tool: run one shell command in the session's working directory.

use std::ffi::OsString;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::join;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

use srud_sandbox::{wrap_argv, SandboxPolicy, SandboxUnavailable};

use super::{failure_text, stopped, Tool, ToolContext, ToolError, ToolOutcome};
use crate::jobs::{JobBoard, JobEnd, JobId, JobKind, JobOutput};

/// The name the model calls.
const NAME: &str = "shell";

/// The syntax a shell reads.
///
/// It decides two things that follow from each other: how a command line is cut
/// into the commands it would run, and whether a program name is compared as
/// written or case-folded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// `/bin/sh` and its relatives.
    ///
    /// Windows never resolves to it, but the enum still has to name it: the
    /// denials and the reading of a command line are the same code on both
    /// platforms.
    #[cfg_attr(windows, allow(dead_code))]
    Posix,
    /// PowerShell, and cmd as the fallback beneath it.
    #[cfg_attr(unix, allow(dead_code))]
    Windows,
}

/// The interpreter commands are handed to.
///
/// Resolved once, when the tool is built: the program, the arguments that make
/// it read a command string, and the syntax it reads are one decision, and the
/// description the model reads follows from it.
#[derive(Debug, Clone)]
struct Shell {
    /// The program to start.
    program: PathBuf,
    /// The arguments that come before the command string.
    args: &'static [&'static str],
    /// The syntax the program reads.
    dialect: Dialect,
    /// How the program is named to the model.
    label: &'static str,
}

impl Shell {
    /// The interpreter to run commands in.
    ///
    /// A fixed shell rather than `$SHELL`: zsh reads `.zshenv` on every
    /// invocation and expands aliases while it parses, so an alias in the user's
    /// own startup file would decide what a command means after this tool had
    /// finished reading it. That is also why every PowerShell layer is started
    /// with `-NoProfile`.
    #[cfg(unix)]
    fn detect() -> Self {
        Self {
            program: PathBuf::from("/bin/sh"),
            args: &["-c"],
            dialect: Dialect::Posix,
            label: "/bin/sh",
        }
    }

    /// The interpreter to run commands in.
    ///
    /// Windows resolves in three layers — PowerShell 7, then the PowerShell
    /// Windows ships, then cmd — and never looks for a POSIX shell. The two
    /// `bash.exe` names a Windows machine can have are both wrong answers: a Git
    /// Bash is a shell the user did not choose, and the one in `WindowsApps` is
    /// the WSL launcher, which would run the command inside a Linux virtual
    /// machine with a different view of the same files.
    #[cfg(windows)]
    fn detect() -> Self {
        for (binary, fallbacks, label) in [
            ("pwsh", PWSH_FALLBACK_PATHS, "pwsh"),
            ("powershell", POWERSHELL_FALLBACK_PATHS, "powershell"),
        ] {
            if let Some(program) = find_powershell(binary, fallbacks) {
                return Self {
                    program,
                    args: &["-NoProfile", "-Command"],
                    dialect: Dialect::Windows,
                    label,
                };
            }
        }

        Self {
            program: comspec(),
            args: &["/C"],
            dialect: Dialect::Windows,
            label: "cmd.exe",
        }
    }
}

/// Where PowerShell 7 is normally installed.
#[cfg(windows)]
const PWSH_FALLBACK_PATHS: &[&str] = &[r"C:\Program Files\PowerShell\7\pwsh.exe"];

/// Where the PowerShell Windows ships is always installed.
#[cfg(windows)]
const POWERSHELL_FALLBACK_PATHS: &[&str] =
    &[r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"];

/// The first `binary` on `PATH` that could be started, or one of `fallbacks`.
#[cfg(windows)]
fn find_powershell(binary: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(format!("{binary}.exe")))
            .find(|candidate| is_startable(candidate))
    });

    on_path.or_else(|| {
        fallbacks
            .iter()
            .map(PathBuf::from)
            .find(|candidate| is_startable(candidate))
    })
}

/// Whether `path` is a file this process could start.
#[cfg(windows)]
fn is_startable(path: &Path) -> bool {
    path.is_file() && !is_store_package(path)
}

/// Whether `path` lives under a Windows Store package.
///
/// An executable there is an app-execution alias rather than a program in the
/// filesystem — the elevated account a sandbox runs as cannot start it.
#[cfg(windows)]
fn is_store_package(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str().eq_ignore_ascii_case("WindowsApps"))
}

/// The command interpreter Windows always has.
#[cfg(windows)]
fn comspec() -> PathBuf {
    std::env::var_os("COMSPEC").map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
}

/// The most one command may print, bounding what this process holds while a pipe
/// is still filling.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// The most one command may return to the model.
const MAX_OUTPUT_BYTES: usize = 32 * 1024;

/// How long a stopped command is given to exit before the call returns.
const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(2);

/// The most background jobs a session may have running before a new
/// `run_in_background` call is refused.
///
/// A command promoted by its own timeout is already running, so promotion is
/// not refused on this count.
const MAX_RUNNING_JOBS: usize = 10;

/// What the model is told the tool does, for the shell it will run in.
///
/// Derived rather than written out, so the interpreter named here is the one
/// this tool actually uses: a model told `/bin/sh` on a machine that runs
/// PowerShell writes the wrong dialect.
fn describe(shell: &Shell) -> String {
    let chain = match shell.dialect {
        Dialect::Posix => "&&",
        Dialect::Windows => ";",
    };

    format!(
        "Run one shell command in the working directory and report what it did. `command` is a \
         single string handed to {label}, so pipes, redirection and {chain} work. The reply is \
         JSON: `stdout`, `stderr`, `exit_code`, and `truncated`. Long output is cut from the \
         front, so the end — where a failure shows — is always there. A command still running \
         after its timeout moves to the background: the reply then carries a `job_id` and the \
         output so far, and `job_output` / `job_kill` read or stop it. Set `run_in_background` \
         to true to return as soon as the command starts instead of waiting for it.",
        label = shell.label,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    /// The command line, as the shell would read it.
    command: String,
    /// Whether to return as soon as the command starts.
    #[serde(default)]
    run_in_background: bool,
}

/// Runs shell commands from the session's working directory.
#[derive(Debug)]
pub struct ShellTool {
    /// How long one command may run before it leaves the call.
    timeout: Duration,
    /// How long a stopped command is given to exit before the call returns.
    kill_grace: Duration,
    /// Whether a timed-out command keeps running as a job.
    promote_on_timeout: bool,
    /// The interpreter commands are handed to.
    shell: Shell,
    /// What the model is told, built from `shell` once so `description` can lend
    /// it out rather than compose it per call.
    description: String,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new(Duration::from_secs(120))
    }
}

impl ShellTool {
    /// A tool that gives each command `timeout` to finish.
    pub(crate) fn new(timeout: Duration) -> Self {
        let shell = Shell::detect();
        let description = describe(&shell);
        Self {
            timeout,
            kill_grace: DEFAULT_KILL_GRACE,
            promote_on_timeout: true,
            shell,
            description,
        }
    }
}

#[async_trait::async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": format!(
                        "The command line to run through {}.",
                        self.shell.label
                    )
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Return as soon as the command starts, keeping it running as a job. Read its output with job_output and stop it with job_kill. No timeout applies."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn call(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        let args: Args =
            serde_json::from_value(arguments).map_err(|err| invalid_arguments(err.to_string()))?;

        if args.run_in_background && ctx.jobs.running() >= MAX_RUNNING_JOBS {
            return Ok(ToolOutcome::failure(failure_text(
                format!("This session already has {MAX_RUNNING_JOBS} jobs running."),
                Some("Stop one with job_kill before starting another."),
            )));
        }

        let mut child = match builder(ctx, &self.shell, &args.command) {
            Ok(mut command) => match command.spawn() {
                Ok(child) => child,
                Err(err) => {
                    let message = format!("The command did not start: {err}");
                    let hint = spawn_hint(&err, &self.shell);
                    return Ok(ToolOutcome::failure(failure_text(
                        message,
                        Some(hint.as_str()),
                    )));
                }
            },
            Err(err) => {
                let message = format!("The sandbox could not be prepared: {err}");
                let hint = "Nothing was run. A session in this mode needs a working sandbox \
                            runner; switching the session to Full access is the explicit way to \
                            run without one.";
                return Ok(ToolOutcome::failure(failure_text(message, Some(hint))));
            }
        };
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        let job = ctx.jobs.start(JobKind::Shell, args.command.clone());
        let mut task = spawn_producer(
            child,
            stdout,
            stderr,
            ctx.jobs.clone(),
            job.id,
            job.cancel.clone(),
            job.output.clone(),
        );

        if args.run_in_background {
            ctx.jobs.mark_background(job.id);
            let read = job.output.read();
            let reply = serde_json::json!({
                "status": "running",
                "job_id": job.id.to_string(),
                "output": read.text,
                "lossy": read.lossy,
            });
            return Ok(ToolOutcome::success(reply.to_string()));
        }

        tokio::select! {
            result = &mut task => self.finish(result, ctx, job),
            _ = tokio::time::sleep(self.timeout) => {
                if self.promote_on_timeout {
                    ctx.jobs.mark_background(job.id);
                    let read = job.output.read();
                    let reply = serde_json::json!({
                        "status": "running",
                        "job_id": job.id.to_string(),
                        "output": read.text,
                        "lossy": read.lossy,
                    });
                    return Ok(ToolOutcome::success(reply.to_string()));
                }
                ctx.jobs.kill(job.id);
                let _ = tokio::time::timeout(self.kill_grace, &mut task).await;
                ctx.jobs.remove(job.id);
                let message = format!("Stopped after {:?} without finishing.", self.timeout);
                let hint = "Whatever the command started may still be running: the signal reaches \
                            the shell, not its children. Check for a leftover process before \
                            retrying, and split the work into steps that finish inside the limit.";
                return Ok(ToolOutcome::failure(failure_text(message, Some(hint))));
            }
            _ = ctx.cancel.cancelled() => {
                ctx.jobs.kill(job.id);
                let _ = tokio::time::timeout(self.kill_grace, &mut task).await;
                ctx.jobs.remove(job.id);
                let hint = "The command was interrupted. Whatever it started may still be running: \
                            the signal reaches the shell, not its children.";
                return Ok(stopped(hint));
            }
        }
    }
}

/// What a finished command produced.
type Collected = (Vec<u8>, Vec<u8>, std::io::Result<std::process::ExitStatus>);

/// Runs the command as the job's producer and reports its terminal state.
fn spawn_producer(
    child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    jobs: JobBoard,
    job_id: JobId,
    cancel: tokio_util::sync::CancellationToken,
    output: JobOutput,
) -> tokio::task::JoinHandle<Option<Collected>> {
    tokio::spawn(async move {
        let collected = tokio::select! {
            collected = collect(child, stdout, stderr, output) => Some(collected),
            _ = cancel.cancelled() => None,
        };
        let end = match &collected {
            Some((_, _, Ok(status))) => JobEnd::completed().with_detail(exit_detail(*status)),
            Some((_, _, Err(_))) => JobEnd::failed("the exit status is unavailable"),
            None => JobEnd::killed("stopped"),
        };
        jobs.finish(job_id, end);
        collected
    })
}

impl ShellTool {
    /// Turns the producer's result into the reply the model reads.
    fn finish(
        &self,
        result: Result<Option<Collected>, tokio::task::JoinError>,
        ctx: &ToolContext,
        job: crate::jobs::JobHandle,
    ) -> Result<ToolOutcome, ToolError> {
        ctx.jobs.remove(job.id);
        match result {
            Ok(Some((out, err, Ok(status)))) => {
                let (stdout, truncated) = ending(&String::from_utf8_lossy(&out), MAX_OUTPUT_BYTES);
                let (stderr, _) = ending(&String::from_utf8_lossy(&err), MAX_OUTPUT_BYTES);
                let reply = serde_json::json!({
                    "stdout": stdout,
                    "stderr": stderr,
                    // The shell ran, so a non-zero exit is the command's own news rather than a
                    // failed tool call. `is_error` is for the tool being unable to run it.
                    "exit_code": status.code(),
                    "truncated": truncated,
                });
                Ok(ToolOutcome::success(reply.to_string()))
            }
            Ok(Some((out, _, Err(err)))) => {
                let message = format!("The command ran but its exit status is unavailable: {err}");
                // Output was read, so whatever the command printed before it ended is still
                // worth reporting.
                let collected_so_far = String::from_utf8_lossy(&out);
                Ok(ToolOutcome::failure(failure_text(
                    message,
                    Some(&format!("stdout before it ended:\n{collected_so_far}")),
                )))
            }
            Ok(None) => Ok(stopped(
                "The command was stopped before it finished. Whatever it started may still be \
                 running.",
            )),
            Err(err) => Ok(ToolOutcome::failure(failure_text(
                format!("The command's output could not be collected: {err}"),
                None,
            ))),
        }
    }
}

/// The status line a completed job carries.
fn exit_detail(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code: {code}"),
        None => "the exit status is unavailable".to_owned(),
    }
}

/// Collects both streams while the command runs, then waits for it to exit.
///
/// Reading one stream to its end first would leave the child writing into a
/// full pipe, waiting for a reader that is not coming.
async fn collect(
    mut child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    output: JobOutput,
) -> Collected {
    let out = read_capped_into(stdout, output.clone(), false, MAX_CAPTURE_BYTES);
    let err = read_capped_into(stderr, output, true, MAX_CAPTURE_BYTES);
    let (out, err, status) = join!(out, err, child.wait());
    (out, err, status)
}

/// The command set up to run `command` in `ctx`'s working directory.
fn builder(ctx: &ToolContext, shell: &Shell, command: &str) -> Result<Command, SandboxUnavailable> {
    let mut raw: Vec<OsString> = Vec::with_capacity(shell.args.len() + 2);
    raw.push(shell.program.as_os_str().to_os_string());
    raw.extend(shell.args.iter().map(OsString::from));
    raw.push(OsString::from(command));

    let (program, args) = match &ctx.sandbox {
        SandboxPolicy::Unrestricted => {
            let mut args = raw.into_iter();
            let program = args.next().expect("the shell program is always first");
            (program, args.collect::<Vec<_>>())
        }
        SandboxPolicy::Bounded(policy) => {
            let wrapped = wrap_argv(&raw, policy)?;
            let mut args = wrapped.argv.into_iter();
            let program = args.next().expect("the wrapper always names a program");
            (program, args.collect::<Vec<_>>())
        }
    };

    let mut child = Command::new(program);
    child
        .args(args)
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // An abandoned child would keep running with nobody reading what it
        // writes, and eventually block on a full pipe.
        .kill_on_drop(true);

    // Nothing inherited is kept, so a key the agent has no business reading is
    // not one `env` can print. What is kept is what the interpreter cannot start
    // without.
    child.env_clear();
    keep_environment(&mut child);
    Ok(child)
}

/// Puts back the environment a shell cannot start without, and none of the rest.
///
/// On Unix that is where programs live and where the user's own configuration is
/// read from. On Windows it is the plumbing every program reaches for without
/// being told to: where Windows lives, which interpreter runs a batch file, which
/// extensions count as executable, and where a temporary file may go.
#[cfg(unix)]
fn keep_environment(child: &mut Command) {
    child
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", std::env::var_os("HOME").unwrap_or_default());
}

#[cfg(windows)]
fn keep_environment(child: &mut Command) {
    for name in [
        "PATH",
        "SystemRoot",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
        "USERPROFILE",
    ] {
        child.env(name, std::env::var_os(name).unwrap_or_default());
    }
}

/// What to try when the spawn itself failed.
///
/// A spawn that does not happen means the shell is missing or the working
/// directory is gone, and the two call for opposite responses: nothing this tool
/// can fix, or a path the model chose wrong. The shell is named as it was
/// resolved, since on Windows that is whichever of the three layers answered.
fn spawn_hint(err: &std::io::Error, shell: &Shell) -> String {
    if directory_is_gone(err) {
        return format!(
            "Either the working directory does not exist, or {} is not where this expects it. \
             Check the path before running anything else from here.",
            shell.label
        );
    }

    match err.kind() {
        std::io::ErrorKind::PermissionDenied => {
            format!("{} exists but this process may not run it.", shell.label)
        }
        _ => "Nothing about the command was run, so retrying it as written will fail the \
              same way."
            .to_owned(),
    }
}

/// `ERROR_DIRECTORY`: the path named a directory that is not there.
const ERROR_DIRECTORY: i32 = 267;

/// Whether the spawn failed because the working directory is not there.
///
/// Windows answers a directory that has gone with its own code rather than with
/// "not found", so the code is read alongside the kind. No POSIX errno is 267, so
/// the second test is inert on the platforms that never use it.
fn directory_is_gone(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(ERROR_DIRECTORY)
}

/// Reads a stream to its end, keeping at most `cap` bytes and copying what it
/// reads into the job's output.
///
/// Draining continues past the cap: a reader that stopped there would close the
/// read end, and the child's next write would fail with a broken pipe instead
/// of letting it finish.
async fn read_capped_into<R>(reader: R, output: JobOutput, stderr: bool, cap: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut reader = reader;
    let mut kept = Vec::new();
    let mut buffer = vec![0_u8; 8 * 1024];
    // A read can end in the middle of a UTF-8 sequence. Those bytes wait for
    // the rest of the character instead of becoming a replacement mark.
    let mut pending = Vec::new();
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                pending.extend_from_slice(&buffer[..read]);
                append_pending(&output, &mut pending, stderr);
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(read);
                    kept.extend_from_slice(&buffer[..take]);
                }
            }
            // An error part-way through has already yielded what came before it, and
            // that is worth more to the model than the error.
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        append(&output, &String::from_utf8_lossy(&pending), stderr);
    }
    kept
}

/// Appends the readable part of `pending`, keeping an incomplete character at
/// its end for the next read.
fn append_pending(output: &JobOutput, pending: &mut Vec<u8>, stderr: bool) {
    match std::str::from_utf8(pending) {
        Ok(text) => {
            append(output, text, stderr);
            pending.clear();
        }
        Err(err) => {
            let valid = err.valid_up_to();
            let text = std::str::from_utf8(&pending[..valid]).expect("a valid UTF-8 prefix");
            append(output, text, stderr);
            match err.error_len() {
                // The tail is the start of a character the next read completes.
                None => {
                    pending.drain(..valid);
                }
                // Invalid bytes are replaced rather than held for a read that
                // may never complete them.
                Some(_) => {
                    append(output, &String::from_utf8_lossy(&pending[valid..]), stderr);
                    pending.clear();
                }
            }
        }
    }
}

fn append(output: &JobOutput, text: &str, stderr: bool) {
    if stderr {
        output.append_stderr(text);
    } else {
        output.append(text);
    }
}

/// The last `limit` bytes of `text`, and whether anything was dropped.
fn ending(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    // A byte index can land inside a character, and half of one is not text.
    let mut at = text.len() - limit;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    (text[at..].to_owned(), true)
}

fn invalid_arguments(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments {
        name: NAME.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::FAILURE_MARKER;
    use super::*;

    /// A directory for one test to run in, emptied first so a rerun starts from
    /// the same place.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("srud-shell-tests").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            cwd: dir.to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            sandbox: crate::sandbox::SandboxPolicy::Unrestricted,
            jobs: crate::jobs::JobBoard::new(),
        }
    }

    /// Runs `command`, expecting well-formed arguments.
    async fn run(dir: &std::path::Path, command: &str) -> ToolOutcome {
        ShellTool::default()
            .call(&ctx(dir), serde_json::json!({ "command": command }))
            .await
            .expect("the arguments match the schema")
    }

    /// The reply, asserting the tool ran the command.
    fn reply(outcome: &ToolOutcome) -> serde_json::Value {
        assert!(!outcome.is_error, "expected a run: {}", outcome.output);
        serde_json::from_str(&outcome.output).expect("the reply is JSON")
    }

    #[tokio::test]
    async fn reports_what_a_command_printed() {
        let dir = scratch("prints");
        let out = reply(&run(&dir, "echo hello").await);

        // The line ending belongs to the shell: a Windows shell ends a line with
        // CRLF, so the assertion is on the text rather than on the bytes ending
        // it.
        assert_eq!(out["stdout"].as_str().expect("stdout").trim_end(), "hello");
        assert_eq!(out["stderr"], "");
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["truncated"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_command_is_reported_rather_than_a_failed_tool() {
        // The exit code is the command's own news, so the reply is a success:
        // what failed was the command, not the tool that ran it.
        let dir = scratch("failing");
        let outcome = run(&dir, "echo out; echo err >&2; exit 3").await;
        let out = reply(&outcome);

        assert_eq!(out["stdout"], "out\n");
        assert_eq!(out["stderr"], "err\n");
        assert_eq!(out["exit_code"], 3);
        assert!(!outcome.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_the_end_of_output_longer_than_the_reply() {
        let dir = scratch("long");
        // The marker comes last, so it is in the reply only if the front was the part
        // given up.
        let command =
            "i=0; while [ $i -lt 20000 ]; do echo padding; i=$((i+1)); done; echo THE-END";
        let out = reply(&run(&dir, command).await);

        assert_eq!(out["truncated"], true);
        assert!(
            out["stdout"]
                .as_str()
                .expect("stdout")
                .ends_with("THE-END\n"),
            "the end of the output is kept"
        );
        assert!(
            out["stdout"].as_str().expect("stdout").len() <= MAX_OUTPUT_BYTES,
            "the reply stays within its budget"
        );
    }

    #[tokio::test]
    async fn runs_in_the_working_directory() {
        let dir = scratch("cwd");
        std::fs::write(dir.join("marker.txt"), "here").expect("fixture");
        let out = reply(&run(&dir, "ls").await);

        assert!(
            out["stdout"]
                .as_str()
                .expect("stdout")
                .contains("marker.txt"),
            "the command saw the working directory: {}",
            out["stdout"]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn does_not_hand_the_command_the_hosts_environment() {
        let dir = scratch("env");
        // Set here, so the assertion does not rest on the developer's own shell.
        std::env::set_var("SRUD_SHELL_TEST_SECRET", "leaked");
        let out = reply(&run(&dir, "echo \"[$SRUD_SHELL_TEST_SECRET]\"").await);
        std::env::remove_var("SRUD_SHELL_TEST_SECRET");

        assert_eq!(
            out["stdout"], "[]\n",
            "the variable did not reach the command"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_outlasts_its_budget_moves_to_the_background() {
        let dir = scratch("timeout");
        let context = ctx(&dir);
        let tool = ShellTool::new(Duration::from_millis(150));
        let outcome = tool
            .call(&context, serde_json::json!({ "command": "sleep 30" }))
            .await
            .expect("the arguments match the schema");

        assert!(!outcome.is_error);
        let reply: serde_json::Value =
            serde_json::from_str(&outcome.output).expect("the reply is JSON");
        assert_eq!(reply["status"], "running");
        let id = reply["job_id"]
            .as_str()
            .expect("the reply names the job")
            .parse::<crate::jobs::JobId>()
            .expect("the id is well formed");
        assert_eq!(context.jobs.list().len(), 1);

        context.jobs.kill(id);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_outlasts_its_budget_is_stopped_when_promotion_is_off() {
        let dir = scratch("timeout-no-promotion");
        let mut tool = ShellTool::new(Duration::from_millis(150));
        tool.promote_on_timeout = false;
        tool.kill_grace = Duration::from_millis(100);
        let context = ctx(&dir);

        let outcome = tool
            .call(&context, serde_json::json!({ "command": "sleep 30" }))
            .await
            .expect("the arguments match the schema");

        assert!(outcome.is_error);
        assert!(
            outcome.output.contains("Stopped after"),
            "the reply says it was stopped: {}",
            outcome.output
        );
        assert!(context.jobs.list().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_returns_before_it_finishes() {
        let dir = scratch("background");
        let context = ctx(&dir);
        let outcome = ShellTool::default()
            .call(
                &context,
                serde_json::json!({
                    "command": "sleep 0.2; echo done",
                    "run_in_background": true
                }),
            )
            .await
            .expect("the arguments match the schema");

        assert!(!outcome.is_error);
        let reply: serde_json::Value =
            serde_json::from_str(&outcome.output).expect("the reply is JSON");
        assert_eq!(reply["status"], "running");
        let id = reply["job_id"]
            .as_str()
            .expect("the reply names the job")
            .parse::<crate::jobs::JobId>()
            .expect("the id is well formed");
        assert_eq!(context.jobs.list().len(), 1);

        for _ in 0..100 {
            if context
                .jobs
                .get(id)
                .is_some_and(|job| job.status.is_terminal())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let notices = context.jobs.take_notices();
        assert_eq!(notices.len(), 1, "the completion is reported once");
        assert_eq!(notices[0].id, id);
        assert!(context
            .jobs
            .output(id)
            .expect("the job output")
            .read()
            .text
            .contains("done"));
        context.jobs.remove(id);
    }

    #[tokio::test]
    async fn background_jobs_are_capped_per_session() {
        let dir = scratch("background-limit");
        let context = ctx(&dir);
        let held: Vec<_> = (0..MAX_RUNNING_JOBS)
            .map(|_| context.jobs.start(JobKind::Shell, "held"))
            .collect();

        let outcome = ShellTool::default()
            .call(
                &context,
                serde_json::json!({ "command": "echo hi", "run_in_background": true }),
            )
            .await
            .expect("the arguments match the schema");

        assert!(outcome.is_error);
        assert!(outcome.output.contains("jobs running"));

        for job in held {
            context.jobs.finish(job.id, JobEnd::killed("test"));
        }
    }

    #[test]
    fn a_character_split_across_reads_is_not_replaced() {
        let context = ctx(&scratch("utf8-split"));
        let job = context.jobs.start(JobKind::Shell, "printf");
        let bytes = "你".as_bytes();

        let mut pending = bytes[..1].to_vec();
        append_pending(&job.output, &mut pending, false);
        assert_eq!(pending.len(), 1, "the incomplete character waits");

        pending.extend_from_slice(&bytes[1..]);
        append_pending(&job.output, &mut pending, false);

        assert!(pending.is_empty());
        assert_eq!(job.output.read().text, "你");
        context.jobs.finish(job.id, JobEnd::completed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_command_leaves_no_job_behind() {
        let dir = scratch("no-job");
        let context = ctx(&dir);

        let outcome = ShellTool::default()
            .call(&context, serde_json::json!({ "command": "echo hi" }))
            .await
            .expect("the arguments match the schema");

        assert!(!outcome.is_error);
        assert!(context.jobs.list().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_a_command_that_is_still_running() {
        // The token fires while `sleep` runs, so the stop has to end the call
        // then — not when the command finishes, and not at the tool's timeout.
        let dir = scratch("stopped-running");
        let context = ctx(&dir);
        let cancel = context.cancel.clone();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.cancel();
        });

        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            ShellTool::new(Duration::from_secs(60))
                .call(&context, serde_json::json!({ "command": "sleep 30" })),
        )
        .await
        .expect("the stop ended the call rather than waiting for the command")
        .expect("the arguments match the schema");
        stopper.abort();

        assert!(outcome.is_error, "a stopped command is not a result");
        assert!(
            outcome.output.contains("Stopped by the user."),
            "the failure names the stop: {}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn a_command_that_cannot_be_started_is_a_failed_outcome() {
        // A path nothing has created, so the spawn itself fails. `scratch` would have
        // made the directory, and then there would be nothing to fail.
        let dir = std::env::temp_dir()
            .join("srud-shell-tests")
            .join("never-created");
        let _ = std::fs::remove_dir_all(&dir);
        let outcome = run(&dir, "echo hello").await;

        assert!(
            outcome.is_error,
            "a missing working directory is the tool's problem"
        );
        assert!(
            outcome.output.contains("did not start"),
            "the reply says the command never started: {}",
            outcome.output
        );
        assert!(
            outcome.output.contains("working directory does not exist"),
            "the reply names the likely cause: {}",
            outcome.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_killed_by_a_signal_reports_no_exit_code() {
        // There is no exit code, so the reply says null rather than a number standing
        // in for one.
        let dir = scratch("signalled");
        let out = reply(&run(&dir, "kill -TERM $$").await);

        assert_eq!(out["exit_code"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn output_larger_than_the_capture_budget_does_not_hang() {
        // A pipe holds far less than the capture budget, so a reader that stopped
        // at the budget would break the pipe under the command mid-run. The
        // command has to finish — proven by its exit code and the marker it
        // writes last, which survives the output being cut — and the reply says
        // the output was cut.
        let dir = scratch("flood");
        #[cfg(unix)]
        let command = "i=0; while [ $i -lt 60000 ]; do echo a-fairly-long-line-of-padding; \
                       i=$((i+1)); done; echo done > flood-finished.txt";
        // The Windows shell is PowerShell; cmd is only the fallback beneath it.
        #[cfg(windows)]
        let command = "1..60000 | ForEach-Object { 'a-fairly-long-line-of-padding' }; \
                       'done' | Out-File -Encoding ascii flood-finished.txt";
        let out = reply(&run(&dir, command).await);

        assert_eq!(out["truncated"], true);
        assert_eq!(out["exit_code"], 0, "the command finished on its own");
        let marker = std::fs::read_to_string(dir.join("flood-finished.txt"))
            .expect("the command ran to its last statement");
        assert!(marker.contains("done"));
    }

    /// The cap limits what is kept, not what is read: a reader that stopped at
    /// the cap would drop the read end and break the pipe under the writer.
    /// `duplex` models that pipe — a write after the read end is gone fails with
    /// `BrokenPipe` — so this holds on every platform, whatever the shell
    /// tolerates.
    #[tokio::test]
    async fn reading_past_the_cap_lets_the_writer_finish() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut writer, &vec![b'x'; 4096]).await
        });
        let ctx = ctx(&std::env::temp_dir());
        let job = ctx.jobs.start(JobKind::Shell, "flood");
        let kept = read_capped_into(reader, job.output, false, 1024).await;

        assert_eq!(kept.len(), 1024);
        writer
            .await
            .expect("the writer task ran")
            .expect("the writer reached the end without a broken pipe");
    }

    #[tokio::test]
    async fn a_result_never_carries_the_marker() {
        // The marker is the only thing telling the two apart, so a result that
        // happened to print it would make itself unreadable.
        let dir = scratch("collision");
        let outcome = run(&dir, "echo '[tool error] not really'").await;
        reply(&outcome);

        assert!(!outcome.is_error, "the command ran, so it is a result");
        assert!(
            !outcome.output.starts_with(FAILURE_MARKER),
            "the marker is only at the front: {}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn an_unknown_argument_is_refused() {
        let dir = scratch("unknown-argument");
        let err = ShellTool::default()
            .call(
                &ctx(&dir),
                serde_json::json!({ "command": "echo hi", "cwd": "/etc" }),
            )
            .await
            .expect_err("unknown fields are refused rather than ignored");
        assert!(matches!(err, ToolError::InvalidArguments { .. }));
    }

    /// What the resolved interpreter actually does.
    ///
    /// The POSIX tests above spell their commands for a shell Windows does not
    /// start, so they are not run here; these are the same shapes written for
    /// PowerShell, which is what a command goes through on this platform.
    #[cfg(windows)]
    mod windows {
        use super::*;

        /// A resolution that named an absent program would otherwise only fail
        /// in whichever test ran first, with the reason buried in its output.
        #[tokio::test]
        async fn the_resolved_interpreter_runs() {
            let shell = Shell::detect();
            assert!(
                shell.program.is_file(),
                "{} was resolved to {}, which is not a file",
                shell.label,
                shell.program.display()
            );

            let dir = scratch("windows-resolved");
            let out = reply(&run(&dir, "echo started").await);
            assert_eq!(out["exit_code"], 0);
        }

        /// A failing command is the command's own news, not a failed tool call —
        /// including the error stream, which PowerShell writes on its own.
        #[tokio::test]
        async fn a_failing_command_is_reported_rather_than_a_failed_tool() {
            let dir = scratch("windows-failing");
            let outcome = run(&dir, "echo out; [Console]::Error.WriteLine('err'); exit 3").await;
            let out = reply(&outcome);

            assert_eq!(out["stdout"].as_str().expect("stdout").trim_end(), "out");
            assert_eq!(out["stderr"].as_str().expect("stderr").trim_end(), "err");
            assert_eq!(out["exit_code"], 3);
            assert!(!outcome.is_error);
        }

        /// Long output is cut from the front here too, so the end survives.
        #[tokio::test]
        async fn keeps_the_end_of_output_longer_than_the_reply() {
            let dir = scratch("windows-long");
            let command = "1..20000 | ForEach-Object { 'padding' }; 'THE-END'";
            let out = reply(&run(&dir, command).await);
            let stdout = out["stdout"].as_str().expect("stdout");

            assert_eq!(out["truncated"], true);
            assert!(stdout.contains("THE-END"), "the end of the output is kept");
            assert!(
                stdout.len() <= MAX_OUTPUT_BYTES,
                "the reply stays within its budget"
            );
        }

        /// The environment is bare here too: what this process holds is not what
        /// the command can read.
        #[tokio::test]
        async fn does_not_hand_the_command_the_hosts_environment() {
            let dir = scratch("windows-env");
            std::env::set_var("SRUD_SHELL_TEST_SECRET", "leaked");
            let out = reply(&run(&dir, "echo \"[$env:SRUD_SHELL_TEST_SECRET]\"").await);
            std::env::remove_var("SRUD_SHELL_TEST_SECRET");

            assert_eq!(
                out["stdout"].as_str().expect("stdout").trim_end(),
                "[]",
                "the variable did not reach the command"
            );
        }

        /// A command that outlasts its budget is stopped, and the reply says
        /// what was left behind.
        #[tokio::test]
        async fn stops_a_command_that_outlasts_its_budget() {
            let dir = scratch("windows-timeout");
            let tool = ShellTool::new(Duration::from_millis(300));
            let outcome = tool
                .call(
                    &ctx(&dir),
                    serde_json::json!({ "command": "Start-Sleep -Seconds 30" }),
                )
                .await
                .expect("the arguments match the schema");

            assert!(outcome.is_error);
            assert!(
                outcome.output.contains("Stopped after"),
                "the reply says it was stopped: {}",
                outcome.output
            );
        }

        /// A command still running is ended by the stop, not by its own timeout
        /// or by finishing.
        #[tokio::test]
        async fn stops_a_command_that_is_still_running() {
            let dir = scratch("windows-stopped-running");
            let context = ctx(&dir);
            let cancel = context.cancel.clone();
            let stopper = tokio::spawn(async move {
                // Long enough for the shell to have started the command.
                tokio::time::sleep(Duration::from_millis(700)).await;
                cancel.cancel();
            });

            let outcome = tokio::time::timeout(
                Duration::from_secs(10),
                ShellTool::new(Duration::from_secs(60)).call(
                    &context,
                    serde_json::json!({ "command": "Start-Sleep -Seconds 30" }),
                ),
            )
            .await
            .expect("the stop ended the call rather than waiting for the command")
            .expect("the arguments match the schema");
            stopper.abort();

            assert!(outcome.is_error, "a stopped command is not a result");
            assert!(
                outcome.output.contains("Stopped by the user."),
                "the failure names the stop: {}",
                outcome.output
            );
        }

        /// A command that stops itself comes back as a result rather than a hung
        /// call.
        ///
        /// Windows has no "killed by a signal": a process that does not finish
        /// ends with whatever code its killer chose, so there is always a number
        /// here — what matters is that it is not one that reads as success.
        #[tokio::test]
        async fn a_command_that_stops_itself_is_reported_rather_than_hanging() {
            let dir = scratch("windows-signalled");
            let out = reply(&run(&dir, "Stop-Process -Id $PID -Force").await);

            assert_ne!(
                out["exit_code"], 0,
                "a command that did not finish does not report success: {out}"
            );
        }

        /// What the model is given: the interpreter this tool will really start,
        /// and no promise of one the machine does not have.
        #[test]
        fn the_description_names_the_interpreter_it_resolved() {
            let tool = ShellTool::default();
            let description = tool.description();

            assert!(
                description.contains(tool.shell.label),
                "the description names {}: {description}",
                tool.shell.label
            );
            assert!(
                !description.contains("/bin/sh"),
                "no POSIX shell is promised on Windows: {description}"
            );
            assert!(
                tool.parameters()["properties"]["command"]["description"]
                    .as_str()
                    .is_some_and(|text| text.contains(tool.shell.label)),
                "the argument is described as going to the same interpreter"
            );
        }

        /// The Store package is where a `bash.exe` that is really the WSL
        /// launcher lives, and where PowerShell cannot be started by the account
        /// a sandbox runs as. Neither is a shell to hand a command to.
        #[test]
        fn a_store_package_is_not_startable() {
            for path in [
                r"C:\Users\user\AppData\Local\Microsoft\WindowsApps\pwsh.exe",
                r"C:\Program Files\WindowsApps\Microsoft.PowerShell_8wekyb3d8bbwe\pwsh.exe",
                r"C:\Users\user\AppData\Local\Microsoft\WindowsApps\bash.exe",
            ] {
                assert!(
                    is_store_package(std::path::Path::new(path)),
                    "{path} is under WindowsApps"
                );
                assert!(!is_startable(std::path::Path::new(path)));
            }

            assert!(!is_store_package(std::path::Path::new(
                r"C:\Program Files\PowerShell\7\pwsh.exe"
            )));
        }
    }
}

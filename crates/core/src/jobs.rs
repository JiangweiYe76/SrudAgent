//! Background work that outlives the tool call that started it.
//!
//! A job belongs to the session whose board created it. The board mints the id,
//! keeps the job's state and output, and hands the producer a cancellation
//! token; the producer runs the work and reports the terminal state. Starting a
//! turn, notifying a client, and recording the job in a session log belong to
//! the layers that consume the board, not to this module.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;

/// Output kept per job before the oldest bytes are dropped.
const DEFAULT_RETAINED_BYTES: usize = 256 * 1024;

/// How many job changes a subscriber may fall behind before losing them.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Identifies one job within the board that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(u64);

impl JobId {
    /// The number behind the id.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "job-{}", self.0)
    }
}

impl Serialize for JobId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for JobId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Number(u64),
            Text(String),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Number(number) => Ok(Self(number)),
            Repr::Text(text) => text.parse().map_err(serde::de::Error::custom),
        }
    }
}

/// Why a string is not a job id.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a job id; write job-<number>")]
pub struct InvalidJobId(pub String);

impl FromStr for JobId {
    type Err = InvalidJobId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let number = text.strip_prefix("job-").unwrap_or(text);
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(InvalidJobId(text.to_owned()));
        }
        number
            .parse()
            .map(Self)
            .map_err(|_| InvalidJobId(text.to_owned()))
    }
}

/// What kind of work a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// A shell command.
    Shell,
}

impl JobKind {
    /// How the kind is written in model-visible text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
        }
    }
}

/// Where a job is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// The producer is still running.
    Running,
    /// The producer finished successfully.
    Completed,
    /// The producer stopped because of an error.
    Failed,
    /// The producer stopped because someone cancelled it.
    Killed,
}

impl JobStatus {
    /// Whether this status ends the job's lifecycle.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    /// How the status is written in model-visible text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

/// The terminal state a producer reports when its work ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobEnd {
    status: JobStatus,
    detail: Option<String>,
}

impl JobEnd {
    /// The work finished successfully.
    #[must_use]
    pub fn completed() -> Self {
        Self {
            status: JobStatus::Completed,
            detail: None,
        }
    }

    /// The work stopped because of an error.
    #[must_use]
    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            status: JobStatus::Failed,
            detail: Some(detail.into()),
        }
    }

    /// The work stopped because it was cancelled.
    #[must_use]
    pub fn killed(detail: impl Into<String>) -> Self {
        Self {
            status: JobStatus::Killed,
            detail: Some(detail.into()),
        }
    }

    /// Attaches the reason shown beside the status.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// The terminal status.
    #[must_use]
    pub fn status(&self) -> JobStatus {
        self.status
    }

    /// The terminal reason, when the producer reported one.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

/// What a producer receives when its job starts.
#[derive(Debug, Clone)]
pub struct JobHandle {
    /// The job's id, used to finish or cancel it through the board.
    pub id: JobId,
    /// The buffer the producer appends its output to.
    pub output: JobOutput,
    /// Fires when the job is cancelled.
    pub cancel: CancellationToken,
}

/// One job as a reader sees it, without the producer's resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    /// Which job.
    pub id: JobId,
    /// What kind of work it runs.
    pub kind: JobKind,
    /// The one-line label supplied when it started.
    pub label: String,
    /// Its lifecycle state.
    pub status: JobStatus,
    /// The terminal reason, once the job ended.
    pub detail: Option<String>,
}

/// A change a client can render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    /// The job was left running after its call returned.
    Started(JobSummary),
    /// A background job reached a terminal state.
    Settled(JobSummary),
    /// A background job left the board.
    Removed(JobId),
}

/// One consuming read from a job's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRead {
    /// Everything appended since the previous read, or the retained tail when
    /// bytes were dropped before the reader got to them.
    pub text: String,
    /// Whether bytes the reader had not read were dropped before this read.
    pub lossy: bool,
}

/// The output buffer shared by a job and its readers.
#[derive(Debug, Clone)]
pub struct JobOutput {
    state: Arc<Mutex<OutputState>>,
}

#[derive(Debug)]
struct OutputState {
    chunks: VecDeque<Chunk>,
    /// Total bytes ever appended.
    total: u64,
    /// Absolute offset the model has consumed up to.
    cursor: u64,
    /// Bytes currently retained across `chunks`.
    retained: usize,
    /// Upper bound on `retained`.
    retain: usize,
}

#[derive(Debug)]
struct Chunk {
    /// Absolute offset of this chunk's first byte.
    offset: u64,
    text: String,
    /// Whether the chunk came from the command's error stream.
    stderr: bool,
}

impl JobOutput {
    fn new(retain: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(OutputState {
                chunks: VecDeque::new(),
                total: 0,
                cursor: 0,
                retained: 0,
                retain,
            })),
        }
    }

    /// Appends text produced by the job's standard output.
    pub fn append(&self, text: &str) {
        self.append_chunk(text, false);
    }

    /// Appends text produced by the job's error stream.
    pub fn append_stderr(&self, text: &str) {
        self.append_chunk(text, true);
    }

    fn append_chunk(&self, text: &str, stderr: bool) {
        if text.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("job output lock poisoned");
        let offset = state.total;
        state.total += text.len() as u64;
        state.retained += text.len();
        state.chunks.push_back(Chunk {
            offset,
            text: text.to_owned(),
            stderr,
        });
        while state.retained > state.retain {
            let Some(front) = state.chunks.pop_front() else {
                break;
            };
            state.retained -= front.text.len();
        }
    }

    /// Takes everything appended since the previous read.
    ///
    /// The cursor advances to the end of the buffer. When bytes were dropped
    /// before the cursor reached them, the read carries the retained tail and
    /// reports `lossy` instead of failing.
    #[must_use]
    pub fn read(&self) -> OutputRead {
        let mut state = self.state.lock().expect("job output lock poisoned");
        let first = state
            .chunks
            .front()
            .map_or(state.total, |chunk| chunk.offset);
        let lossy = state.cursor < first;
        let text = render(
            state
                .chunks
                .iter()
                .filter(|chunk| chunk.offset + chunk.text.len() as u64 > state.cursor),
        );
        state.cursor = state.total;
        OutputRead { text, lossy }
    }

    /// Returns at most `max_bytes` from the end without moving the cursor.
    #[must_use]
    pub fn tail(&self, max_bytes: usize) -> String {
        let state = self.state.lock().expect("job output lock poisoned");
        let text = render(state.chunks.iter());
        if text.len() <= max_bytes {
            return text;
        }
        let mut start = text.len() - max_bytes;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text[start..].to_owned()
    }
}

/// Joins chunks for a reader: standard output first, error output after it as
/// one labelled section.
fn render<'a>(chunks: impl Iterator<Item = &'a Chunk>) -> String {
    let mut out = String::new();
    let mut err = String::new();
    for chunk in chunks {
        if chunk.stderr {
            err.push_str(&chunk.text);
        } else {
            out.push_str(&chunk.text);
        }
    }
    if err.is_empty() {
        out
    } else if out.is_empty() {
        format!("[stderr]\n{err}")
    } else {
        format!("{out}\n[stderr]\n{err}")
    }
}

/// The jobs started by one session.
#[derive(Debug, Clone)]
pub struct JobBoard {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    next: AtomicU64,
    /// Jobs that have not reported a terminal state.
    running: AtomicUsize,
    retained_bytes: usize,
    jobs: Mutex<HashMap<JobId, Arc<JobEntry>>>,
    /// Completions of backgrounded jobs that no reader has taken yet.
    notices: Mutex<Vec<JobSummary>>,
    /// Changes clients can subscribe to. Sending without a receiver is fine.
    events: broadcast::Sender<JobEvent>,
}

#[derive(Debug)]
struct JobEntry {
    kind: JobKind,
    label: String,
    state: Mutex<JobState>,
    output: JobOutput,
    cancel: CancellationToken,
    /// Wakes readers waiting for the terminal state.
    settled: Notify,
}

#[derive(Debug)]
struct JobState {
    status: JobStatus,
    detail: Option<String>,
    /// Whether the producer was left running after its call returned.
    backgrounded: bool,
    /// Whether this completion has already been queued for the model.
    notified: bool,
    /// Why someone asked the job to stop, when they said.
    ///
    /// Used as the terminal detail of a killed job so the completion notice can
    /// say who stopped it rather than the producer's generic sentence.
    stop: Option<String>,
}

impl JobEntry {
    fn summary(&self, id: JobId) -> JobSummary {
        let state = self.state.lock().expect("job state lock poisoned");
        JobSummary {
            id,
            kind: self.kind,
            label: self.label.clone(),
            status: state.status,
            detail: state.detail.clone(),
        }
    }
}

impl Default for JobBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl JobBoard {
    /// A board retaining the default amount of output per job.
    #[must_use]
    pub fn new() -> Self {
        Self::with_retained_bytes(DEFAULT_RETAINED_BYTES)
    }

    /// A board retaining at most `retained_bytes` per job.
    #[must_use]
    pub fn with_retained_bytes(retained_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                next: AtomicU64::new(1),
                running: AtomicUsize::new(0),
                retained_bytes,
                jobs: Mutex::new(HashMap::new()),
                notices: Mutex::new(Vec::new()),
                events: broadcast::channel(EVENT_CHANNEL_CAPACITY).0,
            }),
        }
    }

    /// Registers a job and hands the producer its handle.
    pub fn start(&self, kind: JobKind, label: impl Into<String>) -> JobHandle {
        let id = JobId(self.inner.next.fetch_add(1, Ordering::Relaxed));
        let entry = Arc::new(JobEntry {
            kind,
            label: label.into(),
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                detail: None,
                backgrounded: false,
                notified: false,
                stop: None,
            }),
            output: JobOutput::new(self.inner.retained_bytes),
            cancel: CancellationToken::new(),
            settled: Notify::new(),
        });
        let handle = JobHandle {
            id,
            output: entry.output.clone(),
            cancel: entry.cancel.clone(),
        };
        self.inner
            .jobs
            .lock()
            .expect("jobs lock poisoned")
            .insert(id, entry);
        self.inner.running.fetch_add(1, Ordering::Relaxed);
        handle
    }

    /// Puts a job this board did not start onto it, already settled.
    ///
    /// Used when a session is rebuilt: a job left running in a previous process
    /// has no producer here, so it is reported as finished without one. The
    /// completion is queued for the model exactly as a live one would be, and
    /// the id is kept as it was so a model that remembers it reads the terminal
    /// state instead of an unknown one.
    pub fn restore(&self, kind: JobKind, label: impl Into<String>, id: JobId, end: JobEnd) {
        let entry = Arc::new(JobEntry {
            kind,
            label: label.into(),
            state: Mutex::new(JobState {
                status: end.status(),
                detail: end.detail().map(str::to_owned),
                backgrounded: true,
                // The notice below is the one delivery this job will get.
                notified: true,
                stop: None,
            }),
            output: JobOutput::new(self.inner.retained_bytes),
            cancel: CancellationToken::new(),
            settled: Notify::new(),
        });
        self.inner
            .jobs
            .lock()
            .expect("jobs lock poisoned")
            .insert(id, entry.clone());
        // Ids handed out later must not collide with one already in the record.
        self.inner
            .next
            .fetch_max(id.get().saturating_add(1), Ordering::Relaxed);
        self.push_notice(entry.summary(id));
    }

    /// Records the job's terminal state.
    ///
    /// The first report wins: a later one is ignored, so a cancellation racing
    /// a producer's own completion cannot rewrite the outcome. A job that was
    /// left running after its call returns queues one completion notice.
    /// Returns whether this call recorded the state.
    pub fn finish(&self, id: JobId, end: JobEnd) -> bool {
        let Some(entry) = self.entry(id) else {
            return false;
        };
        let (notify, backgrounded) = {
            let mut state = entry.state.lock().expect("job state lock poisoned");
            if state.status.is_terminal() {
                return false;
            }
            state.status = end.status;
            // A stop that was asked for names the reason the job ended; the
            // producer only knows it was cancelled, not who asked.
            state.detail = if end.status == JobStatus::Killed {
                state.stop.take().or(end.detail)
            } else {
                end.detail
            };
            let notify = state.backgrounded && !state.notified;
            if notify {
                state.notified = true;
            }
            (notify, state.backgrounded)
        };
        self.inner.running.fetch_sub(1, Ordering::Relaxed);
        if notify {
            self.push_notice(entry.summary(id));
        }
        if backgrounded {
            self.emit(JobEvent::Settled(entry.summary(id)));
        }
        entry.settled.notify_waiters();
        true
    }

    /// Marks a running job as left behind by its call.
    ///
    /// A job that already finished is reported immediately, so a timeout racing
    /// the producer's own completion cannot lose the notice.
    pub fn mark_background(&self, id: JobId) -> bool {
        let Some(entry) = self.entry(id) else {
            return false;
        };
        let (notify, terminal) = {
            let mut state = entry.state.lock().expect("job state lock poisoned");
            if state.backgrounded {
                return true;
            }
            state.backgrounded = true;
            let terminal = state.status.is_terminal();
            let notify = terminal && !state.notified;
            if notify {
                state.notified = true;
            }
            (notify, terminal)
        };
        if notify {
            self.push_notice(entry.summary(id));
        }
        let summary = entry.summary(id);
        self.emit(JobEvent::Started(summary.clone()));
        if terminal {
            self.emit(JobEvent::Settled(summary));
        }
        true
    }

    /// Returns whether a completion is waiting for the model.
    #[must_use]
    pub fn has_notices(&self) -> bool {
        !self
            .inner
            .notices
            .lock()
            .expect("job notices lock poisoned")
            .is_empty()
    }

    /// Takes every completion notice waiting for the model.
    #[must_use]
    pub fn take_notices(&self) -> Vec<JobSummary> {
        std::mem::take(
            &mut *self
                .inner
                .notices
                .lock()
                .expect("job notices lock poisoned"),
        )
    }

    /// Drops a completion notice the caller has already delivered.
    ///
    /// Also marks the job notified, so a settlement racing this call cannot
    /// queue a second notice after the caller has read the terminal state.
    pub fn discard_notice(&self, id: JobId) {
        if let Some(entry) = self.entry(id) {
            entry
                .state
                .lock()
                .expect("job state lock poisoned")
                .notified = true;
        }
        self.inner
            .notices
            .lock()
            .expect("job notices lock poisoned")
            .retain(|notice| notice.id != id);
    }

    fn push_notice(&self, notice: JobSummary) {
        self.inner
            .notices
            .lock()
            .expect("job notices lock poisoned")
            .push(notice);
    }

    fn emit(&self, event: JobEvent) {
        let _ = self.inner.events.send(event);
    }

    /// Asks a running job to stop.
    ///
    /// Only the producer's cancellation token fires; the terminal state is
    /// reported through [`JobBoard::finish`] once its work actually stops.
    /// Returns whether a running job was asked.
    pub fn kill(&self, id: JobId) -> bool {
        self.stop(id, None)
    }

    /// Asks a running job to stop, recording why for its completion.
    ///
    /// The reason becomes the job's terminal detail, so a completion notice can
    /// say who stopped it. Returns whether a running job was asked.
    pub fn kill_with(&self, id: JobId, reason: impl Into<String>) -> bool {
        self.stop(id, Some(reason.into()))
    }

    fn stop(&self, id: JobId, reason: Option<String>) -> bool {
        let Some(entry) = self.entry(id) else {
            return false;
        };
        {
            let mut state = entry.state.lock().expect("job state lock poisoned");
            if state.status.is_terminal() {
                return false;
            }
            if reason.is_some() {
                state.stop = reason;
            }
        }
        entry.cancel.cancel();
        true
    }

    /// Forgets a job and returns the projection it had.
    ///
    /// Used by callers whose job finished while they were still waiting, so a
    /// job the model never saw an id for does not stay listed.
    pub fn remove(&self, id: JobId) -> Option<JobSummary> {
        let entry = self
            .inner
            .jobs
            .lock()
            .expect("jobs lock poisoned")
            .remove(&id)?;
        let (running, backgrounded) = {
            let state = entry.state.lock().expect("job state lock poisoned");
            (!state.status.is_terminal(), state.backgrounded)
        };
        if running {
            self.inner.running.fetch_sub(1, Ordering::Relaxed);
        }
        entry.settled.notify_waiters();
        if backgrounded {
            self.emit(JobEvent::Removed(id));
        }
        Some(entry.summary(id))
    }

    /// Returns how many jobs have not reported a terminal state.
    #[must_use]
    pub fn running(&self) -> usize {
        self.inner.running.load(Ordering::Relaxed)
    }

    /// Subscribes to changes in this session's background jobs.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<JobEvent> {
        self.inner.events.subscribe()
    }

    /// Returns one job's projection.
    #[must_use]
    pub fn get(&self, id: JobId) -> Option<JobSummary> {
        self.entry(id).map(|entry| entry.summary(id))
    }

    /// Waits for the job to settle, the timeout to pass, or cancellation.
    ///
    /// Returns the projection at the moment the wait ended. A timed-out or
    /// cancelled wait leaves the job running.
    pub async fn wait(
        &self,
        id: JobId,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Option<JobSummary> {
        let entry = self.entry(id)?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register before reading the state, so a settlement between the
            // check and the wait cannot be missed.
            let notified = entry.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let summary = entry.summary(id);
            if summary.status.is_terminal() {
                return Some(summary);
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Some(summary);
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(remaining) => return Some(entry.summary(id)),
                () = cancel.cancelled() => return Some(entry.summary(id)),
            }
        }
    }

    /// Returns every job, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<JobSummary> {
        let entries: Vec<(JobId, Arc<JobEntry>)> = {
            let jobs = self.inner.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .map(|(id, entry)| (*id, entry.clone()))
                .collect()
        };
        let mut summaries: Vec<JobSummary> = entries
            .into_iter()
            .map(|(id, entry)| entry.summary(id))
            .collect();
        summaries.sort_by_key(|summary| summary.id);
        summaries
    }

    /// Returns the buffer a job's output is appended to.
    #[must_use]
    pub fn output(&self, id: JobId) -> Option<JobOutput> {
        self.entry(id).map(|entry| entry.output.clone())
    }

    /// Asks every job on the board to stop.
    pub fn cancel_all(&self) {
        let entries: Vec<Arc<JobEntry>> = {
            let jobs = self.inner.jobs.lock().expect("jobs lock poisoned");
            jobs.values().cloned().collect()
        };
        for entry in entries {
            entry.cancel.cancel();
        }
    }

    fn entry(&self, id: JobId) -> Option<Arc<JobEntry>> {
        self.inner
            .jobs
            .lock()
            .expect("jobs lock poisoned")
            .get(&id)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_increase_and_list_oldest_first() {
        let board = JobBoard::new();
        let first = board.start(JobKind::Shell, "first");
        let second = board.start(JobKind::Shell, "second");

        assert_eq!(first.id.get(), 1);
        assert_eq!(second.id.get(), 2);
        assert_eq!(
            board.list(),
            vec![
                JobSummary {
                    id: first.id,
                    kind: JobKind::Shell,
                    label: "first".into(),
                    status: JobStatus::Running,
                    detail: None,
                },
                JobSummary {
                    id: second.id,
                    kind: JobKind::Shell,
                    label: "second".into(),
                    status: JobStatus::Running,
                    detail: None,
                },
            ]
        );
    }

    #[test]
    fn the_first_terminal_report_wins() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 60");

        assert!(board.finish(job.id, JobEnd::completed().with_detail("exit code: 0")));
        assert!(!board.finish(job.id, JobEnd::failed("late failure")));

        let summary = board.get(job.id).expect("the job is listed");
        assert_eq!(summary.status, JobStatus::Completed);
        assert_eq!(summary.detail.as_deref(), Some("exit code: 0"));
    }

    #[test]
    fn killing_fires_the_producer_token() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 60");

        assert!(!job.cancel.is_cancelled());
        assert!(board.kill(job.id));
        assert!(job.cancel.is_cancelled());
        assert_eq!(
            board.get(job.id).expect("the job is listed").status,
            JobStatus::Running,
            "the producer still reports the terminal state"
        );

        assert!(board.finish(job.id, JobEnd::killed("signal: 9")));
        assert!(!board.kill(job.id));
    }

    #[test]
    fn a_kill_reason_becomes_the_terminal_detail() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 60");
        assert!(board.mark_background(job.id));

        assert!(board.kill_with(job.id, "stopped by the user"));
        assert!(job.cancel.is_cancelled());
        assert!(board.finish(job.id, JobEnd::killed("stopped")));

        let summary = board.get(job.id).expect("the job is listed");
        assert_eq!(summary.status, JobStatus::Killed);
        assert_eq!(summary.detail.as_deref(), Some("stopped by the user"));

        // A user-asked stop is still a completion: the model is told, unlike a
        // job the model stopped itself.
        let notices = board.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].detail.as_deref(), Some("stopped by the user"));
    }

    #[test]
    fn a_restored_job_reads_as_settled_and_queues_its_notice() {
        let board = JobBoard::new();
        let id: JobId = "job-7".parse().expect("a job id");
        board.restore(
            JobKind::Shell,
            "npm test",
            id,
            JobEnd::killed("no longer available after restart"),
        );

        let summary = board.get(id).expect("the job is listed");
        assert_eq!(summary.status, JobStatus::Killed);
        assert_eq!(
            summary.detail.as_deref(),
            Some("no longer available after restart")
        );
        assert_eq!(board.running(), 0);

        let notices = board.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].id, id);

        // A job started after the restore continues past the restored id.
        let next = board.start(JobKind::Shell, "next");
        assert_eq!(next.id.get(), 8);
        board.finish(next.id, JobEnd::completed());
    }

    #[test]
    fn removing_a_job_takes_it_out_of_the_board() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "ls");
        board.finish(job.id, JobEnd::completed());

        let removed = board.remove(job.id).expect("the job was listed");
        assert_eq!(removed.status, JobStatus::Completed);
        assert!(board.get(job.id).is_none());
        assert!(board.list().is_empty());
    }

    #[test]
    fn a_read_advances_the_cursor_and_tail_does_not() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "printf");
        job.output.append("hello");

        assert_eq!(job.output.tail(3), "llo");
        assert_eq!(
            job.output.read(),
            OutputRead {
                text: "hello".into(),
                lossy: false,
            }
        );
        assert_eq!(
            job.output.read(),
            OutputRead {
                text: String::new(),
                lossy: false,
            }
        );

        job.output.append(" world");
        assert_eq!(job.output.read().text, " world");
    }

    #[test]
    fn dropped_bytes_make_the_next_read_lossy() {
        let board = JobBoard::with_retained_bytes(2);
        let job = board.start(JobKind::Shell, "printf");

        job.output.append("abc");
        let read = job.output.read();
        assert!(read.lossy);
        assert_eq!(read.text, "");
    }

    #[test]
    fn cancelling_the_board_stops_every_job() {
        let board = JobBoard::new();
        let first = board.start(JobKind::Shell, "one");
        let second = board.start(JobKind::Shell, "two");

        board.cancel_all();

        assert!(first.cancel.is_cancelled());
        assert!(second.cancel.is_cancelled());
    }

    #[test]
    fn job_ids_parse_from_their_display_form() {
        let id: JobId = "job-3".parse().expect("a displayed id parses");
        assert_eq!(id.get(), 3);
        assert_eq!("3".parse::<JobId>().expect("a bare number parses").get(), 3);

        for text in ["", "job-", "job-x", "j-3", "-3"] {
            assert!(text.parse::<JobId>().is_err(), "{text:?} parsed");
        }
    }

    #[test]
    fn job_ids_serialize_as_their_display_form() {
        let id: JobId = "job-3".parse().expect("a displayed id parses");
        assert_eq!(
            serde_json::to_value(id).expect("an id serialises"),
            serde_json::json!("job-3")
        );
        assert_eq!(
            serde_json::from_value::<JobId>(serde_json::json!("job-3"))
                .expect("a string reads back"),
            id
        );
        assert_eq!(
            serde_json::from_value::<JobId>(serde_json::json!(3)).expect("a number reads back"),
            id
        );
    }

    #[test]
    fn stderr_is_rendered_as_its_own_section() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "printf");
        job.output.append("out");
        job.output.append_stderr("err");

        assert_eq!(job.output.read().text, "out\n[stderr]\nerr");
    }

    #[test]
    fn a_backgrounded_job_reports_its_completion_once() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 60");

        assert!(board.mark_background(job.id));
        assert!(board.finish(job.id, JobEnd::completed().with_detail("exit code: 0")));

        let notices = board.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].id, job.id);
        assert_eq!(notices[0].status, JobStatus::Completed);
        assert_eq!(notices[0].detail.as_deref(), Some("exit code: 0"));

        assert!(board.take_notices().is_empty());
        assert!(board.mark_background(job.id), "already marked");
        assert!(board.take_notices().is_empty(), "no second notice");
    }

    #[test]
    fn a_job_finished_before_it_was_backgrounded_still_reports() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "echo hi");

        assert!(board.finish(job.id, JobEnd::completed()));
        assert!(board.take_notices().is_empty());
        assert!(board.mark_background(job.id));

        assert_eq!(board.take_notices().len(), 1);
    }

    #[test]
    fn an_inline_job_reports_nothing() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "echo hi");

        assert!(board.finish(job.id, JobEnd::completed()));
        assert!(board.take_notices().is_empty());
    }

    #[test]
    fn running_counts_jobs_until_they_settle() {
        let board = JobBoard::new();
        assert_eq!(board.running(), 0);

        let first = board.start(JobKind::Shell, "one");
        let second = board.start(JobKind::Shell, "two");
        assert_eq!(board.running(), 2);

        assert!(board.finish(first.id, JobEnd::completed()));
        assert_eq!(board.running(), 1);

        assert!(board.remove(second.id).is_some());
        assert_eq!(board.running(), 0);
        assert!(!board.finish(second.id, JobEnd::completed()));
        assert_eq!(board.running(), 0);
    }

    #[tokio::test]
    async fn waiting_returns_when_the_job_settles() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 1");
        let waiter = board.clone();
        let id = job.id;
        let cancel = CancellationToken::new();
        let waiting = tokio::spawn(async move {
            waiter
                .wait(id, Duration::from_secs(1), &cancel)
                .await
                .expect("the job exists")
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(board.finish(id, JobEnd::completed().with_detail("exit code: 0")));

        let summary = waiting.await.expect("the waiter runs");
        assert_eq!(summary.status, JobStatus::Completed);
        assert_eq!(summary.detail.as_deref(), Some("exit code: 0"));
    }

    #[tokio::test]
    async fn a_timed_out_wait_leaves_the_job_running() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 1");

        let summary = board
            .wait(job.id, Duration::from_millis(10), &CancellationToken::new())
            .await
            .expect("the job exists");

        assert_eq!(summary.status, JobStatus::Running);
        board.finish(job.id, JobEnd::killed("test"));
    }

    #[test]
    fn background_jobs_announce_start_and_settle() {
        let board = JobBoard::new();
        let mut events = board.subscribe();
        let job = board.start(JobKind::Shell, "sleep 1");
        assert!(events.try_recv().is_err(), "starting is not announced");

        assert!(board.mark_background(job.id));
        assert!(matches!(events.try_recv(), Ok(JobEvent::Started(_))));

        assert!(board.finish(job.id, JobEnd::completed()));
        assert!(matches!(events.try_recv(), Ok(JobEvent::Settled(_))));
    }

    #[test]
    fn inline_jobs_announce_nothing() {
        let board = JobBoard::new();
        let mut events = board.subscribe();
        let job = board.start(JobKind::Shell, "echo hi");

        assert!(board.finish(job.id, JobEnd::completed()));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn discarding_a_notice_removes_it() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 1");
        assert!(board.mark_background(job.id));
        assert!(board.finish(job.id, JobEnd::completed()));
        assert_eq!(board.take_notices().len(), 1);

        board.discard_notice(job.id);
        assert!(board.take_notices().is_empty());
    }

    #[test]
    fn discarding_before_settlement_suppresses_the_notice() {
        let board = JobBoard::new();
        let job = board.start(JobKind::Shell, "sleep 1");
        assert!(board.mark_background(job.id));
        board.discard_notice(job.id);

        assert!(board.finish(job.id, JobEnd::completed()));
        assert!(board.take_notices().is_empty());
    }
}

//! Bounded admission, isolated child conversions and job progress for node
//! mode. The HTTP layer only authenticates and streams bodies into private
//! files; everything after that lives here so queued jobs hold no RAM and a
//! crashing conversion cannot take the node down.

use crate::config::NodeConfig;
use crate::node::{
    node_convert_id_from_digest, sub_key, tier_multiplier, SessionClaims, MAX_META_BYTES,
};
use crate::storage::{dir_size, private_dir_all, private_write, AppState, MapMeta};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::{oneshot, Mutex, Notify, Semaphore};

/// How often finished/expired jobs are swept, even without new requests.
const SWEEP_INTERVAL: Duration = Duration::from_secs(15);
/// A child's progress lines are small; a runaway child must not fill the heap.
const MAX_PROGRESS_LINE: usize = 16 * 1024;
/// Rolling window used for the average conversion duration.
const MAX_DURATIONS: usize = 24;
/// Last lines kept per job. Older lines are dropped, never accumulated.
const MAX_JOB_LOGS: usize = 200;
/// Stored log text is capped after redaction so a verbose child cannot grow a
/// job reply without bound.
const MAX_LOG_CHARS: usize = 512;

/// Prefix of the one structured marker a conversion child may emit on stderr.
/// The value is a fixed code, never raw child text.
pub(crate) const FAIL_MARKER: &str = "SCPRP_JOB_ERROR=";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum JobState {
    Queued,
    Running,
    Done,
    Failed,
}

impl JobState {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

/// Every generic job/conversion error returned to a client is one of these
/// fixed strings. Child output, file paths, tokens and exception text never
/// reach a job reply or an audit line. The two quota/ownership errors keep
/// their long-standing wording because they are policy decisions, not child
/// failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobError {
    ConversionTimeout,
    ConverterKilled,
    ConverterExited,
    PlaceUnreadable,
    RobloxUploadFailed,
    ShuttingDown,
    ConversionFailed,
    OwnerConflict,
    QuotaExceeded,
}

impl JobError {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::ConversionTimeout => "conversion timed out",
            Self::ConverterKilled => "converter was killed",
            Self::ConverterExited => "converter exited with an error",
            Self::PlaceUnreadable => "the place file could not be read",
            Self::RobloxUploadFailed => "Roblox asset upload failed",
            Self::ShuttingDown => "node is shutting down",
            Self::ConversionFailed => "conversion failed",
            Self::OwnerConflict => "Map belongs to another user",
            Self::QuotaExceeded => "Quota exceeded",
        }
    }
}

/// One redacted converter line. `seq` is monotonic per job so a polling app can
/// pass the last sequence back as `logCursor` and receive only newer lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct LogLine {
    pub seq: u64,
    pub text: String,
}

/// A bounded ring buffer of redacted lines. The buffer owns no child text
/// beyond its capped entries; secrets are stripped before a line is stored.
#[derive(Clone, Debug, Default)]
struct LogBuffer {
    lines: VecDeque<LogLine>,
    next_seq: u64,
}

impl LogBuffer {
    fn push(&mut self, raw: &str, secrets: &[String]) {
        let text = redact_line(raw, secrets);
        self.next_seq = self.next_seq.saturating_add(1);
        self.lines.push_back(LogLine {
            seq: self.next_seq,
            text,
        });
        while self.lines.len() > MAX_JOB_LOGS {
            self.lines.pop_front();
        }
    }

    fn since(&self, cursor: u64) -> Vec<LogLine> {
        self.lines
            .iter()
            .filter(|line| line.seq > cursor)
            .cloned()
            .collect()
    }

    fn cursor(&self) -> u64 {
        self.lines.back().map_or(0, |line| line.seq)
    }
}

/// Strip everything a child could echo that must never reach a job reply: the
/// Roblox key, session/API tokens, absolute and home paths, and signed URLs.
/// Unknown high-entropy words are dropped as well, so a secret the node was
/// not told about still does not survive.
pub(crate) fn redact_line(raw: &str, secrets: &[String]) -> String {
    let mut text = raw.replace('\0', "");
    for secret in secrets {
        if secret.len() >= 4 && text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), "[redacted]");
        }
    }
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&redact_word(word));
    }
    let count = out.chars().count();
    if count > MAX_LOG_CHARS {
        let keep = MAX_LOG_CHARS - "[...]".len();
        out = out.chars().take(keep).collect();
        out.push_str("[...]");
    }
    out
}

fn redact_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if word.contains("://")
        || lower.starts_with("www.")
        || word.contains('?')
        || lower.contains("signature=")
        || lower.contains("token=")
        || lower.contains("key=")
    {
        return "[url]".to_string();
    }
    if word.starts_with('/')
        || word.starts_with('\\')
        || word.starts_with('~')
        || lower.starts_with("$home")
        || lower.contains("/home/")
        || lower.contains("/users/")
        || lower.contains("/root/")
        || word.contains(":\\")
    {
        return "[path]".to_string();
    }
    if looks_like_token(word) {
        return "[token]".to_string();
    }
    if looks_like_key(word) {
        return "[redacted]".to_string();
    }
    word.to_string()
}

/// Session tokens are dot-separated base64url segments. A JWT-like string
/// with two or more long segments is treated as a credential even when a
/// child appends an extra segment.
fn looks_like_token(word: &str) -> bool {
    let mut segments = 0;
    for part in word.split('.') {
        if part.len() < 6
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

/// Long mixed-case alphanumeric words are API keys even when the node was not
/// given their value. Map ids (lower-case hex and a hyphen) are preserved.
fn looks_like_key(word: &str) -> bool {
    if word.len() < 18
        || !word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return false;
    }
    let mut upper = false;
    let mut lower = false;
    let mut digit = false;
    for byte in word.bytes() {
        if byte.is_ascii_uppercase() {
            upper = true;
        } else if byte.is_ascii_lowercase() {
            lower = true;
        } else if byte.is_ascii_digit() {
            digit = true;
        }
    }
    upper && lower && digit
}

/// A child may report a precise cause with a fixed marker. Only the listed
/// codes are accepted; anything else falls back to exit-status classification.
fn reason_from_marker(line: &str) -> Option<JobError> {
    reason_from_code(line.strip_prefix(FAIL_MARKER)?)
}

fn reason_from_code(code: &str) -> Option<JobError> {
    match code.trim() {
        "place-unreadable" => Some(JobError::PlaceUnreadable),
        "roblox-upload-failed" => Some(JobError::RobloxUploadFailed),
        "killed" => Some(JobError::ConverterKilled),
        "timeout" => Some(JobError::ConversionTimeout),
        "shutdown" => Some(JobError::ShuttingDown),
        _ => None,
    }
}

/// Translate only observable facts: a wall-clock timeout, a signal death, the
/// exit status and a fixed marker. No child text is consulted.
fn classify_child(
    saw_converted: bool,
    success: bool,
    signal_death: bool,
    timed_out: bool,
    marker: Option<JobError>,
) -> Result<(), JobError> {
    if timed_out {
        return Err(JobError::ConversionTimeout);
    }
    if signal_death {
        return Err(JobError::ConverterKilled);
    }
    if let Some(error) = marker {
        return Err(error);
    }
    if !success {
        return Err(JobError::ConverterExited);
    }
    if !saw_converted {
        return Err(JobError::ConversionFailed);
    }
    Ok(())
}

#[derive(Clone, Serialize)]
pub(crate) struct JobResult {
    pub id: String,
    pub token: String,
    pub addon: String,
    pub url: String,
}

#[derive(Clone)]
struct JobView {
    state: JobState,
    stage: String,
    percent: u8,
    detail: String,
    result: Option<JobResult>,
    error: Option<JobError>,
    started: Option<Instant>,
    finished: Option<Instant>,
    cached: bool,
}

struct Job {
    id: String,
    owner: String,
    claims: SessionClaims,
    /// Whether the addon this job returns carries sign text; also applied when
    /// the result comes from the cache. Off unless the caller opts in.
    signs: bool,
    input: PathBuf,
    work_dir: PathBuf,
    expected_id: String,
    created: Instant,
    view: Mutex<JobView>,
    /// Redacted converter lines, written through a std mutex so their order is
    /// the order the child emitted them.
    logs: StdMutex<LogBuffer>,
    /// Wakes a task waiting for a semaphore permit when it is cancelled.
    cancel: Notify,
    /// Wakes `/v1/import` waiting for the terminal state.
    done: Notify,
    kill: Mutex<Option<oneshot::Sender<()>>>,
    cancelled: AtomicBool,
}

/// A snapshot of a job as returned by `GET /v1/job/<id>`.
#[derive(Clone)]
pub(crate) struct JobSnapshot {
    pub state: JobState,
    pub stage: String,
    pub percent: u8,
    pub detail: String,
    pub position: usize,
    pub eta_secs: Option<u64>,
    pub result: Option<JobResult>,
    pub error: Option<JobError>,
    pub logs: Vec<LogLine>,
    pub log_cursor: u64,
    pub cached: bool,
}

/// Everything a conversion child needs, without a bearer token or a session
/// id. The API key is piped to stdin, never passed in argv or the environment.
pub(crate) struct ConvertRequest {
    pub input: PathBuf,
    /// Private staging for this one job; deleted when the job ends.
    pub work_dir: PathBuf,
    /// Persistent, shared cache root; never deleted by job cleanup.
    pub asset_cache_dir: PathBuf,
    pub api_key: String,
    pub owner: String,
    pub expected_id: String,
    pub timeout: Duration,
    pub memory_mb: u64,
    pub progress: Arc<dyn Fn(String) + Send + Sync>,
    /// Receives raw child lines; the job layer sanitises before storing.
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

pub(crate) enum ConvertOutcome {
    Converted { id: String },
    Failed(JobError),
    Cancelled,
}

/// Injectable so unit tests can exercise queueing, progress, cancellation and
/// child failures without spawning the test binary as a child.
pub(crate) trait JobRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        request: ConvertRequest,
        cancel: oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = ConvertOutcome> + Send + 'a>>;
}

impl<T: JobRunner + ?Sized> JobRunner for Arc<T> {
    fn run<'a>(
        &'a self,
        request: ConvertRequest,
        cancel: oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = ConvertOutcome> + Send + 'a>> {
        (**self).run(request, cancel)
    }
}

pub(crate) struct ProcessRunner;

impl JobRunner for ProcessRunner {
    fn run<'a>(
        &'a self,
        request: ConvertRequest,
        cancel: oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = ConvertOutcome> + Send + 'a>> {
        Box::pin(async move { run_child(request, cancel).await })
    }
}

pub(crate) enum Admission {
    Accepted { id: String, position: usize },
    /// An identical completed map already belongs to this session. The job is
    /// created in `Done` state; no child runs and no quota is spent.
    Cached { id: String, result: JobResult },
    Busy,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusReply {
    pub version: &'static str,
    pub active: usize,
    pub queued: usize,
    pub capacity: usize,
    pub uptime_secs: u64,
}

pub(crate) struct JobManager {
    app: Arc<AppState>,
    config: NodeConfig,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    queue: Mutex<VecDeque<String>>,
    /// Running conversions. One permit is held for the whole child lifetime.
    conversions: Arc<Semaphore>,
    active: AtomicUsize,
    durations: Mutex<VecDeque<Duration>>,
    install_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Wakes queued jobs whose owner just freed a per-user running slot.
    slot_freed: Notify,
    runner: Arc<dyn JobRunner>,
    started: Instant,
    shutdown: AtomicBool,
}

impl JobManager {
    pub(crate) fn new(
        app: Arc<AppState>,
        config: NodeConfig,
        conversions: Arc<Semaphore>,
        runner: Arc<dyn JobRunner>,
    ) -> Arc<Self> {
        let manager = Arc::new(Self {
            app,
            config,
            jobs: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            conversions,
            active: AtomicUsize::new(0),
            durations: Mutex::new(VecDeque::new()),
            install_locks: Mutex::new(HashMap::new()),
            slot_freed: Notify::new(),
            runner,
            started: Instant::now(),
            shutdown: AtomicBool::new(false),
        });
        manager.start_sweeper();
        manager
    }

    /// Check the node-wide and per-user limits, then take ownership of the
    /// already-streamed private input file. A rejected job leaves the caller
    /// to delete that file.
    pub(crate) async fn enqueue(
        self: &Arc<Self>,
        claims: &SessionClaims,
        input: PathBuf,
        digest: &[u8],
        signs: bool,
    ) -> Admission {
        let owner = sub_key(&claims.sub);
        let id = format!("{:016x}{:016x}", rand::random::<u128>(), rand::random::<u128>());
        let expected_id = node_convert_id_from_digest(&owner, digest);
        // A byte-identical map already owned by this session needs neither a
        // converter nor a Roblox upload. Ownership is checked here, not just
        // at the route: another user's completed map is never a cache hit.
        if let Some(result) = self.cached_result(&expected_id, &owner, signs).await {
            let now = Instant::now();
            let input_path = input.clone();
            let job = Arc::new(Job {
                id: id.clone(),
                owner,
                claims: claims.clone(),
                signs,
                input,
                work_dir: self.config.data_dir.join(".jobs").join(&id).join("work"),
                expected_id,
                created: now,
                view: Mutex::new(JobView {
                    state: JobState::Done,
                    stage: "Done".to_string(),
                    percent: 100,
                    detail: String::new(),
                    result: Some(result.clone()),
                    error: None,
                    started: Some(now),
                    finished: Some(now),
                    cached: true,
                }),
                logs: StdMutex::new(LogBuffer::default()),
                cancel: Notify::new(),
                done: Notify::new(),
                kill: Mutex::new(None),
                cancelled: AtomicBool::new(false),
            });
            self.jobs.lock().await.insert(id.clone(), job);
            // No child will read this body; drop the private copy immediately.
            let _ = tokio::fs::remove_file(&input_path).await;
            return Admission::Cached { id, result };
        }
        let mut jobs = self.jobs.lock().await;
        let (mut running, mut queued) = (0usize, 0usize);
        for job in jobs.values() {
            if job.owner != owner {
                continue;
            }
            match job.view.lock().await.state {
                JobState::Queued => queued += 1,
                JobState::Running => running += 1,
                JobState::Done | JobState::Failed => {}
            }
        }
        let mut queue = self.queue.lock().await;
        let active = self.active.load(Ordering::SeqCst);
        let free_slot = active < self.config.max_convert && self.conversions.available_permits() > 0;
        // `user_inflight` limits running jobs; a session may additionally
        // hold exactly one queued job.
        if queued >= 1
            || running > self.config.user_inflight
            || (!free_slot && queue.len() >= self.config.queue_max)
        {
            return Admission::Busy;
        }
        let position = queue.len() + 1;
        let work_dir = self
            .config
            .data_dir
            .join(".jobs")
            .join(&id)
            .join("work");
        let job = Arc::new(Job {
            id: id.clone(),
            owner,
            claims: claims.clone(),
            signs,
            input,
            work_dir,
            expected_id,
            created: Instant::now(),
            view: Mutex::new(JobView {
                state: JobState::Queued,
                stage: "Queued".to_string(),
                percent: 0,
                detail: String::new(),
                result: None,
                error: None,
                started: None,
                finished: None,
                cached: false,
            }),
            logs: StdMutex::new(LogBuffer::default()),
            cancel: Notify::new(),
            done: Notify::new(),
            kill: Mutex::new(None),
            cancelled: AtomicBool::new(false),
        });
        let (kill_tx, kill_rx) = oneshot::channel();
        *job.kill.lock().await = Some(kill_tx);
        jobs.insert(id.clone(), job.clone());
        queue.push_back(id.clone());
        drop(queue);
        drop(jobs);
        let manager = self.clone();
        tokio::spawn(async move {
            manager.process(job, kill_rx).await;
        });
        Admission::Accepted { id, position }
    }

    /// A cache hit requires a fully installed map under the exact id this
    /// digest would produce, owned by this exact session. It never consults
    /// another user's maps, even for a trusted session.
    async fn cached_result(&self, id: &str, owner: &str, signs: bool) -> Option<JobResult> {
        let meta = self.app.meta(id).await?;
        if meta.node_sub.as_deref() != Some(owner) || meta.total == 0 {
            return None;
        }
        let pages = self.app.config.data_dir.join("maps").join(id).join("pages");
        if !tokio::task::spawn_blocking(move || pages.is_dir())
            .await
            .unwrap_or(false)
        {
            return None;
        }
        // Rebuild from the stored map for this request: a cache hit must still
        // honour the caller's sign-text choice, and ownership is rechecked.
        let addon = self
            .app
            .node_script_for_mode(id, owner, false, signs)
            .await
            .ok()
            .flatten()?;
        Some(JobResult {
            id: meta.id,
            token: meta.token,
            addon,
            url: self.config.public_base_url.clone(),
        })
    }

    async fn process(&self, job: Arc<Job>, kill_rx: oneshot::Receiver<()>) {
        // A slot is taken only while a child is alive. Waiting in the queue
        // therefore costs no permit and cannot starve other sessions.
        let cancel = job.cancel.notified();
        tokio::pin!(cancel);
        let permit = loop {
            let acquired = tokio::select! {
                permit = self.conversions.clone().acquire_owned() => permit.ok(),
                _ = &mut cancel => None,
            };
            let Some(permit) = acquired else {
                if self.shutdown.load(Ordering::SeqCst) {
                    self.fail_shutdown(&job).await;
                }
                self.cleanup_paths(&job).await;
                job.done.notify_waiters();
                self.slot_freed.notify_waiters();
                return;
            };
            if job.cancelled.load(Ordering::SeqCst) || self.shutdown.load(Ordering::SeqCst) {
                if self.shutdown.load(Ordering::SeqCst) {
                    self.fail_shutdown(&job).await;
                }
                self.cleanup_paths(&job).await;
                job.done.notify_waiters();
                self.slot_freed.notify_waiters();
                return;
            }
            // A queued job may not start while its owner still has
            // `user_inflight` conversions running, even if a slot is free.
            if self.user_running(&job.owner).await >= self.config.user_inflight {
                drop(permit);
                let freed = self.slot_freed.notified();
                tokio::pin!(freed);
                tokio::select! {
                    _ = &mut freed => {}
                    _ = &mut cancel => {
                        if self.shutdown.load(Ordering::SeqCst) {
                            self.fail_shutdown(&job).await;
                        }
                        self.cleanup_paths(&job).await;
                        job.done.notify_waiters();
                        self.slot_freed.notify_waiters();
                        return;
                    }
                }
                continue;
            }
            break permit;
        };
        {
            let mut queue = self.queue.lock().await;
            if let Some(at) = queue.iter().position(|id| id == &job.id) {
                queue.remove(at);
            }
            let mut view = job.view.lock().await;
            view.state = JobState::Running;
            view.stage = "Starting".to_string();
            view.started = Some(Instant::now());
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let progress = {
            let job = job.clone();
            Arc::new(move |stage: String| {
                let job = job.clone();
                tokio::spawn(async move {
                    let mut view = job.view.lock().await;
                    // Server-computed, monotonic and clamped against the
                    // previous progress of this job.
                    view.percent = progress_percent(&stage, view.percent);
                    view.detail = stage_counts(&stage).0;
                    view.stage = stage;
                });
            })
        };
        // Known secrets are passed to the redactor so an exact key, token or
        // private path echoed by a child is removed before it is stored.
        let secrets = vec![
            self.config.roblox_api_key.clone(),
            job.input.to_string_lossy().into_owned(),
            job.work_dir.to_string_lossy().into_owned(),
            self.config.data_dir.to_string_lossy().into_owned(),
            self.config.asset_cache_dir.to_string_lossy().into_owned(),
        ];
        let log_sink = {
            let job = job.clone();
            Arc::new(move |line: String| {
                if let Ok(mut logs) = job.logs.lock() {
                    logs.push(&line, &secrets);
                }
            })
        };
        let request = ConvertRequest {
            input: job.input.clone(),
            work_dir: job.work_dir.clone(),
            asset_cache_dir: self.config.asset_cache_dir.clone(),
            api_key: self.config.roblox_api_key.clone(),
            owner: job.owner.clone(),
            expected_id: job.expected_id.clone(),
            timeout: Duration::from_secs(self.config.convert_timeout_secs),
            memory_mb: self.config.child_memory_mb,
            progress,
            log: log_sink,
        };
        let started = Instant::now();
        let outcome = self.runner.run(request, kill_rx).await;
        let duration = started.elapsed();
        if self.shutdown.load(Ordering::SeqCst) {
            self.fail_shutdown(&job).await;
        } else if !job.cancelled.load(Ordering::SeqCst) {
            let result = match outcome {
                ConvertOutcome::Converted { id } => self.install(&job, &id).await,
                ConvertOutcome::Failed(error) => Err(error),
                ConvertOutcome::Cancelled => Err(JobError::ConverterKilled),
            };
            let mut view = job.view.lock().await;
            match result {
                Ok(result) => {
                    view.state = JobState::Done;
                    view.percent = 100;
                    view.stage = "Done".to_string();
                    view.detail.clear();
                    view.result = Some(result);
                }
                Err(error) => {
                    view.state = JobState::Failed;
                    view.error = Some(error);
                    view.stage = "Failed".to_string();
                }
            }
            view.finished = Some(Instant::now());
        }
        self.record_duration(duration).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        drop(permit);
        self.slot_freed.notify_waiters();
        self.cleanup_paths(&job).await;
        job.done.notify_waiters();
    }

    /// A graceful shutdown has a single fixed reason, reused verbatim in the
    /// job reply and in audit lines.
    async fn fail_shutdown(&self, job: &Arc<Job>) {
        let mut view = job.view.lock().await;
        if !view.state.is_terminal() {
            view.state = JobState::Failed;
            view.error = Some(JobError::ShuttingDown);
            view.stage = "Failed".to_string();
            view.finished = Some(Instant::now());
        }
    }

    async fn install(&self, job: &Arc<Job>, id: &str) -> Result<JobResult, JobError> {
        let staging = job.work_dir.join("maps").join(id);
        if !staging.is_dir() {
            return Err(JobError::ConversionFailed);
        }
        let owner = job.owner.as_str();
        let trusted = job.claims.tier == "trusted";
        let install_lock = self.install_lock(id).await;
        let _guard = install_lock.lock().await;
        let existing = self.app.meta(id).await;
        if !trusted
            && existing
                .as_ref()
                .is_some_and(|m| m.node_sub.as_deref() != Some(owner))
        {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(JobError::OwnerConflict);
        }
        let replaced = if existing.is_some() {
            self.app.map_bytes(id).await
        } else {
            0
        };
        let added = dir_size(&staging).saturating_sub(replaced);
        let within_quota = self.app.node_usage(owner).await;
        let (maps, bytes) = within_quota;
        let multiplier = tier_multiplier(&job.claims);
        if (self.config.user_max_maps > 0
            && maps >= self.config.user_max_maps.saturating_mul(multiplier as usize))
            || (self.config.user_max_bytes > 0
                && bytes.saturating_add(added)
                    > self.config.user_max_bytes.saturating_mul(multiplier))
            || (self.config.max_maps > 0 && self.app.map_count().await >= self.config.max_maps)
            || (self.config.storage_max_bytes > 0
                && self.app.total_bytes().await.saturating_add(added)
                    > self.config.storage_max_bytes)
        {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(JobError::QuotaExceeded);
        }
        let meta_bytes = {
            let file = tokio::fs::File::open(staging.join("meta.json"))
                .await
                .map_err(|_| JobError::ConversionFailed)?;
            let mut bytes = Vec::new();
            // Read one byte past the cap: a larger file fails without ever
            // being held in the parent's memory in full.
            file.take(MAX_META_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| JobError::ConversionFailed)?;
            if bytes.len() as u64 > MAX_META_BYTES {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(JobError::ConversionFailed);
            }
            bytes
        };
        let mut meta: MapMeta =
            serde_json::from_slice(&meta_bytes).map_err(|_| JobError::ConversionFailed)?;
        if meta.id != id {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(JobError::ConversionFailed);
        }
        // A fresh node may not have created the maps directory yet: the
        // conversion child worked in its own staging data directory.
        if private_dir_all(&self.app.config.data_dir.join("maps")).is_err() {
            return Err(JobError::ConversionFailed);
        }
        meta.node_sub = Some(owner.to_string());
        private_write(&staging.join("meta.json"), &serde_json::to_vec(&meta).expect("meta serialises"))
            .map_err(|_| JobError::ConversionFailed)?;
        self.app
            .import_bundle(&staging, meta.clone(), Some(owner), trusted)
            .await
            .map_err(|reason| {
                if reason == "map belongs to another user" || reason == "token belongs to another map" {
                    JobError::OwnerConflict
                } else {
                    JobError::ConversionFailed
                }
            })?;
        if self.app.load_one(&meta.id).await.ok().flatten().is_none() {
            return Err(JobError::ConversionFailed);
        }
        let addon = self
            .app
            .node_script_for_mode(&meta.id, owner, trusted, job.signs)
            .await
            .map_err(|_| JobError::ConversionFailed)?
            .ok_or(JobError::ConversionFailed)?;
        Ok(JobResult {
            id: meta.id,
            token: meta.token,
            addon,
            url: self.config.public_base_url.clone(),
        })
    }

    async fn user_running(&self, owner: &str) -> usize {
        let jobs: Vec<Arc<Job>> = self.jobs.lock().await.values().cloned().collect();
        let mut running = 0;
        for job in jobs {
            if job.owner == owner && job.view.lock().await.state == JobState::Running {
                running += 1;
            }
        }
        running
    }

    async fn install_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.install_locks.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn record_duration(&self, duration: Duration) {
        let mut durations = self.durations.lock().await;
        durations.push_back(duration);
        while durations.len() > MAX_DURATIONS {
            durations.pop_front();
        }
    }

    pub(crate) async fn average_duration(&self) -> Option<Duration> {
        let durations = self.durations.lock().await;
        if durations.is_empty() {
            return None;
        }
        let total: Duration = durations.iter().sum();
        Some(total / durations.len() as u32)
    }

    async fn cleanup_paths(&self, job: &Arc<Job>) {
        let _ = tokio::fs::remove_file(&job.input).await;
        let job_dir = job.work_dir.parent().unwrap_or(&job.work_dir);
        // Never delete a directory that holds the shared cache, even if a
        // deployment points NODE_ASSET_CACHE_DIR at a surprising location.
        if self.config.asset_cache_dir.starts_with(job_dir) {
            let _ = tokio::fs::remove_dir_all(&job.work_dir).await;
            return;
        }
        let _ = tokio::fs::remove_dir_all(job_dir).await;
    }

    pub(crate) async fn snapshot(&self, id: &str, owner: &str, cursor: u64) -> Option<JobSnapshot> {
        let job = self.jobs.lock().await.get(id).cloned()?;
        if job.owner != owner {
            return None;
        }
        let position = self.position(id).await;
        Some(job.snapshot(self.average_duration().await, position, cursor).await)
    }

    async fn position(&self, id: &str) -> usize {
        self.queue
            .lock()
            .await
            .iter()
            .position(|queued| queued == id)
            .map_or(0, |at| at + 1)
    }

    /// Used by the synchronous `/v1/import` wrapper. Returns even if the job
    /// was cancelled; the caller checks the state before using a result.
    pub(crate) async fn wait_terminal(&self, id: &str, limit: Duration) -> Option<JobSnapshot> {
        let job = self.jobs.lock().await.get(id).cloned()?;
        // Polling here avoids a lost-wakeup race between checking the state
        // and subscribing to a notification; only synchronous imports wait.
        let _ = tokio::time::timeout(limit, async {
            loop {
                if job.cancelled.load(Ordering::SeqCst)
                    || job.view.lock().await.state.is_terminal()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let position = self.position(id).await;
        Some(job.snapshot(self.average_duration().await, position, 0).await)
    }

    pub(crate) async fn cancel(&self, id: &str, owner: &str) -> bool {
        let job = {
            let mut jobs = self.jobs.lock().await;
            if !jobs.get(id).is_some_and(|job| job.owner == owner) {
                return false;
            }
            jobs.remove(id)
        };
        let Some(job) = job else {
            return false;
        };
        job.cancelled.store(true, Ordering::SeqCst);
        job.cancel.notify_waiters();
        if let Some(kill) = job.kill.lock().await.take() {
            let _ = kill.send(());
        }
        {
            let mut queue = self.queue.lock().await;
            if let Some(at) = queue.iter().position(|queued| queued == id) {
                queue.remove(at);
            }
        }
        job.done.notify_waiters();
        true
    }

    pub(crate) async fn status(&self) -> StatusReply {
        StatusReply {
            version: env!("CARGO_PKG_VERSION"),
            active: self.active.load(Ordering::SeqCst),
            queued: self.queue.lock().await.len(),
            capacity: self.config.max_convert,
            uptime_secs: self.started.elapsed().as_secs(),
        }
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let jobs = self.jobs.try_lock();
        if let Ok(jobs) = jobs {
            for job in jobs.values() {
                job.cancelled.store(true, Ordering::SeqCst);
                job.cancel.notify_waiters();
                if let Ok(mut kill) = job.kill.try_lock() {
                    if let Some(kill) = kill.take() {
                        let _ = kill.send(());
                    }
                }
            }
        }
    }

    fn start_sweeper(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_INTERVAL).await;
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                if manager.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                manager.sweep().await;
            }
        });
    }

    async fn sweep(&self) {
        let jobs: Vec<Arc<Job>> = self.jobs.lock().await.values().cloned().collect();
        let job_ttl = Duration::from_secs(self.config.job_ttl_secs);
        let result_ttl = Duration::from_secs(self.config.job_result_ttl_secs);
        let now = Instant::now();
        for job in jobs {
            let (finished, has_result) = {
                let view = job.view.lock().await;
                (view.finished, view.result.is_some())
            };
            let expired = if let Some(finished) = finished {
                now.duration_since(finished) >= job_ttl
            } else {
                now.duration_since(job.created) >= job_ttl
            };
            if expired {
                self.cancel(&job.id, &job.owner).await;
                continue;
            }
            if has_result && finished.is_some_and(|at| now.duration_since(at) >= result_ttl) {
                job.view.lock().await.result = None;
            }
        }
    }
}

impl Job {
    async fn snapshot(&self, average: Option<Duration>, position: usize, cursor: u64) -> JobSnapshot {
        let view = self.view.lock().await;
        let eta_secs = match view.state {
            JobState::Queued => average.map(|avg| avg.as_secs().saturating_mul(position as u64).max(1)),
            JobState::Running => average.map(|avg| {
                let remaining = 100u64.saturating_sub(u64::from(view.percent));
                avg.as_secs().saturating_mul(remaining).saturating_add(99) / 100
            }),
            JobState::Done | JobState::Failed => None,
        };
        let (logs, log_cursor) = {
            let logs = self.logs.lock().unwrap_or_else(|error| error.into_inner());
            (logs.since(cursor), logs.cursor())
        };
        JobSnapshot {
            state: view.state,
            stage: view.stage.clone(),
            percent: view.percent,
            detail: view.detail.clone(),
            position,
            eta_secs,
            result: view.result.clone(),
            error: view.error,
            logs,
            log_cursor,
            cached: view.cached,
        }
    }
}

/// Stage weights add up to 100. Counts inside a stage (`30/33`) refine the
/// percentage without ever moving it backwards.
fn stage_weights(stage: &str) -> Option<(u8, u8)> {
    let base = stage.split(':').next().unwrap_or(stage).trim();
    match base {
        "Reading the map" => Some((0, 5)),
        "Rebuilding unions"
        | "Getting unions from Roblox"
        | "Uploading union and pipe meshes"
        | "Making double-sided meshes" => Some((5, 40)),
        "Making the terrain from blocks"
        | "Working out the terrain"
        | "Uploading terrain"
        | "Trying failed terrain uploads again" => Some((45, 25)),
        "Optimising and saving the map" => Some((70, 20)),
        "Making the script" => Some((90, 10)),
        _ => None,
    }
}

/// Extract a `done/total` suffix, returning both the display detail and the
/// fraction of the stage that is complete.
pub(crate) fn stage_counts(stage: &str) -> (String, f64) {
    let Some((_, counts)) = stage.rsplit_once(": ") else {
        return (String::new(), 0.0);
    };
    let counts = counts.trim();
    let Some((done, total)) = counts.split_once('/') else {
        return (String::new(), 0.0);
    };
    let (Ok(done), Ok(total)) = (done.parse::<usize>(), total.parse::<usize>()) else {
        return (String::new(), 0.0);
    };
    if total == 0 {
        return (String::new(), 0.0);
    }
    let detail = format!("{}/{}", done.min(total), total);
    let fraction = done.min(total) as f64 / total as f64;
    (detail, fraction)
}

/// Server-computed, clamped and monotonic percentage for a progress event.
pub(crate) fn progress_percent(stage: &str, previous: u8) -> u8 {
    let Some((base, weight)) = stage_weights(stage) else {
        return previous.min(100);
    };
    let (detail, fraction) = stage_counts(stage);
    // A bare stage event means that stage finished; a counted one refines it.
    let fraction = if detail.is_empty() { 1.0 } else { fraction };
    let within = (f64::from(weight) * fraction).round() as u16;
    let raw = u16::from(base).saturating_add(within).min(100) as u8;
    raw.max(previous.min(100))
}

/// Everything the parent needs to know about a finished child. The only child
/// text kept is static marker codes; raw stderr never becomes a `JobError`.
struct ChildFacts {
    saw_converted: bool,
    success: bool,
    signal_death: bool,
    marker: Option<JobError>,
}

/// Run `bot local-convert` in a memory- and time-bounded child. Progress is
/// streamed as small JSON lines on stdout; stderr is drained on a second
/// thread and streamed to the job's redacting log sink so a verbose child can
/// never block on a full pipe. The blocking I/O lives on a spawn_blocking
/// thread, while cancellation and the wall clock are enforced by the async
/// side through a shared child handle.
async fn run_child(request: ConvertRequest, cancel: oneshot::Receiver<()>) -> ConvertOutcome {
    // A misconfigured cache inside the private work dir would be thrown away
    // by cleanup; refuse to start rather than silently losing uploaded assets.
    if request.asset_cache_dir.starts_with(&request.work_dir)
        || private_dir_all(&request.work_dir).is_err()
        || private_dir_all(&request.asset_cache_dir).is_err()
    {
        return ConvertOutcome::Failed(JobError::ConversionFailed);
    }
    let Ok(exe) = std::env::current_exe() else {
        return ConvertOutcome::Failed(JobError::ConversionFailed);
    };
    let handle: Arc<std::sync::Mutex<Option<std::process::Child>>> =
        Arc::new(std::sync::Mutex::new(None));
    let cancelled = Arc::new(AtomicBool::new(false));
    let killer = {
        let handle = handle.clone();
        let cancelled = cancelled.clone();
        tokio::spawn(async move {
            let _ = cancel.await;
            cancelled.store(true, Ordering::SeqCst);
            kill_handle(&handle);
        })
    };
    let blocking_handle = handle.clone();
    let blocking = tokio::task::spawn_blocking(move || {
        let handle = blocking_handle;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("local-convert")
            .arg("--input")
            .arg(&request.input)
            .arg("--data-dir")
            .arg(&request.work_dir)
            .arg("--asset-cache-dir")
            .arg(&request.asset_cache_dir)
            .arg("--node-sub")
            .arg(&request.owner)
            .arg("--api-key-stdin");
        cmd.env_clear();
        cmd.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        cmd.env("HOME", &request.work_dir);
        cmd.env("TMPDIR", &request.work_dir);
        #[cfg(target_os = "linux")]
        limit_child_allocator_arenas(&mut cmd);
        cmd.stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "linux")]
        {
            let limit = request.memory_mb.saturating_mul(1024 * 1024);
            // SAFETY: pre_exec runs after fork in the single-threaded child,
            // before exec, where calling setrlimit and nice is permitted.
            unsafe {
                cmd.pre_exec(move || apply_child_limits(limit));
            }
        }
        let child = cmd.spawn().map_err(|_| ())?;
        {
            let mut guard = handle.lock().map_err(|_| ())?;
            *guard = Some(child);
        }
        let (mut stdin, stdout, stderr) = {
            let mut guard = handle.lock().map_err(|_| ())?;
            let child = guard.as_mut().ok_or(())?;
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        };
        if let Some(stdin) = stdin.as_mut() {
            let key = format!("{}\n", request.api_key);
            stdin.write_all(key.as_bytes()).map_err(|_| ())?;
        }
        drop(stdin);
        let stderr = stderr.ok_or(())?;
        let stdout = stdout.ok_or(())?;
        // Both pipes must be drained concurrently or a chatty child can block
        // on a full stderr pipe while the parent waits on stdout.
        let (facts, stderr_marker) = std::thread::scope(|scope| {
            let stderr_task = scope.spawn(|| read_stderr(stderr, request.log.as_ref()));
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut saw_converted = false;
            let mut marker = None;
            loop {
                line.clear();
                if reader.read_line(&mut line).map_err(|_| ())? == 0 {
                    break;
                }
                if line.len() > MAX_PROGRESS_LINE {
                    return Err(());
                }
                if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                    match value.get("event").and_then(Value::as_str) {
                        Some("progress") => {
                            if let Some(stage) = value.get("stage").and_then(Value::as_str) {
                                (request.progress)(stage.to_string());
                            }
                        }
                        Some("converted") => saw_converted = true,
                        Some("error") => {
                            if let Some(code) = value.get("reason").and_then(Value::as_str) {
                                marker = marker.or_else(|| reason_from_code(code));
                            }
                        }
                        _ => {}
                    }
                } else {
                    // Plain stdout text is diagnostic output, not protocol.
                    (request.log)(line.trim_end().to_string());
                }
            }
            let stderr_marker = stderr_task.join().map_err(|_| ())?;
            Ok(((saw_converted, marker), stderr_marker))
        })?;
        let (saw_converted, marker) = facts;
        let status = {
            let mut guard = handle.lock().map_err(|_| ())?;
            let child = guard.as_mut().ok_or(())?;
            child.wait().map_err(|_| ())?
        };
        *handle.lock().map_err(|_| ())? = None;
        Ok(ChildFacts {
            saw_converted,
            success: status.success(),
            // A signal death has no exit code; this is how an OOM kill or an
            // external kill is distinguished from a normal non-zero exit.
            signal_death: status.code().is_none(),
            marker: stderr_marker.or(marker),
        })
    });
    let outcome = match tokio::time::timeout(request.timeout, blocking).await {
        Ok(Ok(Ok(facts))) => match classify_child(
            facts.saw_converted,
            facts.success,
            facts.signal_death,
            false,
            facts.marker,
        ) {
            Ok(()) => ConvertOutcome::Converted {
                id: request.expected_id.clone(),
            },
            Err(error) => ConvertOutcome::Failed(error),
        },
        Ok(Ok(Err(()))) | Ok(Err(_)) => ConvertOutcome::Failed(JobError::ConversionFailed),
        Err(_) => {
            kill_handle(&handle);
            ConvertOutcome::Failed(JobError::ConversionTimeout)
        }
    };
    killer.abort();
    kill_handle(&handle);
    if cancelled.load(Ordering::SeqCst) {
        ConvertOutcome::Cancelled
    } else {
        outcome
    }
}

/// Drain stderr line by line, forwarding each raw line to the job's sink. Only
/// fixed marker codes are returned; all other child text stays in the sink,
/// which redacts it before storing.
fn read_stderr<R: std::io::Read, F: Fn(String) + Send + Sync + ?Sized>(
    stderr: R,
    log: &F,
) -> Option<JobError> {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let mut marker = None;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if line.len() > MAX_PROGRESS_LINE {
                    line.truncate(MAX_PROGRESS_LINE);
                }
                let text = line.trim_end().to_string();
                marker = marker.or_else(|| reason_from_marker(&text));
                if !text.starts_with(FAIL_MARKER) {
                    log(text);
                }
            }
            Err(_) => break,
        }
    }
    marker
}

fn kill_handle(handle: &std::sync::Mutex<Option<std::process::Child>>) {
    if let Ok(mut guard) = handle.lock() {
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "linux")]
fn limit_child_allocator_arenas(cmd: &mut std::process::Command) {
    // glibc can reserve a large virtual-memory arena per allocating thread.
    // The conversion child has an address-space limit, so keep those
    // reservations bounded without changing the parent or its memory limit.
    cmd.env("MALLOC_ARENA_MAX", "2");
}

#[cfg(target_os = "linux")]
fn apply_child_limits(bytes: u64) -> std::io::Result<()> {
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    extern "C" {
        fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        fn nice(inc: i32) -> i32;
    }
    const RLIMIT_AS: i32 = 9;
    let mut limit = Rlimit { cur: 0, max: 0 };
    // SAFETY: a zeroed rlimit and a pointer to a live local are valid for
    // getrlimit; the resource number is Linux's RLIMIT_AS.
    if unsafe { getrlimit(RLIMIT_AS, &mut limit) } == 0 {
        limit.cur = bytes.min(limit.max);
        // SAFETY: the pointer is live for the duration of the call.
        if unsafe { setrlimit(RLIMIT_AS, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // SAFETY: nice only changes the calling (child) process's priority.
    let _ = unsafe { nice(10) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_weighted_monotonic_and_clamped() {
        assert_eq!(progress_percent("Reading the map", 0), 5);
        assert_eq!(progress_percent("Rebuilding unions: 30/33", 5), 41);
        assert_eq!(progress_percent("Optimising and saving the map", 41), 90);
        assert_eq!(progress_percent("Making the script", 90), 100);
        // Unknown stages and out-of-range counts never reduce progress.
        assert_eq!(progress_percent("something else", 90), 90);
        assert_eq!(progress_percent("Getting unions from Roblox: 999/3", 0), 45);
        assert_eq!(progress_percent("Reading the map", 250), 100);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_allocator_arena_limit_is_set() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.env_clear();
        limit_child_allocator_arenas(&mut cmd);
        cmd.args(["-c", "printf %s \"$MALLOC_ARENA_MAX\""]);
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"2");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_address_space_limit_is_applied_before_exec() {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("ulimit -v");
        // SAFETY: pre_exec runs in the forked child before exec.
        unsafe {
            cmd.pre_exec(|| apply_child_limits(64 * 1024 * 1024));
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let kb: u64 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap();
        assert!(kb > 0 && kb <= 64 * 1024, "RLIMIT_AS was not applied: {kb} KB");
    }

    #[test]
    fn stage_counts_keep_a_bounded_detail() {
        assert_eq!(stage_counts("Getting unions from Roblox: 30/33"), ("30/33".into(), 30.0 / 33.0));
        assert_eq!(stage_counts("Getting unions from Roblox"), (String::new(), 0.0));
        assert_eq!(stage_counts("x: 2/0"), (String::new(), 0.0));
    }

    #[test]
    fn every_child_failure_maps_to_one_fixed_reason() {
        // Timeout outranks everything else; a signal death is a kill; a
        // structured marker is authoritative; otherwise a non-zero exit.
        assert_eq!(
            classify_child(true, true, false, true, Some(JobError::RobloxUploadFailed)),
            Err(JobError::ConversionTimeout)
        );
        assert_eq!(
            classify_child(true, true, true, false, Some(JobError::RobloxUploadFailed)),
            Err(JobError::ConverterKilled)
        );
        assert_eq!(
            classify_child(true, true, false, false, Some(JobError::PlaceUnreadable)),
            Err(JobError::PlaceUnreadable)
        );
        assert_eq!(
            classify_child(true, true, false, false, Some(JobError::RobloxUploadFailed)),
            Err(JobError::RobloxUploadFailed)
        );
        assert_eq!(
            classify_child(true, true, false, false, Some(JobError::ShuttingDown)),
            Err(JobError::ShuttingDown)
        );
        assert_eq!(
            classify_child(true, false, false, false, None),
            Err(JobError::ConverterExited)
        );
        assert_eq!(
            classify_child(false, true, false, false, None),
            Err(JobError::ConversionFailed)
        );
        assert_eq!(classify_child(true, true, false, false, None), Ok(()));
        // No free-form text can enter the reason vocabulary.
        assert_eq!(reason_from_marker("SCPRP_JOB_ERROR=exfiltrate /etc/passwd"), None);
        assert_eq!(reason_from_marker("some arbitrary child error"), None);
        // Every reason has its exact fixed API string.
        assert_eq!(JobError::ConversionTimeout.text(), "conversion timed out");
        assert_eq!(JobError::ConverterKilled.text(), "converter was killed");
        assert_eq!(JobError::ConverterExited.text(), "converter exited with an error");
        assert_eq!(JobError::PlaceUnreadable.text(), "the place file could not be read");
        assert_eq!(JobError::RobloxUploadFailed.text(), "Roblox asset upload failed");
        assert_eq!(JobError::ShuttingDown.text(), "node is shutting down");
        assert_eq!(JobError::ConversionFailed.text(), "conversion failed");
    }

    #[test]
    fn log_redaction_strips_keys_tokens_paths_and_signed_urls() {
        let secrets = vec![
            "fake-private-roblox-key-must-never-leak".to_string(),
            "/tmp/sensitive-work".to_string(),
        ];
        let raw = concat!(
            "key=fake-private-roblox-key-must-never-leak ",
            "Bearer eyJhbGciOiJIUzI1NiJ9.abcdefgh.secretsequence ",
            "GET https://roblox.example/upload?ticket=SIGNED&X-Amz-Signature=abc ",
            "read /home/<user>/private/map.rbxl from /tmp/sensitive-work ",
            "file C:\\Users\\<user>\\map.rbxl and ~/.ssh/id_rsa ",
            "ok",
        );
        let redacted = redact_line(raw, &secrets);
        for secret in [
            "fake-private-roblox-key-must-never-leak",
            "/tmp/sensitive-work",
            "eyJhbGciOiJIUzI1NiJ9.abcdefgh.secretsequence",
            "https://roblox.example/upload",
            "SIGNED",
            "/home/<user>/private/map.rbxl",
            "C:\\Users\\<user>\\map.rbxl",
            "~/.ssh/id_rsa",
        ] {
            assert!(!redacted.contains(secret), "secret leaked: {secret} | {redacted}");
        }
        assert!(redacted.contains("[redacted]"));
        assert!(redacted.contains("[token]"));
        assert!(redacted.contains("[url]"));
        assert!(redacted.contains("[path]"));
        assert!(redacted.contains("ok"));
        // A line longer than the cap is truncated, never stored verbatim.
        let long = redact_line(&"x".repeat(2000), &[]);
        assert!(long.chars().count() <= MAX_LOG_CHARS);
    }

    #[test]
    fn log_ring_buffer_is_bounded_and_cursors_are_monotonic() {
        let mut buffer = LogBuffer::default();
        for i in 0..MAX_JOB_LOGS + 50 {
            buffer.push(&format!("line {i}"), &[]);
        }
        assert_eq!(buffer.lines.len(), MAX_JOB_LOGS);
        assert_eq!(buffer.cursor() as usize, MAX_JOB_LOGS + 50);
        let first = buffer.lines.front().unwrap().seq;
        assert_eq!(first as usize, 51);
        let all = buffer.since(0);
        assert_eq!(all.len(), MAX_JOB_LOGS);
        assert_eq!(all.first().unwrap().text, "line 50");
        // A cursor skips everything up to and including that sequence.
        let newer = buffer.since(buffer.cursor() - 3);
        assert_eq!(newer.len(), 3);
        assert_eq!(newer.first().unwrap().seq, buffer.cursor() - 2);
    }
}

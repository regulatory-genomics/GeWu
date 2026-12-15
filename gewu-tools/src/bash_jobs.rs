//! Owned Bash executions. No PID or control handle is persisted.

use std::{
    collections::HashMap,
    error::Error,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use gewu_core::{
    agent::{BackgroundNotification, Steering},
    traits::Tool,
    types::{ToolContext, ToolResult},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};

use crate::process::{ProcessReceipt, ProcessScope};

const STREAM_BYTES: usize = 256 * 1024;
const RETAINED: usize = 32;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    #[default]
    Stdout,
    Stderr,
}

pub use gewu_core::types::{BashJobStatus as JobStatus, BashJobSummary as JobSummary};

#[derive(Debug, Serialize, Deserialize)]
pub struct JobPage {
    pub job_id: String,
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
    pub output: String,
    pub next_cursor: usize,
    pub more: bool,
    pub truncated: bool,
    pub dropped_bytes: usize,
    pub cleanup_pending: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Capture {
    pub bytes: Vec<u8>,
    pub dropped: usize,
    pub drain_timed_out: bool,
    finished: bool,
}

impl Capture {
    pub fn status(&self) -> &'static str {
        if self.drain_timed_out {
            "drain_timed_out"
        } else if self.dropped != 0 {
            "limit_reached"
        } else {
            "eof"
        }
    }
}

struct State {
    background: bool,
    deadline: Option<Instant>,
    implicit_deadline: bool,
    background_guard: Option<gewu_core::agent::BackgroundJob>,
    status: JobStatus,
    exit: Option<std::process::ExitStatus>,
    error: Option<String>,
    done: Option<Instant>,
    stdout: Capture,
    stderr: Capture,
    cleanup_pending: bool,
}

struct Job {
    receipt: Option<ProcessReceipt>,
    owner: String,
    started: Instant,
    state: Mutex<State>,
    cancel: watch::Sender<bool>,
    done: watch::Sender<bool>,
    capture_limit: usize,
    context: Mutex<Option<ToolContext>>,
    /// The invocation that started this job, kept after the context is released.
    invocation_id: Option<String>,
    detachable_invocation: Option<String>,
    inbox: Option<Steering>,
    backgrounded: watch::Sender<bool>,
    cleanup: tokio::sync::Mutex<Option<ProcessScope>>,
}

pub struct BashJobs {
    jobs: Arc<Mutex<HashMap<String, Arc<Job>>>>,
    spawning: Mutex<Vec<(String, bool, Arc<AtomicBool>)>>,
    spawned: tokio::sync::Notify,
    events: tokio::sync::broadcast::Sender<JobSummary>,
}

impl Default for BashJobs {
    fn default() -> Self {
        Self {
            jobs: Default::default(),
            spawning: Default::default(),
            spawned: Default::default(),
            events: tokio::sync::broadcast::channel(64).0,
        }
    }
}

pub(crate) struct Foreground {
    id: String,
    job: Arc<Job>,
}

#[derive(Debug)]
pub struct DetachResult {
    pub job_id: Option<String>,
    pub outcome: &'static str,
    pub status: JobStatus,
}

pub(crate) enum WaitResult {
    Completed(Execution),
    Backgrounded { job_id: String, status: JobStatus },
}

pub(crate) struct Execution {
    pub status: JobStatus,
    pub exit: Option<std::process::ExitStatus>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
    pub stdout: Capture,
    pub stderr: Capture,
}

impl Foreground {
    pub async fn wait(&self, ctx: &ToolContext) -> WaitResult {
        let mut done = self.job.done.subscribe();
        let mut backgrounded = self.job.backgrounded.subscribe();
        tokio::select! {
            _ = done.wait_for(|done| *done) => {},
            _ = backgrounded.wait_for(|backgrounded| *backgrounded) => {},
            _ = async {
                while !ctx.is_aborted() {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            } => self.cancel(),
        }
        if !self.job.state.lock().unwrap().background {
            let _ = done.wait_for(|done| *done).await;
        }
        let state = self.job.state.lock().unwrap();
        if state.background {
            return WaitResult::Backgrounded {
                job_id: self.id.clone(),
                status: state.status,
            };
        }
        WaitResult::Completed(Execution {
            status: state.status,
            exit: state.exit,
            error: state.error.clone(),
            elapsed_ms: self.job.started.elapsed().as_millis() as u64,
            stdout: state.stdout.clone(),
            stderr: state.stderr.clone(),
        })
    }

    fn cancel(&self) {
        let mut state = self.job.state.lock().unwrap();
        if !state.background && state.done.is_none() {
            if state.status == JobStatus::Running {
                state.status = JobStatus::Canceled;
            }
            self.job.cancel.send_replace(true);
        }
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl BashJobs {
    /// IDs of unfinished jobs owned by `owner`, sorted for stable diagnostics.
    pub fn active_owned(&self, owner: &str) -> Vec<String> {
        let jobs = self.jobs.lock().unwrap();
        let mut ids = jobs
            .iter()
            .filter(|(_, job)| job.owner == owner && job.state.lock().unwrap().done.is_none())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    pub fn start(
        &self,
        owner: &str,
        command: Command,
        timeout: Option<Duration>,
        inbox: Option<Steering>,
    ) -> anyhow::Result<String> {
        self.start_owned(owner, command, timeout, inbox, None)
    }

    pub fn start_with_context(
        &self,
        ctx: &ToolContext,
        command: Command,
        timeout: Option<Duration>,
    ) -> anyhow::Result<String> {
        self.start_owned(
            &ctx.session_id,
            command,
            timeout,
            ctx.inbox.clone(),
            Some(ctx.clone()),
        )
    }

    fn start_owned(
        &self,
        owner: &str,
        command: Command,
        timeout: Option<Duration>,
        inbox: Option<Steering>,
        context: Option<ToolContext>,
    ) -> anyhow::Result<String> {
        let canceled = Arc::new(AtomicBool::new(false));
        {
            let mut spawning = self.spawning.lock().unwrap();
            anyhow::ensure!(
                !context.as_ref().is_some_and(ToolContext::is_aborted),
                "background_cancelled: surrounding run was canceled before admission"
            );
            let jobs = self.jobs.lock().unwrap();
            Self::reserve_background(
                &jobs,
                owner,
                spawning
                    .iter()
                    .filter(|(id, background, _)| *background && id == owner)
                    .count(),
                spawning
                    .iter()
                    .filter(|(_, background, _)| *background)
                    .count(),
            )?;
            spawning.push((owner.into(), true, canceled.clone()));
        }
        let execution = Self::spawn(owner, command, true, timeout, false, context, inbox, None);
        self.finish_spawn(
            &canceled,
            execution.as_ref().ok().map(|(id, job, ..)| (id, job)),
        );
        let (id, job, scope, rx) = execution?;
        if let Some(ctx) = job.context.lock().unwrap().as_ref() {
            ctx.link_execution(gewu_core::types::ExecutionLink::BashJob(id.clone()));
        }
        tokio::spawn(run(
            scope,
            job,
            rx,
            id.clone(),
            Arc::downgrade(&self.jobs),
            self.events.clone(),
        ));
        Ok(id)
    }

    pub(crate) fn foreground(
        &self,
        ctx: &ToolContext,
        command: Command,
        timeout: Duration,
        implicit_deadline: bool,
        detachable: bool,
    ) -> anyhow::Result<Foreground> {
        let canceled = Arc::new(AtomicBool::new(false));
        {
            let mut spawning = self.spawning.lock().unwrap();
            anyhow::ensure!(
                !ctx.is_aborted(),
                "foreground_cancelled: surrounding run was canceled before admission"
            );
            spawning.push((ctx.session_id.clone(), false, canceled.clone()));
        }
        let execution = Self::spawn(
            &ctx.session_id,
            command,
            false,
            Some(timeout),
            implicit_deadline,
            Some(ctx.clone()),
            ctx.inbox.clone(),
            detachable.then(|| ctx.message_id.clone()),
        );
        self.finish_spawn(
            &canceled,
            execution.as_ref().ok().map(|(id, job, ..)| (id, job)),
        );
        let (id, job, scope, rx) = execution?;
        // Publish registration before the runner can publish its revocation.
        if detachable
            && !ctx.is_aborted()
            && job.state.lock().unwrap().status == JobStatus::Running
            && let Some(sink) = &ctx.progress
        {
            sink.send_event(gewu_core::types::AgentEvent::BashForeground {
                invocation_id: ctx.message_id.clone(),
            });
        }
        tokio::spawn(run(
            scope,
            job.clone(),
            rx,
            id.clone(),
            Arc::downgrade(&self.jobs),
            self.events.clone(),
        ));
        Ok(Foreground { id, job })
    }

    fn finish_spawn(&self, canceled: &Arc<AtomicBool>, entry: Option<(&String, &Arc<Job>)>) {
        let mut spawning = self.spawning.lock().unwrap();
        if let Some((id, job)) = entry {
            if canceled.load(Ordering::Acquire) {
                job.state.lock().unwrap().status = JobStatus::Canceled;
                job.cancel.send_replace(true);
            }
            self.jobs.lock().unwrap().insert(id.clone(), job.clone());
            let admitted = {
                let state = job.state.lock().unwrap();
                state.background && state.status == JobStatus::Running
            };
            if admitted {
                let _ = self.events.send(summary(id, job));
            }
        }
        spawning.retain(|(_, _, token)| !Arc::ptr_eq(token, canceled));
        drop(spawning);
        self.spawned.notify_waiters();
    }

    pub fn detach(&self, owner: &str, invocation_id: &str) -> anyhow::Result<DetachResult> {
        let spawning = self.spawning.lock().unwrap();
        let jobs = self.jobs.lock().unwrap();
        let (id, job) = jobs
            .iter()
            .find(|(_, job)| {
                job.owner == owner && job.detachable_invocation.as_deref() == Some(invocation_id)
            })
            .map(|(id, job)| (id.clone(), job.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!("bash_detach_not_found: no detachable Bash in this session")
            })?;
        {
            let state = job.state.lock().unwrap();
            if state.background {
                return Ok(DetachResult {
                    job_id: Some(id),
                    outcome: "already_background",
                    status: state.status,
                });
            }
            if state.status != JobStatus::Running {
                return Ok(DetachResult {
                    job_id: None,
                    outcome: "finished",
                    status: state.status,
                });
            }
        }
        Self::reserve_background(
            &jobs,
            owner,
            spawning
                .iter()
                .filter(|(id, background, _)| *background && id == owner)
                .count(),
            spawning
                .iter()
                .filter(|(_, background, _)| *background)
                .count(),
        )?;
        let mut state = job.state.lock().unwrap();
        if state.status != JobStatus::Running {
            return Ok(DetachResult {
                job_id: None,
                outcome: "finished",
                status: state.status,
            });
        }
        if state
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.status = JobStatus::TimedOut;
            job.cancel.send_replace(true);
            anyhow::bail!("deadline_elapsed: the Bash execution deadline has elapsed");
        }
        if job
            .context
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(ToolContext::is_aborted)
            || *job.cancel.borrow()
        {
            state.status = JobStatus::Canceled;
            job.cancel.send_replace(true);
            return Ok(DetachResult {
                job_id: None,
                outcome: "finished",
                status: JobStatus::Canceled,
            });
        }
        state.background = true;
        if state.implicit_deadline {
            state.deadline = None;
        }
        state.background_guard = job.inbox.as_ref().and_then(Steering::begin_background_job);
        if let Some(ctx) = job.context.lock().unwrap().as_ref() {
            ctx.link_execution(gewu_core::types::ExecutionLink::BashJob(id.clone()));
        }
        job.backgrounded.send_replace(true);
        let status = state.status;
        drop(state);
        let _ = self.events.send(summary(&id, &job));
        Ok(DetachResult {
            job_id: Some(id),
            outcome: "detached",
            status,
        })
    }

    fn reserve_background(
        jobs: &HashMap<String, Arc<Job>>,
        owner: &str,
        starting_owned: usize,
        starting_global: usize,
    ) -> anyhow::Result<()> {
        let mut running = 0;
        let mut owned = 0;
        for job in jobs.values() {
            let state = job.state.lock().unwrap();
            if !state.background && !state.cleanup_pending {
                continue;
            }
            if state.done.is_none() || state.cleanup_pending {
                running += 1;
                owned += usize::from(job.owner == owner);
            }
        }
        anyhow::ensure!(
            owned + starting_owned < 3 && running + starting_global < 32,
            "background_limit_reached: background job limit reached"
        );
        Ok(())
    }

    fn prune(jobs: &mut HashMap<String, Arc<Job>>) {
        let mut terminal: Vec<_> = jobs
            .iter()
            .filter_map(|(id, job)| {
                let state = job.state.lock().unwrap();
                state
                    .done
                    .filter(|_| state.background && !state.cleanup_pending)
                    .map(|ended| (ended, id.clone(), job.owner.clone()))
            })
            .collect();
        terminal.sort();
        let mut owners = HashMap::new();
        let mut retained = 0;
        for (_, id, owner) in terminal.into_iter().rev() {
            let count = owners.entry(owner).or_insert(0);
            if retained >= 64 || *count >= RETAINED {
                jobs.remove(&id);
            } else {
                *count += 1;
                retained += 1;
            }
        }
    }

    fn spawn(
        owner: &str,
        mut command: Command,
        background: bool,
        timeout: Option<Duration>,
        implicit_deadline: bool,
        context: Option<ToolContext>,
        inbox: Option<Steering>,
        detachable_invocation: Option<String>,
    ) -> anyhow::Result<(String, Arc<Job>, ProcessScope, watch::Receiver<bool>)> {
        let started = Instant::now();
        let deadline = timeout
            .map(|duration| {
                started.checked_add(duration).ok_or_else(|| {
                    anyhow::anyhow!("invalid_timeout: execution deadline is too large")
                })
            })
            .transpose()?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let scope = ProcessScope::spawn(command)?;
        // Missing late-retry proof must not disable ordinary execution.
        #[cfg(target_os = "linux")]
        let receipt = scope.receipt().ok();
        #[cfg(not(target_os = "linux"))]
        let receipt = None;
        let (cancel, rx) = watch::channel(false);
        let id = uuid::Uuid::new_v4().to_string();
        let job = Arc::new(Job {
            receipt,
            owner: owner.to_owned(),
            started,
            cancel,
            done: watch::channel(false).0,
            capture_limit: if background {
                STREAM_BYTES
            } else {
                1024 * 1024
            },
            invocation_id: context.as_ref().map(|ctx| ctx.message_id.clone()),
            context: Mutex::new(context),
            detachable_invocation,
            inbox: inbox.clone(),
            backgrounded: watch::channel(background).0,
            cleanup: tokio::sync::Mutex::new(None),
            state: Mutex::new(State {
                background,
                deadline,
                implicit_deadline,
                background_guard: if background {
                    inbox.as_ref().and_then(Steering::begin_background_job)
                } else {
                    None
                },
                status: JobStatus::Running,
                exit: None,
                error: None,
                done: None,
                stdout: Capture::default(),
                stderr: Capture::default(),
                cleanup_pending: false,
            }),
        });
        Ok((id, job, scope, rx))
    }

    fn owned(&self, owner: &str, id: &str) -> anyhow::Result<Arc<Job>> {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .filter(|j| j.owner == owner && j.state.lock().unwrap().background)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("job_not_found: no retained job in this session"))
    }

    pub fn output(
        &self,
        owner: &str,
        id: &str,
        stream: OutputStream,
        cursor: usize,
        limit: usize,
    ) -> anyhow::Result<JobPage> {
        let job = self.owned(owner, id)?;
        let state = job.state.lock().unwrap();
        let cap = match stream {
            OutputStream::Stdout => &state.stdout,
            OutputStream::Stderr => &state.stderr,
        };
        let text = gewu_core::redaction::redact_output_prefix(
            &cap.bytes,
            state.done.is_some()
                && cap.dropped == 0
                && !cap.drain_timed_out
                && state.error.is_none(),
        );
        anyhow::ensure!(
            cursor <= text.len() && text.is_char_boundary(cursor),
            "invalid output cursor"
        );
        let mut end = (cursor + limit.clamp(4, 65536)).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        #[cfg(unix)]
        let signal = state
            .exit
            .and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status));
        #[cfg(not(unix))]
        let signal = None;
        Ok(JobPage {
            job_id: id.into(),
            status: if state.done.is_some() {
                state.status
            } else {
                JobStatus::Running
            },
            exit_code: state.exit.and_then(|s| s.code()),
            signal,
            error: state.error.clone(),
            elapsed_ms: state
                .done
                .unwrap_or_else(Instant::now)
                .duration_since(job.started)
                .as_millis() as u64,
            output: text[cursor..end].to_owned(),
            next_cursor: end,
            more: end < text.len(),
            truncated: cap.dropped != 0,
            dropped_bytes: cap.dropped,
            cleanup_pending: state.cleanup_pending,
        })
    }

    pub async fn kill(&self, owner: &str, id: &str) -> anyhow::Result<JobPage> {
        let job = self.owned(owner, id)?;
        stop(&job).await;
        self.prune_settled();
        self.output(owner, id, OutputStream::Stdout, 0, 16384)
    }

    pub async fn cleanup(&self, owners: Option<&[String]>) -> anyhow::Result<()> {
        let spawns: Vec<_> = self
            .spawning
            .lock()
            .unwrap()
            .iter()
            .filter(|(owner, _, _)| owners.is_none_or(|ids| ids.contains(owner)))
            .map(|(_, _, token)| {
                token.store(true, Ordering::Release);
                token.clone()
            })
            .collect();
        for job in self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|job| owners.is_none_or(|ids| ids.contains(&job.owner)))
        {
            job.cancel.send_replace(true);
        }
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = self.spawned.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self
                    .spawning
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, active)| spawns.iter().any(|token| Arc::ptr_eq(active, token)))
                {
                    break;
                }
                notified.await;
            }
        })
        .await
        .is_ok();
        let pending: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|job| owners.is_none_or(|ids| ids.contains(&job.owner)))
            .cloned()
            .collect();
        for job in &pending {
            job.cancel.send_replace(true);
        }
        for job in pending {
            stop(&job).await;
        }
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|_, job| {
            owners.is_some_and(|ids| !ids.contains(&job.owner)) || {
                let state = job.state.lock().unwrap();
                state.cleanup_pending || state.done.is_none()
            }
        });
        anyhow::ensure!(
            settled
                && !jobs
                    .values()
                    .any(|job| owners.is_none_or(|ids| ids.contains(&job.owner))),
            "cleanup_pending: owned processes or admitted spawns have not been confirmed stopped"
        );
        Ok(())
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobSummary> {
        self.events.subscribe()
    }

    pub fn summaries(&self, owner: &str) -> Vec<JobSummary> {
        let jobs = self.jobs.lock().unwrap();
        let mut summaries: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| job.owner == owner && job.state.lock().unwrap().background)
            .map(|(id, job)| summary(id, job))
            .collect();
        summaries.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        summaries
    }

    fn prune_settled(&self) {
        Self::prune(&mut self.jobs.lock().unwrap());
    }
}

fn summary(id: &str, job: &Job) -> JobSummary {
    let state = job.state.lock().unwrap();
    #[cfg(unix)]
    let signal = state
        .exit
        .and_then(|exit| std::os::unix::process::ExitStatusExt::signal(&exit));
    #[cfg(not(unix))]
    let signal = None;
    JobSummary {
        session_id: job.owner.clone(),
        job_id: id.into(),
        invocation_id: job.invocation_id.clone(),
        status: if state.done.is_some() {
            state.status
        } else {
            JobStatus::Running
        },
        exit_code: state.exit.and_then(|exit| exit.code()),
        signal,
        elapsed_ms: state
            .done
            .unwrap_or_else(Instant::now)
            .duration_since(job.started)
            .as_millis() as u64,
        cleanup_pending: state.cleanup_pending,
    }
}

impl Drop for BashJobs {
    fn drop(&mut self) {
        for job in self.jobs.lock().unwrap().values() {
            job.cancel.send_replace(true);
        }
    }
}

async fn stop(job: &Job) {
    job.cancel.send_replace(true);
    let _ = job.done.subscribe().wait_for(|done| *done).await;
    let mut cleanup = job.cleanup.lock().await;
    if let Some(scope) = cleanup.as_mut() {
        let result = match job.receipt.as_ref() {
            Some(receipt) => scope.retry_stop(receipt, Duration::from_secs(2)).await,
            None => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "cannot verify ownership for cleanup retry",
            )),
        };
        match result {
            Ok(()) => {
                *cleanup = None;
                job.state.lock().unwrap().cleanup_pending = false;
            }
            Err(error) => {
                job.state.lock().unwrap().error = Some(format!("process cleanup: {error}"))
            }
        }
    }
}

async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    job: Arc<Job>,
    stderr: bool,
) -> std::io::Result<()> {
    let mut buf = [0; 8192];
    let result = loop {
        let n = match pipe.read(&mut buf).await {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(e),
        };
        let mut state = job.state.lock().unwrap();
        let cap = if stderr {
            &mut state.stderr
        } else {
            &mut state.stdout
        };
        let take = n.min(job.capture_limit - cap.bytes.len());
        cap.bytes.extend_from_slice(&buf[..take]);
        cap.dropped = cap.dropped.saturating_add(n - take);
    };
    let mut state = job.state.lock().unwrap();
    if stderr {
        state.stderr.finished = true;
    } else {
        state.stdout.finished = true;
    }
    result
}

async fn run(
    mut scope: ProcessScope,
    job: Arc<Job>,
    mut cancel: watch::Receiver<bool>,
    id: String,
    jobs: std::sync::Weak<Mutex<HashMap<String, Arc<Job>>>>,
    events: tokio::sync::broadcast::Sender<JobSummary>,
) {
    let stdout = scope.child_mut().stdout.take().expect("piped stdout");
    let stderr = scope.child_mut().stderr.take().expect("piped stderr");
    let mut readers = tokio::task::JoinSet::new();
    readers.spawn(capture(stdout, job.clone(), false));
    readers.spawn(capture(stderr, job.clone(), true));
    let mut error = None;
    let mut exit = None;
    let mut backgrounded = job.backgrounded.subscribe();
    let status = loop {
        let deadline = job.state.lock().unwrap().deadline;
        let status = tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => JobStatus::Canceled,
            _ = backgrounded.changed() => continue,
            _ = async { match deadline { Some(d) => tokio::time::sleep_until(d.into()).await, None => std::future::pending().await } } => JobStatus::TimedOut,
            result = scope.child_mut().wait() => match result {
                Ok(result) => { exit = Some(result); if result.success() { JobStatus::Succeeded } else { JobStatus::Failed } }
                Err(e) => { error = Some(e.to_string()); JobStatus::Failed }
            }
        };
        let mut state = job.state.lock().unwrap();
        if status == JobStatus::TimedOut && state.deadline != deadline {
            continue;
        }
        let status = if state.status != JobStatus::Running {
            state.status
        } else {
            status
        };
        state.status = status;
        break status;
    };
    if matches!(status, JobStatus::Canceled | JobStatus::TimedOut) {
        if let Err(e) = scope.stop(Duration::from_secs(2)).await {
            error = Some(format!("process cleanup: {e}"));
        }
    }
    let drained = tokio::time::timeout(Duration::from_secs(1), async {
        let mut stopped = matches!(status, JobStatus::Canceled | JobStatus::TimedOut);
        loop {
            let result = tokio::select! {
                result = readers.join_next() => match result { Some(result) => result, None => break },
                _ = async { let _ = cancel.wait_for(|stop| *stop).await; }, if !stopped => {
                    stopped = true;
                    if let Err(e) = scope.stop(Duration::from_secs(2)).await {
                        error = Some(format!("process cleanup: {e}"));
                    }
                    continue;
                }
            };
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => error = Some(e.to_string()),
                Err(e) => error = Some(e.to_string()),
            }
        }
    })
    .await;
    if drained.is_err() {
        readers.shutdown().await;
        let mut state = job.state.lock().unwrap();
        state.stdout.drain_timed_out = !state.stdout.finished;
        state.stderr.drain_timed_out = !state.stderr.finished;
    }
    if let Some(cleanup_error) = cleanup_scope(&job, scope, Duration::from_secs(2)).await {
        error = Some(cleanup_error);
    }
    let status = if job.state.lock().unwrap().cleanup_pending
        || (error.is_some() && status == JobStatus::Succeeded)
    {
        JobStatus::Failed
    } else {
        status
    };
    if drained.is_err() {
        error.get_or_insert_with(|| "output drain timed out".into());
    }
    let context = job.context.lock().unwrap().take();
    // A canceled surrounding run must not restart the turn it belonged to.
    let aborted = context.as_ref().is_some_and(ToolContext::is_aborted);
    if let Some(invocation) = context
        .as_ref()
        .and_then(|ctx| ctx.resource_invocation.as_ref())
    {
        let outcome = serde_json::to_value(status).unwrap();
        if let Err(failure) = invocation.settle(outcome.as_str().unwrap()).await {
            error = Some(format!(
                "RESOURCE_RECEIPT_UNKNOWN: execution ended, evidence write failed; do not replay: {failure}"
            ));
        }
    }
    let background = {
        let table = jobs.upgrade();
        let mut retained = table.as_ref().map(|table| table.lock().unwrap());
        let background = {
            let mut state = job.state.lock().unwrap();
            state.status = status;
            state.exit = exit;
            state.error = error;
            state.done = Some(Instant::now());
            state.background
        };
        if let Some(jobs) = retained.as_mut() {
            if !background && !job.state.lock().unwrap().cleanup_pending {
                jobs.remove(&id);
            }
            BashJobs::prune(jobs);
        }
        background
    };
    if !background
        && let Some(ctx) = &context
        && let Some(sink) = &ctx.progress
    {
        sink.send_event(gewu_core::types::AgentEvent::BashForegroundEnded {
            invocation_id: ctx.message_id.clone(),
        });
    }
    if background && let Some(inbox) = &job.inbox {
        let notification = BackgroundNotification {
            source: "bash".into(),
            id: id.clone(),
            status: format!("{status:?}"),
            output: format!("Read the output with bash_output(job_id={id})."),
        };
        // Failed cancellation cleanup can display Failed; it must not resume work.
        if aborted || *cancel.borrow() {
            inbox.notify_passive(notification);
        } else {
            inbox.notify(notification);
        }
    }
    job.state.lock().unwrap().background_guard.take();
    if background {
        let _ = events.send(summary(&id, &job));
    }
    job.done.send_replace(true);
}

async fn cleanup_scope(job: &Job, mut scope: ProcessScope, timeout: Duration) -> Option<String> {
    match scope.stop(timeout).await {
        Ok(()) => None,
        Err(error) => {
            scope.quarantine();
            *job.cleanup.lock().await = Some(scope);
            job.state.lock().unwrap().cleanup_pending = true;
            Some(format!("process cleanup: {error}"))
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct OutputArgs {
    pub job_id: String,
    #[serde(default)]
    pub stream: OutputStream,
    #[serde(default)]
    pub cursor: usize,
    pub limit: Option<usize>,
}
#[derive(Deserialize, schemars::JsonSchema)]
struct KillArgs {
    job_id: String,
}

pub struct BashJobTool(pub Option<Arc<BashJobs>>, pub bool);

#[async_trait]
impl Tool for BashJobTool {
    fn name(&self) -> &str {
        if self.1 { "bash_kill" } else { "bash_output" }
    }
    fn description(&self) -> &str {
        if self.1 {
            "Stop a background Bash job belonging to this session. Already finished jobs are left unchanged."
        } else {
            "Read status and one page of Bash output (stdout or stderr). Continue with next_cursor. Does not consume logs or wait for completion."
        }
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        if self.1 {
            schemars::schema_for!(KillArgs)
        } else {
            schemars::schema_for!(OutputArgs)
        }
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let jobs = self
            .0
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("background Bash is unavailable in this host"))?;
        let page = if self.1 {
            let args: KillArgs = serde_json::from_value(args)?;
            jobs.kill(&ctx.session_id, &args.job_id).await?
        } else {
            let args: OutputArgs = serde_json::from_value(args)?;
            jobs.output(
                &ctx.session_id,
                &args.job_id,
                args.stream,
                args.cursor,
                args.limit.unwrap_or(16384),
            )?
        };
        Ok(ToolResult::new(self.name(), serde_json::to_string(&page)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn structured_output_is_redacted_before_paging_and_tool_wrapping() {
        let manager = Arc::new(BashJobs::default());
        let id = manager
            .start(
                "s",
                command(
                    r#"printf '{"password":"unregistered-output-canary","keep":7}'; printf '{"access_token":"unregistered-stderr-canary"}' >&2"#,
                ),
                None,
                None,
            )
            .unwrap();
        let job = manager.owned("s", &id).unwrap();
        job.done.subscribe().wait_for(|done| *done).await.unwrap();
        let mut output = String::new();
        let mut cursor = 0;
        loop {
            let page = manager
                .output("s", &id, OutputStream::Stdout, cursor, 4)
                .unwrap();
            output.push_str(&page.output);
            cursor = page.next_cursor;
            if !page.more {
                break;
            }
        }
        assert_eq!(output, r#"{"keep":7,"password":"[redacted]"}"#);
        let tool = BashJobTool(Some(manager.clone()), false);
        let result = tool
            .execute(
                serde_json::json!({"job_id":id,"stream":"stderr"}),
                &ToolContext::new("s", "read"),
            )
            .await
            .unwrap();
        let page: JobPage = serde_json::from_str(&result.output).unwrap();
        assert_eq!(page.output, r#"{"access_token":"[redacted]"}"#);
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_structured_output_is_withheld_without_moving_public_cursors() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let prefix = r#"prefix {"password":"unregistered-live-canary"#;
        let id = manager
            .start(
                "s",
                command(&format!(
                    r#"printf '%s' '{prefix}'; while [ ! -f '{}' ]; do sleep .01; done; printf '%s' '","x":7}}
tail'"#,
                    gate.display()
                )),
                None,
                None,
            )
            .unwrap();
        let job = manager.owned("s", &id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while job.state.lock().unwrap().stdout.bytes.len() != prefix.len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let first = manager
            .output("s", &id, OutputStream::Stdout, 0, 1024)
            .unwrap();
        std::fs::write(gate, "go").unwrap();
        job.done.subscribe().wait_for(|done| *done).await.unwrap();
        assert_eq!(first.output, "prefix ");
        let rest = manager
            .output("s", &id, OutputStream::Stdout, first.next_cursor, 1024)
            .unwrap();
        assert_eq!(rest.output, "{\"password\":\"[redacted]\",\"x\":7}\ntail");
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn admission_keeps_terminal_evidence_until_another_job_settles() {
        let manager = BashJobs::default();
        let mut retained = Vec::new();
        for _ in 0..RETAINED {
            let id = manager.start("s", command("true"), None, None).unwrap();
            manager
                .owned("s", &id)
                .unwrap()
                .done
                .subscribe()
                .wait_for(|done| *done)
                .await
                .unwrap();
            retained.push(id);
        }
        manager.start("s", command("sleep 60"), None, None).unwrap();
        let available = retained.iter().all(|id| manager.owned("s", id).is_ok());
        manager.cleanup(None).await.unwrap();
        assert!(
            available,
            "admission evicted terminal evidence before settlement"
        );
    }

    #[tokio::test]
    async fn overflow_deadline_is_rejected_before_spawn() {
        let manager = BashJobs::default();
        assert!(
            manager
                .start("s", command("sleep 60"), Some(Duration::MAX), None)
                .is_err()
        );
        assert!(manager.jobs.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cleanup_retry_keeps_capacity_when_original_identity_cannot_be_verified() {
        let manager = BashJobs::default();
        let (id, mut job, scope, _) = BashJobs::spawn(
            "s",
            command("sleep 60"),
            true,
            None,
            false,
            None,
            None,
            None,
        )
        .unwrap();
        let original = job.receipt.clone();
        Arc::get_mut(&mut job)
            .unwrap()
            .receipt
            .as_mut()
            .unwrap()
            .start = 0;
        assert!(cleanup_scope(&job, scope, Duration::ZERO).await.is_some());
        {
            let mut state = job.state.lock().unwrap();
            state.done = Some(Instant::now());
            state.status = JobStatus::Failed;
        }
        job.done.send_replace(true);
        manager.jobs.lock().unwrap().insert(id.clone(), job);
        assert!(manager.kill("s", &id).await.unwrap().cleanup_pending);
        let mut job = manager.jobs.lock().unwrap().remove(&id).unwrap();
        Arc::get_mut(&mut job).unwrap().receipt = original;
        manager.jobs.lock().unwrap().insert(id, job);
        manager.cleanup(None).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_cleanup_keeps_the_owned_scope_and_capacity_until_a_retry_confirms_exit() {
        let manager = BashJobs::default();
        let (id, job, scope, _) = BashJobs::spawn(
            "owner",
            command("sleep 60"),
            true,
            None,
            false,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(cleanup_scope(&job, scope, Duration::ZERO).await.is_some());
        {
            let mut state = job.state.lock().unwrap();
            state.done = Some(Instant::now());
            state.status = JobStatus::Failed;
        }
        job.done.send_replace(true);
        manager.jobs.lock().unwrap().insert(id.clone(), job);
        for _ in 0..2 {
            manager
                .start("owner", command("sleep 60"), None, None)
                .unwrap();
        }
        assert!(
            manager
                .start("owner", command("sleep 60"), None, None)
                .is_err()
        );
        assert!(
            manager
                .output("owner", &id, OutputStream::Stdout, 0, 10)
                .unwrap()
                .cleanup_pending
        );
        let page = manager.kill("owner", &id).await.unwrap();
        assert_eq!(page.status, JobStatus::Failed);
        assert!(!page.cleanup_pending);
        manager
            .start("owner", command("sleep 60"), None, None)
            .unwrap();
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn terminal_retention_is_enforced_when_jobs_settle_without_another_start() {
        let manager = BashJobs::default();
        for _ in 0..36 {
            let id = manager
                .start("s", command("printf done"), None, None)
                .unwrap();
            let job = manager.owned("s", &id).unwrap();
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        let mut last = Vec::new();
        for _ in 0..3 {
            let id = manager.start("s", command("sleep .1"), None, None).unwrap();
            last.push(manager.owned("s", &id).unwrap());
        }
        for job in last {
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        let retained = manager.jobs.lock().unwrap().len();
        assert_eq!(retained, 32);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn terminal_retention_never_exceeds_the_bound_during_concurrent_settlement() {
        let manager = Arc::new(BashJobs::default());
        for _ in 0..RETAINED {
            let id = manager.start("s", command("true"), None, None).unwrap();
            let job = manager.owned("s", &id).unwrap();
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let mut pending = Vec::new();
        for _ in 0..3 {
            let id = manager
                .start(
                    "s",
                    command(&format!(
                        "while [ ! -f '{}' ]; do sleep .01; done",
                        gate.display()
                    )),
                    None,
                    None,
                )
                .unwrap();
            pending.push(manager.owned("s", &id).unwrap());
        }
        let observed = manager.clone();
        let maximum = tokio::task::spawn_blocking(move || {
            let jobs = observed.jobs.lock().unwrap();
            std::fs::write(gate, "go").unwrap();
            let until = Instant::now() + Duration::from_secs(2);
            let mut maximum = 0;
            while Instant::now() < until {
                let terminal = jobs
                    .values()
                    .filter(|job| {
                        let state = job.state.lock().unwrap();
                        state.done.is_some() && !state.cleanup_pending
                    })
                    .count();
                maximum = maximum.max(terminal);
                if maximum > RETAINED {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            maximum
        })
        .await
        .unwrap();
        for job in pending {
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        manager.cleanup(None).await.unwrap();
        assert!(
            maximum <= RETAINED,
            "observed {maximum} public terminal records before retention settled"
        );
    }

    #[tokio::test]
    async fn global_terminal_retention_is_bounded_without_evicting_live_work() {
        let manager = BashJobs::default();
        let live = manager
            .start("held", command("sleep 60"), None, None)
            .unwrap();
        for index in 0..64 {
            let owner = if index % 2 == 0 { "a" } else { "b" };
            let id = manager.start(owner, command("true"), None, None).unwrap();
            let job = manager.owned(owner, &id).unwrap();
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let mut pending = Vec::new();
        for _ in 0..3 {
            let id = manager
                .start(
                    "c",
                    command(&format!(
                        "while [ ! -f '{}' ]; do sleep .01; done",
                        gate.display()
                    )),
                    None,
                    None,
                )
                .unwrap();
            pending.push(manager.owned("c", &id).unwrap());
        }
        std::fs::write(gate, "go").unwrap();
        for job in pending {
            job.done.subscribe().wait_for(|done| *done).await.unwrap();
        }
        let retained = ["a", "b", "c"]
            .into_iter()
            .map(|owner| manager.summaries(owner).len())
            .sum::<usize>();
        assert_eq!(retained, 64);
        assert_eq!(
            manager
                .output("held", &live, OutputStream::Stdout, 0, 10)
                .unwrap()
                .status,
            JobStatus::Running
        );
        manager.cleanup(None).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_spawn_does_not_block_controls_for_an_existing_job() {
        use std::{
            io::Read,
            os::{fd::AsRawFd, unix::net::UnixStream},
        };
        let manager = Arc::new(BashJobs::default());
        let live = manager
            .start("ready", command("sleep 60"), None, None)
            .unwrap();
        let (mut ready, signal) = UnixStream::pair().unwrap();
        ready
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut delayed = command("true");
        unsafe {
            delayed.pre_exec(move || {
                libc::write(signal.as_raw_fd(), b"x".as_ptr().cast(), 1);
                libc::usleep(500_000);
                Ok(())
            });
        }
        let spawning = manager.clone();
        let worker =
            tokio::task::spawn_blocking(move || spawning.start("slow", delayed, None, None));
        tokio::task::spawn_blocking(move || ready.read_exact(&mut [0u8]))
            .await
            .unwrap()
            .unwrap();
        let began = Instant::now();
        let page = manager
            .output("ready", &live, OutputStream::Stdout, 0, 10)
            .unwrap();
        let elapsed = began.elapsed();
        manager.cleanup(Some(&["slow".into()])).await.unwrap();
        worker.await.unwrap().unwrap();
        assert!(manager.summaries("slow").is_empty());
        manager.cleanup(None).await.unwrap();
        assert_eq!(page.status, JobStatus::Running);
        assert!(
            elapsed < Duration::from_millis(200),
            "control waited {elapsed:?} on spawn I/O"
        );
    }

    #[tokio::test]
    async fn background_admission_refuses_an_aborted_context_before_spawning() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let forbidden = directory.path().join("forbidden");
        let ctx = ToolContext::new("s", "call");
        ctx.abort();
        let rejected = manager
            .start_with_context(
                &ctx,
                command(&format!("touch '{}'", forbidden.display())),
                None,
            )
            .is_err();
        manager.cleanup(None).await.unwrap();
        assert!(rejected);
        assert!(!forbidden.exists());
    }

    fn command(script: &str) -> Command {
        let mut command = Command::new("bash");
        command.args(["-c", script]);
        command
    }

    #[tokio::test]
    async fn natural_background_completion_requests_continuation_after_settlement() {
        use gewu_core::agent::{IdleAction, InboxMessage};
        for promoted in [false, true] {
            for expected in [JobStatus::Succeeded, JobStatus::Failed, JobStatus::TimedOut] {
                for paused in [false, true] {
                    let manager = BashJobs::default();
                    let inbox = Steering::new();
                    let other = Steering::new();
                    let directory = tempfile::tempdir().unwrap();
                    let gate = directory.path().join("release");
                    let mut ctx = ToolContext::new("owner", "call");
                    ctx.inbox = Some(inbox.clone());
                    let child = command(&format!(
                        "printf ready; while [ ! -f '{}' ]; do sleep .01; done; exit {}",
                        gate.display(),
                        if expected == JobStatus::Failed { 7 } else { 0 }
                    ));
                    let (id, foreground) = if promoted {
                        let foreground = manager
                            .foreground(&ctx, child, Duration::from_secs(60), true, true)
                            .unwrap();
                        (
                            manager.detach("owner", "call").unwrap().job_id.unwrap(),
                            Some(foreground),
                        )
                    } else {
                        (manager.start_with_context(&ctx, child, None).unwrap(), None)
                    };
                    let job = manager.owned("owner", &id).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while job.state.lock().unwrap().stdout.bytes != b"ready" {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(inbox.idle_action(), IdleAction::Wait);
                    if paused {
                        inbox.pause();
                    }
                    if expected == JobStatus::TimedOut {
                        job.state.lock().unwrap().deadline = Some(Instant::now());
                        job.backgrounded.send_replace(true);
                    } else {
                        std::fs::write(&gate, "go").unwrap();
                    }
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        job.done.subscribe().wait_for(|done| *done),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    let page = manager
                        .output("owner", &id, OutputStream::Stdout, 0, 1024)
                        .unwrap();
                    assert_eq!(page.status, expected);
                    assert_eq!(page.output, "ready");
                    assert!(!page.cleanup_pending);
                    assert_eq!(inbox.should_resume(), !paused);
                    assert_eq!(
                        inbox.idle_action(),
                        IdleAction::Resume,
                        "completion must be queued before releasing the last background guard"
                    );
                    let notices = inbox.drain_messages();
                    assert!(matches!(&notices[..], [InboxMessage::Background(n)]
                        if n.id == id && n.source == "bash" && n.output.contains("bash_output")));
                    assert!(!inbox.is_pending());
                    assert!(!other.is_pending());
                    assert_eq!(inbox.idle_action(), IdleAction::Finish);
                    drop(foreground);
                    manager.cleanup(None).await.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn cancellation_cleanup_failure_does_not_request_continuation() {
        let manager = BashJobs::default();
        let inbox = Steering::new();
        let id = manager
            .start("owner", command("sleep 60"), None, Some(inbox.clone()))
            .unwrap();
        let job = manager.owned("owner", &id).unwrap();
        // Fault at the cleanup outcome: cancellation may be displayed as Failed.
        job.state.lock().unwrap().cleanup_pending = true;
        job.cancel.send_replace(true);
        job.done.subscribe().wait_for(|done| *done).await.unwrap();
        assert_eq!(
            manager
                .output("owner", &id, OutputStream::Stdout, 0, 4)
                .unwrap()
                .status,
            JobStatus::Failed
        );
        assert!(!inbox.should_resume());
        assert_eq!(inbox.drain_messages().len(), 1);
        job.state.lock().unwrap().cleanup_pending = false;
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn global_capacity_does_not_reject_foreground_work() {
        let manager = BashJobs::default();
        for index in 0..32 {
            manager
                .start(&format!("session-{index}"), command("sleep 60"), None, None)
                .unwrap();
        }
        let ctx = ToolContext::new("owner", "call");
        let foreground = manager
            .foreground(
                &ctx,
                command("sleep 60"),
                Duration::from_secs(10),
                true,
                true,
            )
            .unwrap();
        assert!(
            manager
                .detach("owner", "call")
                .unwrap_err()
                .to_string()
                .starts_with("background_limit_reached")
        );
        assert!(!foreground.job.state.lock().unwrap().background);
        drop(foreground);
        manager.cleanup(None).await.unwrap();
        assert!(manager.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn spawn_failure_never_registers_an_invocation() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new("owner", "call");
        assert!(
            manager
                .foreground(
                    &ctx,
                    Command::new(directory.path().join("missing")),
                    Duration::from_secs(1),
                    true,
                    true
                )
                .is_err()
        );
        assert!(manager.jobs.lock().unwrap().is_empty());
        assert!(manager.detach("owner", "call").is_err());
    }

    async fn wait_for_drain(job: &Job) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let state = job.state.lock().unwrap();
                if state.status != JobStatus::Running && state.stdout.bytes == b"ready" {
                    assert!(state.done.is_none());
                    assert!(!state.stdout.finished);
                    return;
                }
            }
            assert!(Instant::now() < until, "child did not reach the drain gate");
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn committed_exit_cannot_be_promoted_while_pipes_are_draining() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let ctx = ToolContext::new("owner", "call");
        let foreground = manager
            .foreground(
                &ctx,
                command(&format!(
                    "(printf ready; while [ ! -f '{}' ]; do sleep .01; done) &",
                    gate.display()
                )),
                Duration::from_secs(10),
                true,
                true,
            )
            .unwrap();
        wait_for_drain(&foreground.job).await;
        let response = manager.detach("owner", "call").unwrap();
        assert_eq!(response.outcome, "finished");
        assert_eq!(response.status, JobStatus::Succeeded);
        assert!(response.job_id.is_none());
        std::fs::write(gate, "go").unwrap();
        tokio::time::resume();
        assert!(matches!(
            foreground.wait(&ctx).await,
            WaitResult::Completed(_)
        ));
        manager.cleanup(None).await.unwrap();
        assert!(manager.detach("owner", "call").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn public_terminal_status_waits_for_output_drain() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let id = manager
            .start(
                "owner",
                command(&format!(
                    "(printf ready; while [ ! -f '{}' ]; do sleep .01; done; printf tail) &",
                    gate.display()
                )),
                None,
                None,
            )
            .unwrap();
        let job = manager.owned("owner", &id).unwrap();
        wait_for_drain(&job).await;
        assert!(job.state.lock().unwrap().done.is_none());
        assert_eq!(
            manager
                .output("owner", &id, OutputStream::Stdout, 0, 1024)
                .unwrap()
                .status,
            JobStatus::Running
        );
        std::fs::write(gate, "go").unwrap();
        tokio::time::resume();
        let _ = job.done.subscribe().wait_for(|done| *done).await;
        let page = manager
            .output("owner", &id, OutputStream::Stdout, 0, 1024)
            .unwrap();
        assert_eq!(page.status, JobStatus::Succeeded);
        assert_eq!(page.output, "readytail");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_foreground_during_drain_still_stops_owned_children() {
        let manager = BashJobs::default();
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("release");
        let ctx = ToolContext::new("owner", "call");
        let foreground = manager
            .foreground(
                &ctx,
                command(&format!(
                    "(printf ready; while [ ! -f '{}' ]; do sleep .01; done) &",
                    gate.display()
                )),
                Duration::from_secs(10),
                true,
                true,
            )
            .unwrap();
        wait_for_drain(&foreground.job).await;
        let job = foreground.job.clone();
        drop(foreground);
        tokio::time::resume();
        tokio::time::timeout(
            Duration::from_secs(5),
            job.done.subscribe().wait_for(|done| *done),
        )
        .await
        .unwrap()
        .unwrap();
        manager.cleanup(None).await.unwrap();
        let state = job.state.lock().unwrap();
        assert!(state.stdout.finished, "owned child kept its pipe open");
        assert!(
            !state.stdout.drain_timed_out,
            "drop did not interrupt drain"
        );
    }

    #[tokio::test]
    async fn background_drain_timeout_is_reported_without_capture_overflow() {
        let manager = BashJobs::default();
        let id = manager
            .start("owner", command("printf retained; sleep 60 &"), None, None)
            .unwrap();
        let job = manager.owned("owner", &id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let _ = job.done.subscribe().wait_for(|done| *done).await;
        })
        .await
        .unwrap();
        let page = manager
            .output("owner", &id, OutputStream::Stdout, 0, 1024)
            .unwrap();
        assert_eq!(page.status, JobStatus::Succeeded);
        assert_eq!(page.output, "retained");
        assert!(!page.truncated);
        assert!(
            page.error
                .as_deref()
                .is_some_and(|error| error.contains("output drain timed out"))
        );
    }

    #[tokio::test]
    async fn promotion_removes_only_the_implicit_deadline() {
        for implicit in [true, false] {
            let manager = BashJobs::default();
            let ctx = ToolContext::new("owner", "call");
            let foreground = manager
                .foreground(
                    &ctx,
                    command("sleep 60"),
                    // Loaded spawn/identity I/O must leave time to request promotion.
                    Duration::from_secs(2),
                    implicit,
                    true,
                )
                .unwrap();
            let deadline = foreground.job.state.lock().unwrap().deadline;
            let id = manager.detach("owner", "call").unwrap().job_id.unwrap();
            assert_eq!(
                foreground.job.state.lock().unwrap().deadline,
                if implicit { None } else { deadline }
            );
            drop(foreground);
            tokio::time::sleep_until(deadline.unwrap().into()).await;
            if !implicit {
                let job = manager.owned("owner", &id).unwrap();
                tokio::time::timeout(
                    Duration::from_secs(5),
                    job.done.subscribe().wait_for(|done| *done),
                )
                .await
                .unwrap()
                .unwrap();
            }
            let page = manager
                .output("owner", &id, OutputStream::Stdout, 0, 1024)
                .unwrap();
            assert_eq!(
                page.status,
                if implicit {
                    JobStatus::Running
                } else {
                    JobStatus::TimedOut
                }
            );
            manager.cleanup(None).await.unwrap();
        }
    }

    #[tokio::test]
    async fn capacity_rejection_keeps_foreground_and_cancellation_cannot_be_undone() {
        let manager = BashJobs::default();
        for _ in 0..3 {
            manager
                .start("owner", command("sleep 60"), None, None)
                .unwrap();
        }
        let ctx = ToolContext::new("owner", "call");
        let foreground = manager
            .foreground(
                &ctx,
                command("sleep 60"),
                Duration::from_secs(10),
                true,
                true,
            )
            .unwrap();
        assert!(
            manager
                .detach("owner", "call")
                .unwrap_err()
                .to_string()
                .starts_with("background_limit_reached")
        );
        assert!(!foreground.job.state.lock().unwrap().background);
        assert!(!*foreground.job.cancel.borrow());
        manager.cleanup(Some(&["owner".into()])).await.unwrap();
        assert!(manager.detach("owner", "call").is_err());

        let foreground = manager
            .foreground(
                &ctx,
                command("sleep 60"),
                Duration::from_secs(10),
                true,
                true,
            )
            .unwrap();
        ctx.abort();
        let response = manager.detach("owner", "call").unwrap();
        assert_eq!(response.outcome, "finished");
        assert_eq!(response.status, JobStatus::Canceled);
        assert!(response.job_id.is_none());
        drop(foreground);
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn expired_and_non_detachable_calls_cannot_be_promoted() {
        let manager = BashJobs::default();
        let ctx = ToolContext::new("owner", "call");
        let foreground = manager
            .foreground(&ctx, command("sleep 60"), Duration::ZERO, false, true)
            .unwrap();
        assert!(
            manager
                .detach("owner", "call")
                .unwrap_err()
                .to_string()
                .starts_with("deadline_elapsed")
        );
        assert!(matches!(
            foreground.wait(&ctx).await,
            WaitResult::Completed(Execution {
                status: JobStatus::TimedOut,
                ..
            })
        ));
        let foreground = manager
            .foreground(
                &ctx,
                command("sleep 60"),
                Duration::from_secs(10),
                true,
                false,
            )
            .unwrap();
        assert!(
            manager
                .detach("owner", "call")
                .unwrap_err()
                .to_string()
                .starts_with("bash_detach_not_found")
        );
        drop(foreground);
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn promotion_keeps_the_foreground_capture_budget_and_safe_cursors() {
        let manager = BashJobs::default();
        let ctx = ToolContext::new("owner", "call");
        gewu_core::redaction::register_secret("q7-detach-capture-secret");
        let foreground = manager.foreground(&ctx,
            command("head -c 307200 /dev/zero | tr '\\0' x; printf '\\342'; sleep .05; printf '\\202\\254 q7-detach-capture-'; sleep .05; printf 'secret end\\n'; sleep 60"),
            Duration::from_secs(10), true, true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if foreground
                    .job
                    .state
                    .lock()
                    .unwrap()
                    .stdout
                    .bytes
                    .ends_with(b"end\n")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let id = manager.detach("owner", "call").unwrap().job_id.unwrap();
        drop(foreground);
        let mut output = String::new();
        let mut cursor = 0;
        loop {
            let page = manager
                .output("owner", &id, OutputStream::Stdout, cursor, 65536)
                .unwrap();
            assert!(!page.truncated);
            output.push_str(&page.output);
            cursor = page.next_cursor;
            if !page.more {
                break;
            }
        }
        assert_eq!(output, format!("{}€ [redacted] end\n", "x".repeat(307200)));
        assert!(
            manager
                .output("owner", &id, OutputStream::Stdout, 307201, 8)
                .is_err()
        );
        assert_eq!(
            manager.kill("owner", &id).await.unwrap().status,
            JobStatus::Canceled
        );
        manager.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn read_live_redacted_output_and_cancel_only_in_owner_session() {
        let manager = BashJobs::default();
        let inbox = Steering::new();
        gewu_core::redaction::register_secret("split-bash-test-secret");
        let mut command = Command::new("bash");
        command.args([
            "-c",
            "printf 'begin split-bash-'; sleep .1; printf 'test-secret end'; sleep 10",
        ]);
        let id = manager
            .start("a", command, None, Some(inbox.clone()))
            .unwrap();
        assert!(manager.kill("b", &id).await.is_err());
        let page = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let page = manager
                    .output("a", &id, OutputStream::Stdout, 0, 1024)
                    .unwrap();
                assert!(!page.output.contains("split-bash"));
                if page.output.ends_with(" end") {
                    break page;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(page.status, JobStatus::Running);
        assert_eq!(page.output, "begin [redacted] end");
        assert_eq!(
            manager.kill("a", &id).await.unwrap().status,
            JobStatus::Canceled
        );
        assert_eq!(
            manager.kill("a", &id).await.unwrap().status,
            JobStatus::Canceled
        );
        assert!(!inbox.should_resume());
        assert_eq!(inbox.drain_messages().len(), 1);
    }

    #[tokio::test]
    async fn timeout_and_group_cleanup_leave_no_running_job() {
        let manager = BashJobs::default();
        let mut command = Command::new("bash");
        command.args(["-c", "sleep 60 & printf ready; wait"]);
        let id = manager
            .start("owner", command, Some(Duration::from_millis(150)), None)
            .unwrap();
        let job = manager.owned("owner", &id).unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            job.done.subscribe().wait_for(|done| *done),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            manager
                .output("owner", &id, OutputStream::Stdout, 0, 1024)
                .unwrap()
                .status,
            JobStatus::TimedOut
        );
        manager.cleanup(Some(&["owner".into()])).await.unwrap();
        assert!(manager.owned("owner", &id).is_err());
    }
}

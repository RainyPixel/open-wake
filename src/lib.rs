use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod doctor;
pub mod history;
pub mod job;
pub mod setup;
pub(crate) mod state;

pub const HOOK_TIMEOUT_SECONDS: u64 = 7 * 24 * 60 * 60;
pub const MAX_CONDITION_TIMEOUT: Duration = Duration::from_secs(HOOK_TIMEOUT_SECONDS - 60);
const OUTPUT_LIMIT_BYTES: usize = 4 * 1024;
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MIN_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);
const HOOK_LEASE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const HOOK_LEASE_STALE_AFTER: Duration = Duration::from_secs(5);
const CONDITION_VERSION: u8 = 4;
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobReference {
    pub id: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConditionStatus {
    Armed,
    Waiting,
    Succeeded,
    TimedOut,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    Checkpoint,
    Succeeded,
    TimedOut,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingNotification {
    pub kind: NotificationKind,
    pub created_at_ms: u64,
}

impl ConditionStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Armed | Self::Waiting)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Condition {
    pub version: u8,
    pub id: String,
    pub session_id: String,
    pub label: Option<String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    pub created_at_ms: u64,
    pub timeout_ms: u64,
    pub poll_every_ms: u64,
    pub check_timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_every_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_checkpoint_at_ms: Option<u64>,
    #[serde(default)]
    pub checkpoints: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_outcome: Option<job::JobOutcome>,
    pub status: ConditionStatus,
    pub attempts: u64,
    pub consecutive_check_timeouts: u8,
    pub last_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_signal: Option<i32>,
    pub last_output: String,
    pub resolved_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_notification: Option<PendingNotification>,
}

#[derive(Debug)]
pub struct ArmRequest {
    pub session_id: String,
    pub label: Option<String>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub timeout: Duration,
    pub poll_every: Duration,
    pub check_timeout: Duration,
    pub checkpoint_every: Option<Duration>,
    pub job: Option<JobReference>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookPhase {
    Starting,
    Checking,
    Sleeping,
    Delivering,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HookLease {
    version: u8,
    condition_id: String,
    owner_id: String,
    pid: u32,
    heartbeat_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<HookPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_check_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_check_completed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_group_id: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatcherState {
    Alive,
    Stale,
    Invalid,
    Armed,
    Inactive,
}

#[derive(Debug, Clone, Serialize)]
pub struct WatcherStatus {
    pub state: WatcherState,
    pub condition_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<HookPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check_started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check_completed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_group_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_error: Option<String>,
}

impl WatcherStatus {
    fn without_owner(
        state: WatcherState,
        condition_id: String,
        lease_error: Option<String>,
    ) -> Self {
        Self {
            state,
            condition_id,
            owner_id: None,
            pid: None,
            heartbeat_at_ms: None,
            heartbeat_age_ms: None,
            turn_id: None,
            phase: None,
            started_at_ms: None,
            phase_at_ms: None,
            last_check_started_at_ms: None,
            last_check_completed_at_ms: None,
            parent_pid: None,
            process_group_id: None,
            lease_error,
        }
    }
}

#[derive(Debug)]
pub struct ConditionSnapshot {
    pub condition: Condition,
    pub watcher: WatcherStatus,
}

#[derive(Debug, Deserialize)]
pub struct StopHookInput {
    pub session_id: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub hook_event_name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HookResult {
    Noop,
    Continue(String),
}

#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    Superseded,
    DeliveredButUnacknowledged(String),
}

#[derive(Debug)]
struct CheckResult {
    status: Option<ExitStatus>,
    output: String,
}

struct PredicateProcessGuard {
    child: Child,
    input: Option<ChildStdin>,
}

impl PredicateProcessGuard {
    fn spawn() -> Result<Self, String> {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "active=0; while IFS= read -r value; do active=$value; done; if test \"$active\" -gt 0 2>/dev/null; then /bin/kill -KILL -- \"-$active\" 2>/dev/null || :; fi",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|error| format!("start predicate process guard: {error}"))?;
        let Some(input) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("predicate process guard has no input pipe".to_owned());
        };
        let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFD) };
        if flags == -1
            || unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) }
                == -1
        {
            drop(input);
            let _ = child.wait();
            return Err(format!(
                "protect predicate process guard pipe: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self {
            child,
            input: Some(input),
        })
    }

    fn watch(&mut self, process_group_id: u32) -> Result<(), String> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| "predicate process guard input is closed".to_owned())?;
        writeln!(input, "{process_group_id}")
            .and_then(|()| input.flush())
            .map_err(|error| format!("update predicate process guard: {error}"))
    }

    fn clear(&mut self) -> Result<(), String> {
        self.watch(0)
    }
}

impl Drop for PredicateProcessGuard {
    fn drop(&mut self) {
        let _ = self.clear();
        self.input.take();
        let _ = self.child.wait();
    }
}

pub fn default_state_dir() -> PathBuf {
    if let Some(path) = env::var_os("OPEN_WAKE_STATE_DIR") {
        return PathBuf::from(path);
    }
    // The launcher and Stop hook must resolve the same directory even when
    // their write permissions differ.
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|path| PathBuf::from(path).join("open-wake"))
        .unwrap_or_else(|| PathBuf::from("/tmp").join(format!("open-wake-{}", current_user_name())))
}

pub(crate) fn directory_can_be_created(path: &Path) -> bool {
    let Some(existing) = path.ancestors().find(|ancestor| ancestor.exists()) else {
        return false;
    };
    if !existing.is_dir() {
        return false;
    }
    let Ok(existing) = CString::new(existing.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(existing.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

pub fn current_session_id(explicit: Option<String>) -> Result<String, String> {
    explicit
        .or_else(|| env::var("CODEX_THREAD_ID").ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            "CODEX_THREAD_ID is not set; run this command from a Codex turn or pass --thread"
                .to_owned()
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachAction {
    Armed,
    AlreadyActive,
    Completed,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct Attachment {
    pub action: AttachAction,
    pub job_status: job::JobSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_every_ms: Option<u64>,
}

pub fn attach(
    root: &Path,
    state_dir: &Path,
    id: &str,
    session_id: String,
    timeout: Duration,
    checkpoint_every: Option<Duration>,
) -> Result<Attachment, String> {
    let root = root.canonicalize().map_err(io_error("resolve job root"))?;
    let _history = job::lock_history(&root)?;
    let mut snapshot = job::snapshot(&root, id)?;
    let reference = JobReference {
        root,
        id: id.to_owned(),
    };
    let same_job = |condition: &Condition| {
        condition.status.is_active()
            && condition
                .job
                .as_ref()
                .is_some_and(|job| job.id == reference.id && job.root == reference.root)
    };
    let (action, wait) = if snapshot.is_ready() {
        // A known result never needs a writable runtime directory.
        let existing = status(state_dir, &session_id)
            .ok()
            .flatten()
            .filter(same_job);
        (terminal_action(&snapshot), existing)
    } else {
        let state_dir = job::canonical_state_dir(state_dir)?;
        if state_dir != snapshot.state_dir {
            return Err(format!(
                "use the job's original state directory {}",
                snapshot.state_dir.display()
            ));
        }
        let _session = lock_condition(&state_dir, &session_id)?;
        let existing = active_wait(&state_dir, &session_id)?;
        // The job may have finished while waiting for the session lock.
        snapshot = job::snapshot(&reference.root, id)?;
        if snapshot.is_ready() {
            (terminal_action(&snapshot), existing.filter(same_job))
        } else if let Some(wait) = existing {
            if !same_job(&wait) {
                return Err(active_wait_error(&wait));
            }
            (AttachAction::AlreadyActive, Some(wait))
        } else if snapshot.state == job::JobState::Starting {
            return Err(
                "job startup is unconfirmed. Retry attach after supervisor acknowledgement".into(),
            );
        } else {
            let request = ArmRequest {
                session_id,
                label: snapshot.label.clone(),
                cwd: env::current_dir().map_err(io_error("read current directory"))?,
                command: Vec::new(),
                timeout,
                poll_every: Duration::from_secs(1),
                check_timeout: Duration::ZERO,
                checkpoint_every,
                job: Some(reference),
            };
            validate_request(&request)?;
            (
                AttachAction::Armed,
                Some(write_new_wait(&state_dir, request)?),
            )
        }
    };
    Ok(Attachment {
        action,
        job_status: snapshot,
        condition_id: wait.as_ref().map(|condition| condition.id.clone()),
        timeout_ms: wait.as_ref().map(|condition| condition.timeout_ms),
        checkpoint_every_ms: wait.and_then(|condition| condition.checkpoint_every_ms),
    })
}

fn terminal_action(snapshot: &job::JobSnapshot) -> AttachAction {
    if snapshot.state == job::JobState::Completed {
        AttachAction::Completed
    } else {
        AttachAction::Unknown
    }
}

fn active_wait(state_dir: &Path, session_id: &str) -> Result<Option<Condition>, String> {
    match read_condition(&condition_path(state_dir, session_id)) {
        Ok(condition) if condition.status.is_active() => Ok(Some(condition)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read existing condition: {error}")),
    }
}

fn active_wait_error(existing: &Condition) -> String {
    format!(
        "condition {} is already active for this Codex session (status: {:?})",
        existing.id, existing.status
    )
}

pub fn arm(state_dir: &Path, request: ArmRequest) -> Result<Condition, String> {
    validate_request(&request)?;
    let _history = request
        .job
        .as_ref()
        .map(|reference| job::lock_initial_wait(reference, state_dir, &request.session_id))
        .transpose()?;
    let _lock = lock_condition(state_dir, &request.session_id)?;
    if let Some(existing) = active_wait(state_dir, &request.session_id)? {
        return Err(active_wait_error(&existing));
    }
    write_new_wait(state_dir, request)
}

// Caller holds the session lock and has checked for conflicting waits.
fn write_new_wait(state_dir: &Path, request: ArmRequest) -> Result<Condition, String> {
    let path = condition_path(state_dir, &request.session_id);
    let created_at_ms = now_ms();
    let checkpoint_every_ms = request.checkpoint_every.map(duration_ms);
    let condition = Condition {
        version: CONDITION_VERSION,
        id: new_condition_id(),
        session_id: request.session_id,
        label: request.label,
        cwd: request.cwd,
        command: request.command,
        created_at_ms,
        timeout_ms: duration_ms(request.timeout),
        poll_every_ms: duration_ms(request.poll_every),
        check_timeout_ms: duration_ms(request.check_timeout),
        checkpoint_every_ms,
        next_checkpoint_at_ms: checkpoint_every_ms.map(|interval| created_at_ms + interval),
        checkpoints: 0,
        job: request.job,
        job_outcome: None,
        status: ConditionStatus::Armed,
        attempts: 0,
        consecutive_check_timeouts: 0,
        last_exit_code: None,
        last_signal: None,
        last_output: String::new(),
        resolved_at_ms: None,
        pending_notification: None,
    };
    write_condition(&path, &condition).map_err(io_error("write condition"))?;
    let _ = fs::remove_file(hook_lease_path(
        path.parent().unwrap_or(Path::new(".")),
        &condition.session_id,
    ));
    Ok(condition)
}

pub fn status(state_dir: &Path, session_id: &str) -> Result<Option<Condition>, String> {
    let path = condition_path(state_dir, session_id);
    match read_condition(&path) {
        Ok(condition) => Ok(Some(condition)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read condition: {error}")),
    }
}

pub fn inspect_condition(
    state_dir: &Path,
    session_id: &str,
) -> Result<Option<ConditionSnapshot>, String> {
    let path = condition_path(state_dir, session_id);
    if !path.exists() {
        return Ok(None);
    }
    let _lock = lock_condition(state_dir, session_id)?;
    match read_condition(&path) {
        Ok(condition) => Ok(Some(ConditionSnapshot {
            watcher: watcher_status(&path, &condition, now_ms()),
            condition,
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read condition: {error}")),
    }
}

pub fn cancel(state_dir: &Path, session_id: &str) -> Result<Condition, String> {
    let _lock = lock_condition(state_dir, session_id)?;
    let path = condition_path(state_dir, session_id);
    let condition = read_condition(&path).map_err(io_error("read condition"))?;
    cancel_condition(&path, condition)
}

#[doc(hidden)]
pub fn cancel_if_current(
    state_dir: &Path,
    session_id: &str,
    expected_id: &str,
) -> Result<Option<Condition>, String> {
    let _lock = lock_condition(state_dir, session_id)?;
    let path = condition_path(state_dir, session_id);
    let condition = read_condition(&path).map_err(io_error("read condition"))?;
    if condition.id != expected_id {
        return Ok(None);
    }
    cancel_condition(&path, condition).map(Some)
}

fn cancel_condition(path: &Path, mut condition: Condition) -> Result<Condition, String> {
    if condition.status == ConditionStatus::Cancelled {
        return Ok(condition);
    }
    if !condition.status.is_active() {
        return Err(format!(
            "condition {} is already terminal (status: {:?}); inspect its recorded outcome before arming another condition and do not use cancel as a launch prefix",
            condition.id, condition.status
        ));
    }
    condition.pending_notification = None;
    mark_resolved(&mut condition, ConditionStatus::Cancelled);
    write_condition(path, &condition).map_err(io_error("cancel condition"))?;
    let _ = fs::remove_file(hook_lease_path(
        path.parent().unwrap_or(Path::new(".")),
        &condition.session_id,
    ));
    Ok(condition)
}

pub fn handle_stop_hook(state_dir: &Path, input: &StopHookInput) -> Result<HookResult, String> {
    if input.hook_event_name != "Stop" {
        return Ok(HookResult::Noop);
    }

    let (mut condition, owner_id) = {
        let _lock = lock_condition(state_dir, &input.session_id)?;
        let path = condition_path(state_dir, &input.session_id);
        let mut condition = match read_condition(&path) {
            Ok(condition)
                if condition.status == ConditionStatus::Armed
                    || condition.status == ConditionStatus::Waiting =>
            {
                condition
            }
            Ok(_) => return Ok(HookResult::Noop),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(HookResult::Noop);
            }
            Err(error) => return Err(format!("read condition: {error}")),
        };
        if condition.status == ConditionStatus::Waiting
            && watcher_status(&path, &condition, now_ms()).state == WatcherState::Alive
        {
            return Ok(HookResult::Noop);
        }
        let owner_id = new_condition_id();
        match read_hook_lease(&hook_lease_path(state_dir, &input.session_id)) {
            Ok(old_lease) => {
                let _ = fs::remove_file(condition_check_output_path(
                    state_dir,
                    &condition,
                    &old_lease.owner_id,
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("read hook lease: {error}")),
        }
        let started_at_ms = now_ms();
        let lease = HookLease {
            version: 2,
            condition_id: condition.id.clone(),
            owner_id: owner_id.clone(),
            pid: std::process::id(),
            heartbeat_at_ms: started_at_ms,
            turn_id: input.turn_id.clone(),
            phase: Some(HookPhase::Starting),
            started_at_ms: Some(started_at_ms),
            phase_at_ms: Some(started_at_ms),
            last_check_started_at_ms: None,
            last_check_completed_at_ms: None,
            parent_pid: Some(unsafe { libc::getppid() as u32 }),
            process_group_id: Some(unsafe { libc::getpgrp() }),
        };
        write_hook_lease(&hook_lease_path(state_dir, &input.session_id), &lease)
            .map_err(io_error("acquire hook lease"))?;
        condition.status = ConditionStatus::Waiting;
        if let Err(error) = write_condition(&path, &condition) {
            let _ = fs::remove_file(hook_lease_path(state_dir, &input.session_id));
            return Err(format!("mark condition waiting: {error}"));
        }
        (condition, owner_id)
    };
    let condition_id = condition.id.clone();
    let outcome = (|| -> Result<HookResult, String> {
        let mut predicate_guard = None;
        let set_phase = |phase, starts_check| {
            set_hook_phase(
                state_dir,
                &input.session_id,
                &condition_id,
                &owner_id,
                phase,
                starts_check,
            )
        };

        loop {
            let Some(current) = load_waiting_condition(
                state_dir,
                &input.session_id,
                &condition_id,
                &owner_id,
                "refresh condition",
            )?
            else {
                return Ok(HookResult::Noop);
            };
            condition = current;

            if condition.pending_notification.is_some() {
                if !set_phase(HookPhase::Delivering, false)? {
                    return Ok(HookResult::Noop);
                }
                return Ok(HookResult::Continue(format_pending_notification(
                    &condition,
                )?));
            }

            if !set_phase(HookPhase::Checking, true)? {
                return Ok(HookResult::Noop);
            }
            let updated = if let Some(job) = &condition.job {
                observe_job(state_dir, &condition, &owner_id, job)?
            } else if now_ms() >= condition_deadline_ms(&condition) {
                update_waiting_condition(
                    state_dir,
                    &input.session_id,
                    &condition_id,
                    &owner_id,
                    "resolve condition deadline",
                    None,
                    |current| queue_notification(current, NotificationKind::TimedOut),
                )?
            } else {
                let guard = match &mut predicate_guard {
                    Some(guard) => guard,
                    None => predicate_guard.insert(PredicateProcessGuard::spawn()?),
                };
                let check = run_check(state_dir, &condition, &owner_id, guard, || {
                    set_phase(HookPhase::Checking, false)
                });
                let observed_at_ms = now_ms();
                update_waiting_condition(
                    state_dir,
                    &input.session_id,
                    &condition_id,
                    &owner_id,
                    "record condition check",
                    Some(observed_at_ms),
                    |current| record_predicate_check(current, check, observed_at_ms),
                )?
            };
            let Some(updated) = updated else {
                return Ok(HookResult::Noop);
            };
            condition = updated;

            if condition.pending_notification.is_some() {
                return Ok(HookResult::Continue(format_pending_notification(
                    &condition,
                )?));
            }

            let next_check = now_ms()
                .saturating_add(condition.poll_every_ms)
                .min(condition_deadline_ms(&condition))
                .min(condition.next_checkpoint_at_ms.unwrap_or(u64::MAX));
            loop {
                let remaining = Duration::from_millis(next_check.saturating_sub(now_ms()));
                if remaining.is_zero() {
                    break;
                }
                thread::sleep(remaining.min(HOOK_LEASE_REFRESH_INTERVAL));
                if now_ms() < next_check && !set_phase(HookPhase::Sleeping, false)? {
                    return Ok(HookResult::Noop);
                }
            }
        }
    })();

    match outcome {
        Ok(result) => Ok(result),
        Err(error) => recover_owned_hook_failure(
            state_dir,
            &input.session_id,
            &condition_id,
            &owner_id,
            error,
        ),
    }
}

fn observe_job(
    state_dir: &Path,
    condition: &Condition,
    owner_id: &str,
    job: &JobReference,
) -> Result<Option<Condition>, String> {
    // Always read a final snapshot at or after the deadline, even on a late Stop.
    let started_at_ms = now_ms();
    let observation = job::observe(job);
    let observed_at_ms = now_ms();
    update_waiting_condition(
        state_dir,
        &condition.session_id,
        &condition.id,
        owner_id,
        "record job observation",
        Some(observed_at_ms),
        |current| {
            current.attempts += 1;
            let deadline = condition_deadline_ms(current);
            match observation {
                Ok(Some(outcome)) => {
                    current.job_outcome = Some(outcome);
                    queue_notification(current, NotificationKind::Succeeded);
                }
                Err(error) => {
                    current.job_outcome = Some(job::JobOutcome::Unknown);
                    current.last_output = error;
                    queue_notification(current, NotificationKind::Failed);
                }
                Ok(None) if started_at_ms >= deadline => {
                    queue_notification(current, NotificationKind::TimedOut);
                }
                Ok(None) if observed_at_ms < deadline => {
                    queue_due_checkpoint(current, observed_at_ms);
                }
                Ok(None) => {} // The snapshot crossed the deadline. Recheck without sleeping.
            }
        },
    )
}

fn recover_owned_hook_failure(
    state_dir: &Path,
    session_id: &str,
    condition_id: &str,
    owner_id: &str,
    error: String,
) -> Result<HookResult, String> {
    let recovery = update_waiting_condition(
        state_dir,
        session_id,
        condition_id,
        owner_id,
        "record internal hook failure",
        None,
        |current| {
            current.last_exit_code = None;
            current.last_signal = None;
            current.last_output = format!("open-wake hook failed internally: {error}");
            queue_notification(current, NotificationKind::Failed);
        },
    );
    match recovery {
        Ok(Some(condition)) => Ok(HookResult::Continue(format_pending_notification(
            &condition,
        )?)),
        Ok(None) => Ok(HookResult::Noop),
        Err(recovery_error) => Err(format!(
            "{error}; additionally failed to record the hook failure: {recovery_error}"
        )),
    }
}

#[doc(hidden)]
pub fn acknowledge_hook_delivery(state_dir: &Path, input: &StopHookInput) -> Result<bool, String> {
    match deliver_hook_notification(state_dir, input, || Ok(()))? {
        DeliveryStatus::Delivered => Ok(true),
        DeliveryStatus::Superseded => Ok(false),
        DeliveryStatus::DeliveredButUnacknowledged(error) => Err(error),
    }
}

#[doc(hidden)]
pub fn deliver_hook_notification(
    state_dir: &Path,
    input: &StopHookInput,
    deliver: impl FnOnce() -> Result<(), String>,
) -> Result<DeliveryStatus, String> {
    if input.hook_event_name != "Stop" {
        return Ok(DeliveryStatus::Superseded);
    }
    let _lock = lock_condition(state_dir, &input.session_id)?;
    let path = condition_path(state_dir, &input.session_id);
    let mut condition = match read_condition(&path) {
        Ok(condition) => condition,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DeliveryStatus::Superseded);
        }
        Err(error) => return Err(format!("read delivered condition: {error}")),
    };
    if condition.status != ConditionStatus::Waiting {
        return Ok(DeliveryStatus::Superseded);
    }
    let Some(notification) = condition.pending_notification.clone() else {
        return Ok(DeliveryStatus::Superseded);
    };
    let lease = read_hook_lease(&hook_lease_path(state_dir, &input.session_id))
        .map_err(io_error("read delivered hook lease"))?;
    if lease.condition_id != condition.id
        || lease.pid != std::process::id()
        || lease.turn_id != input.turn_id
    {
        return Ok(DeliveryStatus::Superseded);
    }

    condition.pending_notification = None;

    match notification.kind {
        NotificationKind::Checkpoint => {
            condition.status = ConditionStatus::Armed;
            let deadline_at_ms = condition_deadline_ms(&condition);
            condition.next_checkpoint_at_ms = condition
                .checkpoint_every_ms
                .map(|interval| now_ms().saturating_add(interval).min(deadline_at_ms));
        }
        NotificationKind::Succeeded => {
            mark_resolved_at(
                &mut condition,
                ConditionStatus::Succeeded,
                notification.created_at_ms,
            );
        }
        NotificationKind::TimedOut => {
            mark_resolved_at(
                &mut condition,
                ConditionStatus::TimedOut,
                notification.created_at_ms,
            );
        }
        NotificationKind::Failed => {
            mark_resolved_at(
                &mut condition,
                ConditionStatus::Failed,
                notification.created_at_ms,
            );
        }
    }
    validate_condition(&condition)
        .map_err(|error| format!("validate delivered condition: {error}"))?;
    deliver()?;
    if let Err(error) = write_condition(&path, &condition) {
        return Ok(DeliveryStatus::DeliveredButUnacknowledged(format!(
            "acknowledge hook delivery: {error}"
        )));
    }
    let _ = fs::remove_file(hook_lease_path(state_dir, &input.session_id));
    Ok(DeliveryStatus::Delivered)
}

pub fn hook_output(result: HookResult) -> Value {
    match result {
        HookResult::Noop => json!({}),
        HookResult::Continue(reason) => json!({
            "decision": "block",
            "reason": reason,
        }),
    }
}

pub fn hook_config(binary: &Path) -> Value {
    let command = format!("{} hook", shell_quote(binary.as_os_str()));
    setup::managed_hook_config(&command)
}

fn validate_request(request: &ArmRequest) -> Result<(), String> {
    if request.command.is_empty() != request.job.is_some() {
        return Err("expected exactly one predicate or job".to_owned());
    }
    if request.timeout.is_zero() {
        return Err("--timeout must be greater than zero".to_owned());
    }
    if request.timeout > MAX_CONDITION_TIMEOUT {
        return Err(format!(
            "--timeout must be shorter than the configured seven-day Stop hook timeout (max {}s)",
            MAX_CONDITION_TIMEOUT.as_secs()
        ));
    }
    if request.poll_every < MIN_POLL_INTERVAL {
        return Err("--poll-every must be at least 50ms".to_owned());
    }
    if request.job.is_none() && request.check_timeout.is_zero() {
        return Err("--check-timeout must be greater than zero".to_owned());
    }
    if let Some(checkpoint_every) = request.checkpoint_every {
        if checkpoint_every < MIN_CHECKPOINT_INTERVAL {
            return Err("--checkpoint-every must be at least 1m".to_owned());
        }
        if checkpoint_every >= request.timeout {
            return Err("--checkpoint-every must be shorter than --timeout".to_owned());
        }
    }
    if !request.cwd.is_dir() {
        return Err(format!(
            "condition working directory does not exist: {}",
            request.cwd.display()
        ));
    }
    Ok(())
}

fn queue_due_checkpoint(condition: &mut Condition, observed_at_ms: u64) {
    if condition
        .next_checkpoint_at_ms
        .is_some_and(|checkpoint| observed_at_ms >= checkpoint)
    {
        condition.checkpoints += 1;
        queue_notification(condition, NotificationKind::Checkpoint);
    }
}

fn record_predicate_check(
    current: &mut Condition,
    check: Result<CheckResult, String>,
    observed_at_ms: u64,
) {
    current.attempts += 1;
    current.last_exit_code = None;
    current.last_signal = None;
    let outcome = match check {
        Err(error) => {
            current.last_output = error;
            Some(NotificationKind::Failed)
        }
        Ok(CheckResult {
            status: None,
            output,
        }) => {
            current.consecutive_check_timeouts =
                current.consecutive_check_timeouts.saturating_add(1);
            current.last_output = output;
            (current.consecutive_check_timeouts >= 3).then_some(NotificationKind::Failed)
        }
        Ok(CheckResult {
            status: Some(status),
            output,
        }) => {
            current.consecutive_check_timeouts = 0;
            current.last_exit_code = status.code();
            current.last_output = output;
            match status.code() {
                Some(0) => Some(NotificationKind::Succeeded),
                Some(1) => None,
                Some(_) => Some(NotificationKind::Failed),
                None => {
                    current.last_signal = status.signal();
                    Some(NotificationKind::Failed)
                }
            }
        }
    };
    if observed_at_ms >= condition_deadline_ms(current) {
        queue_notification(current, NotificationKind::TimedOut);
    } else if let Some(kind) = outcome {
        queue_notification(current, kind);
    } else {
        queue_due_checkpoint(current, observed_at_ms);
    }
}

fn run_check(
    state_dir: &Path,
    condition: &Condition,
    owner_id: &str,
    process_guard: &mut PredicateProcessGuard,
    refresh: impl Fn() -> Result<bool, String>,
) -> Result<CheckResult, String> {
    let output_path = condition_check_output_path(state_dir, condition, owner_id);
    let result = run_check_with_output(condition, &output_path, process_guard, refresh);
    let _ = fs::remove_file(output_path);
    result
}

fn run_check_with_output(
    condition: &Condition,
    output_path: &Path,
    process_guard: &mut PredicateProcessGuard,
    refresh: impl Fn() -> Result<bool, String>,
) -> Result<CheckResult, String> {
    let output = open_private_truncate(output_path).map_err(io_error("open check output"))?;
    let error_output = output.try_clone().map_err(io_error("clone check output"))?;
    let started = Instant::now();
    let mut child = Command::new(&condition.command[0])
        .args(&condition.command[1..])
        .current_dir(&condition.cwd)
        .env("OPEN_WAKE_CONDITION_ID", &condition.id)
        .stdout(Stdio::from(output))
        .stderr(Stdio::from(error_output))
        .process_group(0)
        .spawn()
        .map_err(io_error("start predicate"))?;
    let result = (|| {
        process_guard.watch(child.id())?;
        let mut refreshed = started;
        let timeout = Duration::from_millis(condition.check_timeout_ms);
        loop {
            if let Some(status) = child.try_wait().map_err(io_error("wait for predicate"))? {
                return Ok(Some(status));
            }
            let remaining = timeout
                .saturating_sub(started.elapsed())
                .min(Duration::from_millis(
                    condition_deadline_ms(condition).saturating_sub(now_ms()),
                ));
            if remaining.is_zero() {
                return Ok(None);
            }
            if refreshed.elapsed() >= HOOK_LEASE_REFRESH_INTERVAL {
                if !refresh()? {
                    return Err("predicate no longer owns its wait".to_owned());
                }
                refreshed = Instant::now();
            }
            thread::sleep(remaining.min(MIN_POLL_INTERVAL));
        }
    })();
    if !matches!(result, Ok(Some(_))) {
        // A timeout, cancellation or error stops only this predicate's process group.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.kill();
        child.wait().map_err(io_error("reap predicate"))?;
    }
    process_guard.clear()?;
    Ok(CheckResult {
        status: result?,
        output: read_tail(output_path, OUTPUT_LIMIT_BYTES)
            .map_err(io_error("read check output"))?,
    })
}

fn mark_resolved(condition: &mut Condition, status: ConditionStatus) {
    mark_resolved_at(condition, status, now_ms());
}

fn condition_deadline_ms(condition: &Condition) -> u64 {
    condition.created_at_ms.saturating_add(condition.timeout_ms)
}

fn mark_resolved_at(condition: &mut Condition, status: ConditionStatus, resolved_at_ms: u64) {
    condition.status = status;
    condition.resolved_at_ms = Some(resolved_at_ms);
}

fn queue_notification(condition: &mut Condition, kind: NotificationKind) {
    condition.pending_notification = Some(PendingNotification {
        kind,
        created_at_ms: now_ms(),
    });
}

fn format_pending_notification(condition: &Condition) -> Result<String, String> {
    let notification = condition
        .pending_notification
        .as_ref()
        .ok_or_else(|| "condition has no pending notification".to_owned())?;
    if notification.kind == NotificationKind::Checkpoint {
        return Ok(format_checkpoint(condition, notification.created_at_ms));
    }

    let mut rendered = condition.clone();
    rendered.status = match notification.kind {
        NotificationKind::Succeeded => ConditionStatus::Succeeded,
        NotificationKind::TimedOut => ConditionStatus::TimedOut,
        NotificationKind::Failed => ConditionStatus::Failed,
        NotificationKind::Checkpoint => unreachable!(),
    };
    rendered.resolved_at_ms = Some(notification.created_at_ms);
    Ok(format_continuation(&rendered))
}

fn format_continuation(condition: &Condition) -> String {
    let outcome = match condition.status {
        ConditionStatus::Succeeded => "condition met",
        ConditionStatus::TimedOut => "deadline reached",
        ConditionStatus::Failed => "condition check failed",
        _ => "condition resolved",
    };
    format_message(
        condition,
        outcome,
        condition.resolved_at_ms.unwrap_or_else(now_ms),
    )
}

fn format_checkpoint(condition: &Condition, checkpoint_at_ms: u64) -> String {
    let outcome = format!("progress checkpoint {}", condition.checkpoints);
    format_message(condition, &outcome, checkpoint_at_ms)
}

fn format_message(condition: &Condition, outcome: &str, at_ms: u64) -> String {
    let elapsed = Duration::from_millis(at_ms.saturating_sub(condition.created_at_ms));
    let mut message = format!(
        "open-wake: {outcome} after {} ({} checks).",
        humantime::format_duration(elapsed),
        condition.attempts
    );
    if let Some(label) = &condition.label {
        message.push_str(" Label: ");
        message.extend(label.chars().take(80));
        message.push('.');
    }
    append_job_context(&mut message, condition);
    if let Some(code) = condition.last_exit_code {
        message.push_str(&format!(" Last exit code: {code}."));
    }
    if let Some(signal) = condition.last_signal {
        message.push_str(&format!(" Predicate terminated by signal {signal}."));
    }
    if condition.consecutive_check_timeouts > 0 {
        message.push_str(&format!(
            " Predicate timed out ({} consecutive).",
            condition.consecutive_check_timeouts
        ));
    }
    if condition.status == ConditionStatus::Waiting {
        message.push_str(" The same condition remains armed. Report progress and finish the turn to continue waiting.");
    }
    if !condition.last_output.trim().is_empty() {
        message.push_str("\n\nEvidence:\n");
        let output = condition.last_output.trim_end();
        let mut start = output
            .len()
            .saturating_sub(OUTPUT_LIMIT_BYTES.saturating_sub(message.len() + 1));
        while !output.is_char_boundary(start) {
            start += 1;
        }
        message.push_str(&output[start..]);
        message.push('\n');
    }
    if message.len() > OUTPUT_LIMIT_BYTES {
        let mut end = OUTPUT_LIMIT_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    message
}

fn append_job_context(message: &mut String, condition: &Condition) {
    if let Some(job) = &condition.job {
        message.push_str(&format!(" Job ID `{}`", job.id));
        if let Some(outcome) = condition.job_outcome {
            message.push_str(&format!(", {outcome}"));
        }
        message.push('.');
        if matches!(
            condition.status,
            ConditionStatus::TimedOut | ConditionStatus::Failed
        ) {
            message.push_str(" The command may still be running. Verify before relaunching.");
        }
    }
}

fn condition_path(state_dir: &Path, session_id: &str) -> PathBuf {
    state_dir.join(format!("{}.json", safe_name(session_id)))
}

fn condition_lock_path(state_dir: &Path, session_id: &str) -> PathBuf {
    state_dir.join(format!(".{}.lock", safe_name(session_id)))
}

fn condition_check_output_path(state_dir: &Path, condition: &Condition, owner_id: &str) -> PathBuf {
    state_dir.join(format!(
        "{}.{}.{}.last-check.log",
        safe_name(&condition.session_id),
        safe_name(&condition.id),
        safe_name(owner_id)
    ))
}

fn hook_lease_path(state_dir: &Path, session_id: &str) -> PathBuf {
    state_dir.join(format!(".{}.owner.json", safe_name(session_id)))
}

fn watcher_status(
    condition_path: &Path,
    condition: &Condition,
    observed_at_ms: u64,
) -> WatcherStatus {
    if condition.status == ConditionStatus::Armed {
        return WatcherStatus::without_owner(WatcherState::Armed, condition.id.clone(), None);
    }
    if !condition.status.is_active() {
        return WatcherStatus::without_owner(WatcherState::Inactive, condition.id.clone(), None);
    }

    let lease_path = hook_lease_path(
        condition_path.parent().unwrap_or_else(|| Path::new(".")),
        &condition.session_id,
    );
    match read_hook_lease(&lease_path) {
        Ok(lease) => {
            let heartbeat_age_ms = observed_at_ms.saturating_sub(lease.heartbeat_at_ms);
            let matches_condition = lease.condition_id == condition.id;
            let future_heartbeat = lease.heartbeat_at_ms > observed_at_ms.saturating_add(1_000);
            let process_alive = process_exists(lease.pid);
            let alive = matches_condition
                && !future_heartbeat
                && process_alive
                && heartbeat_age_ms <= duration_ms(HOOK_LEASE_STALE_AFTER);
            let lease_error = if future_heartbeat {
                Some("hook lease heartbeat is in the future".to_owned())
            } else if !process_alive {
                Some("hook process no longer exists".to_owned())
            } else {
                None
            };
            WatcherStatus {
                state: if alive {
                    WatcherState::Alive
                } else {
                    WatcherState::Stale
                },
                condition_id: condition.id.clone(),
                owner_id: Some(lease.owner_id),
                pid: Some(lease.pid),
                heartbeat_at_ms: Some(lease.heartbeat_at_ms),
                heartbeat_age_ms: Some(heartbeat_age_ms),
                turn_id: lease.turn_id,
                phase: lease.phase,
                started_at_ms: lease.started_at_ms,
                phase_at_ms: lease.phase_at_ms,
                last_check_started_at_ms: lease.last_check_started_at_ms,
                last_check_completed_at_ms: lease.last_check_completed_at_ms,
                parent_pid: lease.parent_pid,
                process_group_id: lease.process_group_id,
                lease_error,
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            WatcherStatus::without_owner(WatcherState::Stale, condition.id.clone(), None)
        }
        Err(error) => WatcherStatus::without_owner(
            WatcherState::Invalid,
            condition.id.clone(),
            Some(error.to_string()),
        ),
    }
}

fn process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if result == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn lock_condition(state_dir: &Path, session_id: &str) -> Result<File, String> {
    state::ensure_state_dir(state_dir).map_err(|error| {
        format!("cannot prepare state directory {}: {error}. The command and Stop hook need the same private directory. Use native waiting if permissions differ", state_dir.display())
    })?;
    let lock_path = condition_lock_path(state_dir, session_id);
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(io_error("open condition lock"))?;
    lock_exclusive(lock)
}

fn lock_exclusive(lock: File) -> Result<File, String> {
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(lock);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(format!("acquire lock: {error}"));
        }
    }
}

// Atomic rename keeps individual records readable. The session lock makes the
// read/validate/write transition linearizable across CLI and hook processes.
fn read_waiting_condition(
    path: &Path,
    expected_id: &str,
    expected_owner_id: &str,
    context: &str,
) -> Result<Option<Condition>, String> {
    match read_condition(path) {
        Ok(condition)
            if condition.id == expected_id && condition.status == ConditionStatus::Waiting =>
        {
            let lease_path = hook_lease_path(
                path.parent().unwrap_or_else(|| Path::new(".")),
                &condition.session_id,
            );
            Ok(
                if hook_lease_is_owned(&lease_path, expected_id, expected_owner_id)? {
                    Some(condition)
                } else {
                    None
                },
            )
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{context}: {error}")),
    }
}

fn load_waiting_condition(
    state_dir: &Path,
    session_id: &str,
    expected_id: &str,
    expected_owner_id: &str,
    context: &'static str,
) -> Result<Option<Condition>, String> {
    let _lock = lock_condition(state_dir, session_id)?;
    let path = condition_path(state_dir, session_id);
    read_waiting_condition(&path, expected_id, expected_owner_id, context)
}

fn update_waiting_condition(
    state_dir: &Path,
    session_id: &str,
    expected_id: &str,
    expected_owner_id: &str,
    context: &'static str,
    check_completed_at_ms: Option<u64>,
    update: impl FnOnce(&mut Condition),
) -> Result<Option<Condition>, String> {
    let _lock = lock_condition(state_dir, session_id)?;
    let path = condition_path(state_dir, session_id);
    let Some(mut condition) =
        read_waiting_condition(&path, expected_id, expected_owner_id, context)?
    else {
        return Ok(None);
    };
    let mut lease = read_hook_lease(&hook_lease_path(state_dir, session_id))
        .map_err(|error| format!("{context}: read hook lease: {error}"))?;
    update(&mut condition);
    write_condition(&path, &condition).map_err(|error| format!("{context}: {error}"))?;
    if condition.status.is_active() {
        let observed_at_ms = now_ms();
        lease.heartbeat_at_ms = observed_at_ms;
        if let Some(completed_at_ms) = check_completed_at_ms {
            lease.last_check_completed_at_ms = Some(completed_at_ms);
        }
        lease.phase = Some(if condition.pending_notification.is_some() {
            HookPhase::Delivering
        } else {
            HookPhase::Sleeping
        });
        lease.phase_at_ms = Some(observed_at_ms);
        if let Err(error) = write_hook_lease(&hook_lease_path(state_dir, session_id), &lease)
            && condition.pending_notification.is_none()
        {
            return Err(format!("{context}: refresh hook lease: {error}"));
        }
    } else {
        let _ = fs::remove_file(hook_lease_path(state_dir, session_id));
    }
    Ok(Some(condition))
}

fn set_hook_phase(
    state_dir: &Path,
    session_id: &str,
    expected_id: &str,
    expected_owner_id: &str,
    phase: HookPhase,
    starts_check: bool,
) -> Result<bool, String> {
    let _lock = lock_condition(state_dir, session_id)?;
    let path = condition_path(state_dir, session_id);
    if read_waiting_condition(&path, expected_id, expected_owner_id, "set hook phase")?.is_none() {
        return Ok(false);
    }
    let lease_path = hook_lease_path(state_dir, session_id);
    let mut lease = read_hook_lease(&lease_path).map_err(io_error("read hook phase lease"))?;
    let observed_at_ms = now_ms();
    if lease.phase != Some(phase) {
        lease.phase = Some(phase);
        lease.phase_at_ms = Some(observed_at_ms);
    }
    lease.heartbeat_at_ms = observed_at_ms;
    if starts_check {
        lease.last_check_started_at_ms = Some(observed_at_ms);
    }
    write_hook_lease(&lease_path, &lease).map_err(io_error("write hook phase lease"))?;
    Ok(true)
}

fn hook_lease_is_owned(
    lease_path: &Path,
    condition_id: &str,
    owner_id: &str,
) -> Result<bool, String> {
    match read_hook_lease(lease_path) {
        Ok(lease) => Ok(lease.condition_id == condition_id && lease.owner_id == owner_id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("read hook lease: {error}")),
    }
}

fn read_hook_lease(path: &Path) -> io::Result<HookLease> {
    let file = File::open(path)?;
    let lease: HookLease = serde_json::from_reader(file)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    validate_hook_lease(&lease)?;
    Ok(lease)
}

fn write_hook_lease(path: &Path, lease: &HookLease) -> io::Result<()> {
    validate_hook_lease(lease)?;
    state::write_private_json(path, lease, "owner")
}

fn validate_hook_lease(lease: &HookLease) -> io::Result<()> {
    if lease.version != 2 {
        return Err(io::Error::other(format!(
            "unsupported hook lease version {}",
            lease.version
        )));
    }
    if lease.pid == 0
        || lease.pid > i32::MAX as u32
        || lease.condition_id.is_empty()
        || lease.owner_id.is_empty()
    {
        return Err(io::Error::other("invalid hook owner lease"));
    }
    if lease.phase.is_none()
        || lease.started_at_ms.is_none()
        || lease.phase_at_ms.is_none()
        || lease.parent_pid.is_none()
        || lease.process_group_id.is_none()
    {
        return Err(io::Error::other("incomplete hook owner diagnostics"));
    }
    Ok(())
}

fn safe_name(value: &str) -> String {
    let mut name = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || (byte == b'.' && !name.is_empty()) {
            name.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut name, "_{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    name
}

fn read_condition(path: &Path) -> io::Result<Condition> {
    let file = File::open(path)?;
    let record: Value = serde_json::from_reader(file)?;
    if record["version"] != CONDITION_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported condition version {}", record["version"]),
        ));
    }
    let condition: Condition = serde_json::from_value(record)?;
    validate_condition(&condition)?;
    Ok(condition)
}

fn write_condition(path: &Path, condition: &Condition) -> io::Result<()> {
    validate_condition(condition)?;
    state::write_private_json(path, condition, "condition")
}

fn validate_condition(condition: &Condition) -> io::Result<()> {
    if condition.version != CONDITION_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported condition version {}", condition.version),
        ));
    }
    if condition.timeout_ms == 0 {
        return Err(io::Error::other(
            "condition timeout must be greater than zero",
        ));
    }
    if condition.poll_every_ms < duration_ms(MIN_POLL_INTERVAL) {
        return Err(io::Error::other("condition poll interval is too short"));
    }
    if condition.command.is_empty() != condition.job.is_some() {
        return Err(io::Error::other("expected exactly one predicate or job"));
    }
    if condition.job.is_none() && condition.check_timeout_ms == 0 {
        return Err(io::Error::other(
            "condition check timeout must be greater than zero",
        ));
    }
    if let Some(checkpoint_every_ms) = condition.checkpoint_every_ms
        && (checkpoint_every_ms < duration_ms(MIN_CHECKPOINT_INTERVAL)
            || checkpoint_every_ms >= condition.timeout_ms)
    {
        return Err(io::Error::other("invalid condition checkpoint interval"));
    }
    if condition.checkpoint_every_ms.is_some() != condition.next_checkpoint_at_ms.is_some() {
        return Err(io::Error::other("inconsistent condition checkpoint state"));
    }
    if condition
        .next_checkpoint_at_ms
        .is_some_and(|checkpoint_at_ms| checkpoint_at_ms > condition_deadline_ms(condition))
    {
        return Err(io::Error::other(
            "condition checkpoint is after its deadline",
        ));
    }
    if condition.pending_notification.is_some() && condition.status != ConditionStatus::Waiting {
        return Err(io::Error::other(
            "pending notification requires a waiting condition",
        ));
    }
    if condition
        .pending_notification
        .as_ref()
        .is_some_and(|notification| {
            notification.kind == NotificationKind::Checkpoint
                && (condition.checkpoint_every_ms.is_none() || condition.checkpoints == 0)
        })
    {
        return Err(io::Error::other(
            "pending checkpoint requires checkpoint state",
        ));
    }
    Ok(())
}

fn open_private_truncate(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn read_tail(path: &Path, max_bytes: usize) -> io::Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let truncated = size > max_bytes as u64;
    if truncated {
        file.seek(SeekFrom::Start(size - max_bytes as u64))?;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut bytes)?;
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        output.insert_str(0, "... output truncated ...\n");
    }
    Ok(output)
}

pub(crate) fn shell_quote(value: &OsStr) -> String {
    let value = value.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn new_condition_id() -> String {
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{sequence}", now_ms(), std::process::id())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn current_user_name() -> String {
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .unwrap_or_else(|_| "unknown".to_owned())
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .collect()
}

fn io_error(context: &'static str) -> impl FnOnce(io::Error) -> String {
    move |error| format!("{context}: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_name_cannot_escape_state_directory() {
        assert_eq!(safe_name("../../thread/one"), "_2E._2F.._2Fthread_2Fone");
        assert_ne!(safe_name("thread/one"), safe_name("thread_2Fone"));
    }

    #[test]
    fn hook_output_requests_a_continuation_only_for_a_result() {
        assert_eq!(hook_output(HookResult::Noop), json!({}));
        assert_eq!(
            hook_output(HookResult::Continue("ready".to_owned())),
            json!({"decision": "block", "reason": "ready"})
        );
    }
}

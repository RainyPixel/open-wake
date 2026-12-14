use crate::JobReference;
use serde::{Deserialize, Serialize};
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
const CHILD_CHECK_INTERVAL: Duration = Duration::from_millis(250);
const SUPERVISOR_START_TIMEOUT: Duration = Duration::from_secs(5);
const SUPERVISOR_START_CHECK_INTERVAL: Duration = Duration::from_millis(10);
const JOB_SPEC_VERSION: u8 = 2;
pub const STALE_AFTER: Duration = Duration::from_secs(5);
static NEXT_JOB: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub version: u8,
    pub id: String,
    pub session_id: String,
    pub state_dir: PathBuf,
    pub label: Option<String>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub created_at_ms: u64,
    pub supervisor_pid: Option<u32>,
    pub child_pid: Option<u32>,
    pub started_at_ms: Option<u64>,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub version: u8,
    pub completed_at_ms: u64,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    ExitCode(i32),
    Signal(i32),
    Unknown,
}

impl fmt::Display for JobOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExitCode(code) => write!(f, "exit code {code}"),
            Self::Signal(signal) => write!(f, "signal {signal}"),
            Self::Unknown => f.write_str("outcome unknown"),
        }
    }
}

impl JobResult {
    fn outcome(&self) -> Result<JobOutcome, String> {
        if self.version != 1 {
            return Err(format!("unsupported job result version {}", self.version));
        }
        match (self.exit_code, self.signal, &self.error) {
            (Some(code @ 0..=255), None, None) => Ok(JobOutcome::ExitCode(code)),
            (None, Some(signal @ 1..=127), None) => Ok(JobOutcome::Signal(signal)),
            (None, None, Some(_)) => Ok(JobOutcome::Unknown),
            _ => Err("invalid job result".to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Starting,
    Running,
    Completed,
    SupervisorFailed,
    Stale,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobSnapshot {
    pub id: String,
    pub state_dir: PathBuf,
    pub label: Option<String>,
    pub state: JobState,
    pub supervisor_pid: Option<u32>,
    pub child_pid: Option<u32>,
    pub created_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub heartbeat_at_ms: Option<u64>,
    pub result: Option<JobResult>,
    pub log_path: PathBuf,
}

impl JobSnapshot {
    pub fn is_ready(&self) -> bool {
        matches!(
            self.state,
            JobState::Completed | JobState::SupervisorFailed | JobState::Stale
        )
    }

    pub fn summary(&self) -> String {
        let label = match &self.label {
            Some(label) => format!("{} ({label})", self.id),
            None => self.id.clone(),
        };
        match self.state {
            JobState::Starting => format!(
                "job `{label}` is starting; log: {}",
                self.log_path.display()
            ),
            JobState::Running => format!(
                "job `{label}` is still running; log: {}",
                self.log_path.display()
            ),
            JobState::Completed => {
                let result = self.result.as_ref().expect("completed job has a result");
                let outcome = result.outcome().expect("validated job result");
                format!(
                    "job `{label}` completed with {outcome} after {}; log: {}",
                    humantime::format_duration(Duration::from_millis(result.duration_ms)),
                    self.log_path.display()
                )
            }
            JobState::SupervisorFailed => {
                let error = self
                    .result
                    .as_ref()
                    .and_then(|result| result.error.as_deref())
                    .unwrap_or("unknown supervisor error");
                format!(
                    "job `{label}` supervisor failed: {error}; log: {}",
                    self.log_path.display()
                )
            }
            JobState::Stale => format!(
                "job `{label}` has a stale supervisor heartbeat; the command may still be running; log: {}",
                self.log_path.display()
            ),
        }
    }
}

pub fn default_job_root() -> PathBuf {
    if let Some(path) = env::var_os("OPEN_WAKE_JOB_DIR") {
        return PathBuf::from(path);
    }
    let preferred = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .map(|path| path.join("open-wake/jobs"))
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .map(|path| path.join(".local/state/open-wake/jobs"))
        });
    let fallback = PathBuf::from("/var/tmp")
        .join(format!("open-wake-{}", current_user_name()))
        .join("jobs");
    choose_job_root(preferred, fallback)
}

fn choose_job_root(preferred: Option<PathBuf>, fallback: PathBuf) -> PathBuf {
    preferred
        .filter(|path| crate::directory_can_be_created(path))
        .unwrap_or(fallback)
}

// A new attachment and a history sweep must not pass one another.
pub fn lock_history(root: &Path) -> Result<File, String> {
    crate::lock_exclusive(File::open(root).map_err(io_error("open job root"))?)
}

pub(crate) fn canonical_state_dir(path: &Path) -> Result<PathBuf, String> {
    // Recreate an expired runtime directory without chmod on unrelated paths.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .and_then(|()| path.canonicalize())
        .map_err(|error| format!("cannot prepare state directory {}: {error}. The command and Stop hook need the same private directory. Use native waiting if permissions differ", path.display()))
}

pub fn prepare(
    root: &Path,
    state_dir: &Path,
    session_id: String,
    label: Option<String>,
    cwd: PathBuf,
    command: Vec<String>,
) -> Result<JobSpec, String> {
    if command.is_empty() {
        return Err("job command is required after --".to_owned());
    }
    if !cwd.is_dir() {
        return Err(format!(
            "job working directory does not exist: {}",
            cwd.display()
        ));
    }
    let state_dir = canonical_state_dir(state_dir)?;
    crate::state::ensure_state_dir(root).map_err(io_error("create job root"))?;
    let root = root
        .canonicalize()
        .map_err(|error| format!("resolve job root {}: {error}", root.display()))?;
    let id = new_job_id();
    let directory = root.join(&id);
    fs::create_dir(&directory)
        .map_err(|error| format!("create job directory {}: {error}", directory.display()))?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("secure job directory {}: {error}", directory.display()))?;
    let spec = JobSpec {
        version: JOB_SPEC_VERSION,
        id,
        session_id,
        state_dir,
        label,
        cwd,
        command,
        created_at_ms: now_ms(),
        supervisor_pid: None,
        child_pid: None,
        started_at_ms: None,
        log_path: directory.join("output.log"),
    };
    write_json(&directory.join("job.json"), &spec).map_err(io_error("write job specification"))?;
    Ok(spec)
}

pub fn reference(root: &Path, spec: &JobSpec) -> Result<JobReference, String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("resolve job root {}: {error}", root.display()))?;
    if !spec.log_path.starts_with(&root) {
        return Err(format!(
            "job log {} is outside job root {}",
            spec.log_path.display(),
            root.display()
        ));
    }
    Ok(JobReference {
        id: spec.id.clone(),
        root,
    })
}

pub fn discard_prepared(root: &Path, id: &str) {
    let Ok(directory) = checked_job_dir(root, id) else {
        return;
    };
    if directory.join("heartbeat").exists() || directory.join("result.json").exists() {
        return;
    }
    let Ok(spec) = read_json::<JobSpec>(&directory.join("job.json")) else {
        return;
    };
    if spec.supervisor_pid.is_none() && spec.child_pid.is_none() {
        let _ = fs::remove_dir_all(directory);
    }
}

pub fn spawn_supervisor(binary: &Path, root: &Path, id: &str) -> Result<u32, String> {
    let directory = checked_job_dir(root, id)?;
    // Hold the launch gate until we accept startup or stop the supervisor.
    // The launcher must never wait for the supervisor's fsync on timeout.
    let _gate = lock_startup(&directory)?;
    let mut command = Command::new(binary);
    command
        .arg("supervise")
        .arg("--job-path")
        .arg(&directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("start detached job supervisor: {error}"))?;
    wait_for_startup(
        &mut child,
        &directory,
        Instant::now() + SUPERVISOR_START_TIMEOUT,
    )
}

fn lock_startup(directory: &Path) -> Result<File, String> {
    crate::lock_exclusive(File::open(directory).map_err(io_error("open job directory"))?)
}

fn wait_for_startup(child: &mut Child, directory: &Path, deadline: Instant) -> Result<u32, String> {
    loop {
        // Check for a published result *after* observing a fast supervisor exit.
        let status = child.try_wait();
        if directory.join("heartbeat").exists() || directory.join("result.json").exists() {
            return Ok(child.id());
        }
        if let Some(status) = status.map_err(io_error("observe detached job supervisor startup"))? {
            return Err(format!(
                "detached job supervisor exited with {status} before acknowledging startup"
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "detached job supervisor did not acknowledge startup within {}",
                humantime::format_duration(SUPERVISOR_START_TIMEOUT)
            ));
        }
        thread::sleep(SUPERVISOR_START_CHECK_INTERVAL);
    }
}

pub fn supervise(directory: &Path) -> Result<(), String> {
    let result = supervise_inner(directory);
    if let Err(error) = &result {
        let _ = record_failure(directory, error);
    }
    result
}

fn supervise_inner(directory: &Path) -> Result<(), String> {
    let spec_path = directory.join("job.json");
    let mut spec: JobSpec = read_json(&spec_path).map_err(io_error("read job specification"))?;
    if spec.version != JOB_SPEC_VERSION || spec.command.is_empty() {
        return Err("invalid job specification".to_owned());
    }
    write_heartbeat(directory).map_err(io_error("write supervisor heartbeat"))?;
    // A late heartbeat cannot race a timeout into launching the command.
    drop(lock_startup(directory)?);
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&spec.log_path)
        .map_err(|error| format!("create job log {}: {error}", spec.log_path.display()))?;
    let error_output = output
        .try_clone()
        .map_err(|error| format!("clone job log handle: {error}"))?;
    let started_at_ms = now_ms();
    let mut child = Command::new(&spec.command[0])
        .args(&spec.command[1..])
        .current_dir(&spec.cwd)
        .env("OPEN_WAKE_JOB_ID", &spec.id)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output))
        .stderr(Stdio::from(error_output))
        .process_group(0)
        .spawn()
        .map_err(|error| format!("start job command: {error}"))?;
    spec.supervisor_pid = Some(std::process::id());
    spec.child_pid = Some(child.id());
    spec.started_at_ms = Some(started_at_ms);
    // After spawn, metadata failures must not abandon the child or hide its exit.
    let _ = write_json(&spec_path, &spec);

    let mut last_heartbeat = std::time::Instant::now();
    loop {
        if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
            let _ = write_heartbeat(directory);
            last_heartbeat = std::time::Instant::now();
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let completed_at_ms = now_ms();
                let result = JobResult {
                    version: 1,
                    completed_at_ms,
                    duration_ms: completed_at_ms.saturating_sub(started_at_ms),
                    exit_code: status.code(),
                    signal: status.signal(),
                    error: None,
                };
                write_json(&directory.join("result.json"), &result)
                    .map_err(io_error("write job result"))?;
                return Ok(());
            }
            Ok(None) => thread::sleep(CHILD_CHECK_INTERVAL),
            Err(error) => return Err(format!("observe job command: {error}")),
        }
    }
}

fn read_spec(directory: &Path, id: &str) -> Result<JobSpec, String> {
    if directory.is_symlink() {
        return Err("job directory cannot be a symbolic link".to_owned());
    }
    let spec: JobSpec =
        read_json(&directory.join("job.json")).map_err(io_error("read job specification"))?;
    if spec.version != JOB_SPEC_VERSION
        || spec.id != id
        || spec.command.is_empty()
        || !spec.state_dir.is_absolute()
    {
        return Err("invalid job specification".to_owned());
    }
    Ok(spec)
}

pub(crate) fn lock_initial_wait(
    reference: &JobReference,
    state_dir: &Path,
    session: &str,
) -> Result<File, String> {
    let lock = lock_history(&reference.root)?;
    let dir = checked_job_dir(&reference.root, &reference.id)?;
    let spec = read_spec(&dir, &reference.id)?;
    if spec.session_id != session
        || spec.state_dir != canonical_state_dir(state_dir)?
        || spec.log_path != dir.join("output.log")
        || !reference.root.is_absolute()
        || reference
            .root
            .canonicalize()
            .map_err(io_error("resolve job root"))?
            != reference.root
    {
        return Err(
            "initial job wait must use its recorded session, state directory and job root".into(),
        );
    }
    Ok(lock)
}

pub fn snapshot(root: &Path, id: &str) -> Result<JobSnapshot, String> {
    snapshot_at(root, id, now_ms)
}

fn snapshot_at(root: &Path, id: &str, clock: impl FnOnce() -> u64) -> Result<JobSnapshot, String> {
    let directory = checked_job_dir(root, id)?;
    let spec = read_spec(&directory, id)?;
    // A published result takes precedence over heartbeat loss or corruption.
    let heartbeat = read_heartbeat(&directory);
    let observed_at_ms = clock();
    let result = match read_json::<JobResult>(&directory.join("result.json")) {
        Ok(result) => Some(result),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("read job result: {error}")),
    };
    let (state, heartbeat_at_ms) = if let Some(result) = &result {
        let state = match result.outcome()? {
            JobOutcome::Unknown => JobState::SupervisorFailed,
            _ => JobState::Completed,
        };
        (state, heartbeat.ok().flatten())
    } else {
        let heartbeat_at_ms = heartbeat?;
        let last_observed = heartbeat_at_ms.unwrap_or(spec.created_at_ms);
        let state = if (heartbeat_at_ms.is_none() && spec.started_at_ms.is_some())
            || last_observed > observed_at_ms.saturating_add(duration_ms(HEARTBEAT_INTERVAL))
            || observed_at_ms.saturating_sub(last_observed) > duration_ms(STALE_AFTER)
        {
            JobState::Stale
        } else if heartbeat_at_ms.is_some() {
            JobState::Running
        } else {
            JobState::Starting
        };
        (state, heartbeat_at_ms)
    };
    Ok(JobSnapshot {
        id: spec.id,
        state_dir: spec.state_dir,
        label: spec.label,
        state,
        supervisor_pid: spec.supervisor_pid,
        child_pid: spec.child_pid,
        created_at_ms: spec.created_at_ms,
        started_at_ms: spec.started_at_ms,
        heartbeat_at_ms,
        result,
        log_path: spec.log_path,
    })
}

fn read_heartbeat(directory: &Path) -> Result<Option<u64>, String> {
    match fs::read_to_string(directory.join("heartbeat")) {
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|error| format!("parse job heartbeat: {error}")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read job heartbeat: {error}")),
    }
}

pub(crate) fn observe(reference: &JobReference) -> Result<Option<JobOutcome>, String> {
    let snapshot = snapshot(&reference.root, &reference.id)?;
    if snapshot.state == JobState::Stale {
        return Err("supervisor heartbeat lost".to_owned());
    }
    match snapshot.result {
        Some(result) => match &result.error {
            Some(error) => Err(format!("supervisor failed: {error}")),
            None => result.outcome().map(Some),
        },
        None => Ok(None),
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum JobEntry {
    Available(JobSnapshot),
    Unavailable {
        id: String,
        state: &'static str,
        error: String,
    },
}

pub fn list(root: &Path) -> Result<Vec<JobEntry>, String> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read job root {}: {error}", root.display())),
    };
    let mut jobs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("read job root entry: {error}"))?;
        if !entry
            .file_type()
            .map_err(|error| format!("inspect {}: {error}", entry.path().display()))?
            .is_dir()
        {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        jobs.push(match snapshot(root, &id) {
            Ok(job) => JobEntry::Available(job),
            Err(error) => JobEntry::Unavailable {
                id,
                state: "unavailable",
                error,
            },
        });
    }
    jobs.sort_by_key(|entry| match entry {
        JobEntry::Available(job) => job.created_at_ms,
        JobEntry::Unavailable { .. } => u64::MAX,
    });
    Ok(jobs)
}

pub fn log_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    let directory = checked_job_dir(root, id)?;
    let spec: JobSpec =
        read_json(&directory.join("job.json")).map_err(io_error("read job specification"))?;
    Ok(spec.log_path)
}

pub fn record_spawn_failure(root: &Path, id: &str, error: &str) {
    let _ = try_record_spawn_failure(root, id, error);
}

#[doc(hidden)]
pub fn try_record_spawn_failure(root: &Path, id: &str, error: &str) -> Result<(), String> {
    let directory = checked_job_dir(root, id)?;
    record_failure(&directory, error).map_err(io_error("record job spawn failure"))
}

fn record_failure(directory: &Path, error: &str) -> io::Result<()> {
    let spec: JobSpec = read_json(&directory.join("job.json"))?;
    let completed_at_ms = now_ms();
    let result = JobResult {
        version: 1,
        completed_at_ms,
        duration_ms: completed_at_ms.saturating_sub(spec.created_at_ms),
        exit_code: None,
        signal: None,
        error: Some(error.to_owned()),
    };
    write_json(&directory.join("result.json"), &result)
}

fn checked_job_dir(root: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(format!("invalid job id `{id}`"));
    }
    Ok(root.join(id))
}

fn write_heartbeat(directory: &Path) -> io::Result<()> {
    crate::state::write_private_bytes(
        &directory.join("heartbeat"),
        format!("{}\n", now_ms()).as_bytes(),
        "job",
    )
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    crate::state::write_private_json(path, value, "job")
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<T> {
    let file = File::open(path)?;
    serde_json::from_reader(file).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn new_job_id() -> String {
    let sequence = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("job-{}-{timestamp}-{sequence}", std::process::id())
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

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(new_job_id());
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_heartbeat_becomes_stale_without_claiming_completion() {
        let root = TestDir::new();
        let spec = prepare(
            &root.0,
            &root.0,
            "thread".to_owned(),
            Some("build".to_owned()),
            root.0.clone(),
            vec!["true".to_owned()],
        )
        .unwrap();
        let snapshot = snapshot_at(&root.0, &spec.id, || {
            spec.created_at_ms + duration_ms(STALE_AFTER) + 1
        })
        .unwrap();
        assert_eq!(snapshot.state, JobState::Stale);
        assert!(snapshot.result.is_none());
        assert!(snapshot.summary().contains("may still be running"));
    }

    #[test]
    fn job_ids_cannot_escape_the_job_root() {
        assert!(checked_job_dir(Path::new("/jobs"), "../job").is_err());
        assert!(checked_job_dir(Path::new("/jobs"), "job-123").is_ok());
    }

    #[test]
    fn unavailable_state_home_uses_job_fallback() {
        let root = TestDir::new();
        let unavailable = root.0.join("not-a-directory");
        fs::write(&unavailable, b"").unwrap();
        let fallback = root.0.join("fallback/jobs");
        let preferred = unavailable.join("open-wake/jobs");

        assert_eq!(choose_job_root(Some(preferred), fallback.clone()), fallback);
    }

    #[test]
    fn published_result_wins_over_supervisor_exit() {
        let root = TestDir::new();
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        fs::write(root.0.join("result.json"), "{}").unwrap();
        assert_eq!(
            wait_for_startup(
                &mut child,
                &root.0,
                Instant::now() + SUPERVISOR_START_TIMEOUT
            )
            .unwrap(),
            child.id()
        );
    }

    #[test]
    fn acknowledged_supervisor_survives_startup_deadline() {
        let root = TestDir::new();
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        write_heartbeat(&root.0).unwrap();
        assert_eq!(
            wait_for_startup(&mut child, &root.0, Instant::now()).unwrap(),
            child.id()
        );
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn unconfirmed_supervisor_is_reaped_on_timeout() {
        let root = TestDir::new();
        let _gate = lock_startup(&root.0).unwrap();
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let error = wait_for_startup(&mut child, &root.0, Instant::now()).unwrap_err();
        assert!(error.contains("did not acknowledge"));
        assert_eq!(
            child.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
    }

    #[test]
    fn failed_heartbeat_refresh_preserves_command_exit() {
        let root = TestDir::new();
        let spec = prepare(
            &root.0,
            &root.0,
            "thread".to_owned(),
            None,
            root.0.clone(),
            vec![
                "sh".into(),
                "-c".into(),
                r#"cd "$OPEN_WAKE_JOB_ID" && rm heartbeat && mkdir heartbeat && sleep 2 && exit 7"#
                    .into(),
            ],
        )
        .unwrap();
        supervise(&root.0.join(&spec.id)).unwrap();
        let snapshot = snapshot(&root.0, &spec.id).unwrap();
        assert_eq!(snapshot.state, JobState::Completed);
        assert_eq!(snapshot.result.unwrap().exit_code, Some(7));
    }

    #[test]
    fn launcher_rejects_a_supervisor_without_startup_acknowledgement() {
        let root = TestDir::new();
        let spec = prepare(
            &root.0,
            &root.0,
            "thread".to_owned(),
            Some("build".to_owned()),
            root.0.clone(),
            vec!["true".to_owned()],
        )
        .unwrap();

        let error = spawn_supervisor(Path::new("false"), &root.0, &spec.id).unwrap_err();

        assert!(error.contains("before acknowledging startup"), "{error}");
        assert!(!root.0.join(&spec.id).join("heartbeat").exists());
    }
}

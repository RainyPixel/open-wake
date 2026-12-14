use open_wake::job;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "open-wake-history-{}-{stamp}-{}",
            std::process::id(),
            thread::current().name().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_open-wake"));
        command
            .current_dir(&self.0)
            .env("OPEN_WAKE_STATE_DIR", self.0.join("state"))
            .env("OPEN_WAKE_JOB_DIR", self.0.join("jobs"))
            .env("CODEX_THREAD_ID", "source")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        parse(self.cli(args).output().unwrap())
    }

    fn start(&self) -> String {
        let start = self.json(&[
            "run", "--label", "cleanup", "--json", "--", "sh", "-c",
            "echo start >> starts; i=0; until test -f release; do i=$((i+1)); test \"$i\" -lt 200 || exit 99; sleep .05; done; exit 42",
        ]);
        until(|| self.0.join("starts").exists());
        start["job_id"].as_str().unwrap().to_owned()
    }

    fn finish(&self, id: &str) {
        fs::write(self.0.join("release"), b"").unwrap();
        until(|| self.0.join("jobs").join(id).join("result.json").exists());
        assert_eq!(
            fs::read_to_string(self.0.join("starts")).unwrap(),
            "start\n"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for fixture");
        thread::sleep(Duration::from_millis(10));
    }
}

fn parse(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn jobs_and_concurrent_attachments_reuse_one_command_and_one_wait_per_session() {
    let fixture = Fixture::new();
    assert_eq!(fixture.json(&["jobs", "--json"]), json!([]));
    let id = fixture.start();
    let active = fixture.json(&["jobs", "--active", "--json"]);
    assert_eq!(active[0]["id"], id);
    assert_eq!(active[0]["label"], "cleanup");
    assert_eq!(
        active[0]["state_dir"],
        json!(fixture.0.join("state").canonicalize().unwrap())
    );
    assert!(active[0].get("command").is_none());
    let original = fixture.json(&["cancel", "--json"]);
    let attach = || {
        fixture
            .cli(&[
                "attach",
                &id,
                "--timeout",
                "3m",
                "--checkpoint-every",
                "1m",
                "--json",
            ])
            .spawn()
            .unwrap()
    };
    let first = attach();
    let second = attach();
    let first = parse(first.wait_with_output().unwrap());
    let second = parse(second.wait_with_output().unwrap());
    assert_eq!(first["condition_id"], second["condition_id"]);
    assert_ne!(first["condition_id"], original["id"]);
    let mut actions = [&first["action"], &second["action"]].map(|action| action.as_str().unwrap());
    actions.sort();
    assert_eq!(actions, ["already_active", "armed"]);
    let again = fixture.json(&["attach", &id, "--json", "--timeout", "4m"]);
    assert_eq!(again["condition_id"], first["condition_id"]);
    assert_eq!(again["timeout_ms"], 180000);
    assert_eq!(again["checkpoint_every_ms"], 60000);
    let other = fixture.json(&["attach", &id, "--thread", "other", "--json"]);
    assert_eq!(other["action"], "armed");
    assert_ne!(other["condition_id"], first["condition_id"]);
    fixture.finish(&id);
    let ready = fixture.json(&["attach", &id, "--thread", "third", "--json"]);
    assert_eq!(ready["action"], "completed");
    assert_eq!(ready["job_status"]["result"]["exit_code"], 42);
    assert!(
        fixture
            .json(&["status", "--thread", "third", "--json"])
            .is_null()
    );
    let same = fixture.json(&["attach", &id, "--json"]);
    assert_eq!(same["action"], "completed");
    assert_eq!(same["condition_id"], first["condition_id"]);
    assert_eq!(fixture.json(&["jobs", "--active", "--json"]), json!([]));
}

#[test]
fn attach_checks_the_original_runtime_and_never_replaces_an_unrelated_wait() {
    let fixture = Fixture::new();
    let id = fixture.start();
    symlink(fixture.0.join("state"), fixture.0.join("alias")).unwrap();
    let same = fixture.json(&["attach", &id, "--state-dir", "alias", "--json"]);
    assert_eq!(same["action"], "already_active");
    let wrong = fixture
        .cli(&["attach", &id, "--state-dir", "other"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("original state directory"));
    assert!(!fixture.0.join("other/source.json").exists());
    let original = fixture
        .cli(&["arm", "--thread", "busy", "--", "true"])
        .output()
        .unwrap();
    assert!(original.status.success());
    let before = fixture.json(&["status", "--thread", "busy", "--json"]);
    let rejected = fixture
        .cli(&["attach", &id, "--thread", "busy"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("already active"));
    fixture.finish(&id);
    let known = fixture.json(&["attach", &id, "--thread", "busy", "--json"]);
    assert_eq!(known["action"], "completed");
    assert!(known.get("condition_id").is_none());
    assert_eq!(
        fixture.json(&["status", "--thread", "busy", "--json"]),
        before
    );
}

#[test]
fn attachment_excludes_gc_and_rechecks_after_waiting_for_the_session_lock() {
    let fixture = Fixture::new();
    let id = fixture.start();
    let session = File::create(fixture.0.join("state/.other.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(session.as_raw_fd(), libc::LOCK_EX) },
        0
    );
    let root = File::open(fixture.0.join("jobs")).unwrap();
    let attach = fixture
        .cli(&["attach", &id, "--thread", "other", "--json"])
        .spawn()
        .unwrap();
    until(|| {
        if unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            assert_eq!(unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_UN) }, 0);
            false
        } else {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            true
        }
    });
    fixture.finish(&id);
    drop(session);
    let report = parse(attach.wait_with_output().unwrap());
    assert_eq!(report["action"], "completed");
    assert!(!fixture.0.join("state/other.json").exists());
}

#[test]
fn unavailable_history_does_not_hide_other_jobs_or_arm_uncertain_outcomes() {
    let fixture = Fixture::new();
    let jobs = fixture.0.join("jobs");
    let state = fixture.0.join("state");
    let prepare = || {
        job::prepare(
            &jobs,
            &state,
            "source".into(),
            None,
            fixture.0.clone(),
            vec!["true".into()],
        )
        .unwrap()
    };
    let stale = prepare();
    fs::write(jobs.join(&stale.id).join("heartbeat"), b"0").unwrap();
    let failed = prepare();
    job::try_record_spawn_failure(&jobs, &failed.id, "startup failed").unwrap();
    fs::create_dir(jobs.join("job-broken")).unwrap();
    let rows = fixture.json(&["jobs", "--json"]);
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(rows[2]["id"], "job-broken");
    assert_eq!(rows[2]["state"], "unavailable");
    let active = fixture
        .cli(&["jobs", "--active", "--json"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&active.stderr).contains("job-broken"));
    assert_eq!(parse(active), json!([]));
    for id in [&stale.id, &failed.id] {
        let output = fixture.cli(&["attach", id, "--json"]).output().unwrap();
        assert!(!output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["action"], "unknown");
    }
    assert!(fixture.json(&["status", "--json"]).is_null());
}

#[test]
fn an_expired_runtime_and_a_timed_out_wait_can_rejoin_the_same_live_job() {
    let fixture = Fixture::new();
    let id = fixture.start();
    let state = fixture.0.join("state");
    fs::remove_dir_all(&state).unwrap();
    let event = open_wake::StopHookInput {
        hook_event_name: "Stop".into(),
        session_id: "source".into(),
        turn_id: None,
    };
    let deliver = || {
        let wake = open_wake::handle_stop_hook(&state, &event).unwrap();
        assert!(open_wake::acknowledge_hook_delivery(&state, &event).unwrap());
        open_wake::hook_output(wake)
    };
    let first = fixture.json(&["attach", &id, "--timeout", "100ms", "--json"]);
    assert_eq!(first["action"], "armed");
    assert_eq!(deliver()["decision"], "block");
    assert_eq!(fixture.json(&["status", "--json"])["status"], "timed_out");
    let next = fixture.json(&["attach", &id, "--json"]);
    assert_eq!(next["action"], "armed");
    assert_ne!(first["condition_id"], next["condition_id"]);
    fixture.finish(&id);
    assert!(
        deliver()["reason"]
            .as_str()
            .unwrap()
            .contains("exit code 42")
    );
    let status = fixture.json(&["status", "--json"]);
    assert_eq!(status["status"], "succeeded");
    assert_eq!(status["job_outcome"], json!({"exit_code":42}));
}

#[test]
fn an_unconfirmed_job_cannot_gain_an_observer_before_launch() {
    let fixture = Fixture::new();
    let jobs = fixture.0.join("jobs");
    let state = fixture.0.join("state");
    let spec = job::prepare(
        &jobs,
        &state,
        "source".into(),
        None,
        fixture.0.clone(),
        vec!["true".into()],
    )
    .unwrap();
    let pending = fixture
        .cli(&["attach", &spec.id, "--thread", "other"])
        .output()
        .unwrap();
    assert!(!pending.status.success());
    assert!(String::from_utf8_lossy(&pending.stderr).contains("startup is unconfirmed"));
    let request = open_wake::ArmRequest {
        session_id: spec.session_id.clone(),
        label: None,
        cwd: fixture.0.clone(),
        command: vec![],
        poll_every: Duration::from_secs(1),
        check_timeout: Duration::ZERO,
        checkpoint_every: None,
        timeout: Duration::from_secs(30),
        job: Some(job::reference(&jobs, &spec).unwrap()),
    };
    assert!(open_wake::arm(&fixture.0.join("other-state"), request).is_err());
    job::discard_prepared(&jobs, &spec.id);
    assert!(
        fixture
            .json(&["status", "--thread", "other", "--json"])
            .is_null()
    );
}

#[test]
fn job_directory_links_cannot_redirect_an_attachment_to_another_history() {
    let fixture = Fixture::new();
    let id = fixture.start();
    let other = fixture.0.join("other-jobs");
    fs::create_dir(&other).unwrap();
    symlink(fixture.0.join("jobs").join(&id), other.join(&id)).unwrap();
    let result = fixture
        .cli(&[
            "attach",
            &id,
            "--thread",
            "other",
            "--job-dir",
            "other-jobs",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        fixture
            .json(&["status", "--thread", "other", "--json"])
            .is_null()
    );
    fixture.finish(&id);
}

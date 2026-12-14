use open_wake::{
    ArmRequest, ConditionStatus, DeliveryStatus, HookResult, StopHookInput, WatcherState,
    acknowledge_hook_delivery, arm, cancel, cancel_if_current, deliver_hook_notification,
    handle_stop_hook, inspect_condition, status,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod common;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "open-wake-test-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn input(session_id: &str) -> StopHookInput {
    input_for_turn(session_id, "test-turn")
}

fn input_for_turn(session_id: &str, turn_id: &str) -> StopHookInput {
    StopHookInput {
        session_id: session_id.to_owned(),
        turn_id: Some(turn_id.to_owned()),
        hook_event_name: "Stop".to_owned(),
    }
}

fn delivered_stop_hook(state: &Path, session_id: &str) -> HookResult {
    let input = input(session_id);
    let result = handle_stop_hook(state, &input).unwrap();
    if matches!(result, HookResult::Continue(_)) {
        assert!(acknowledge_hook_delivery(state, &input).unwrap());
    }
    result
}

fn request(cwd: &Path, session_id: &str, command: Vec<String>) -> ArmRequest {
    ArmRequest {
        session_id: session_id.to_owned(),
        label: Some("integration check".to_owned()),
        cwd: cwd.to_owned(),
        command,
        timeout: Duration::from_secs(2),
        poll_every: Duration::from_millis(50),
        check_timeout: Duration::from_secs(1),
        checkpoint_every: None,
        job: None,
    }
}

fn set_record_status(state: &Path, session_id: &str, status: &str) {
    let path = state.join(format!("{session_id}.json"));
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["status"] = status.into();
    fs::write(path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

fn force_checkpoint_near_deadline(state: &Path, session_id: &str, remaining_ms: u64) {
    let path = state.join(format!("{session_id}.json"));
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let timeout_ms = record["timeout_ms"].as_u64().unwrap();
    assert!(remaining_ms < timeout_ms);
    let observed_at_ms = crate_now_ms();
    record["created_at_ms"] = observed_at_ms
        .saturating_sub(timeout_ms.saturating_sub(remaining_ms))
        .into();
    record["next_checkpoint_at_ms"] = observed_at_ms.saturating_sub(1).into();
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

fn make_hook_owner_stale(state: &Path, session_id: &str, condition_id: &str, attempts: u64) {
    let path = state.join(format!("{session_id}.json"));
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["status"] = "waiting".into();
    record["attempts"] = attempts.into();
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let lease_path = state.join(format!(".{session_id}.owner.json"));
    let heartbeat = crate_now_ms().saturating_sub(30_000);
    let lease = serde_json::json!({
        "version": 2,
        "phase": "checking",
        "started_at_ms": 1,
        "phase_at_ms": 1,
        "parent_pid": 1,
        "process_group_id": 1,
        "condition_id": condition_id,
        "owner_id": "interrupted-hook",
        "pid": 999999,
        "heartbeat_at_ms": heartbeat
    });
    fs::write(&lease_path, serde_json::to_vec_pretty(&lease).unwrap()).unwrap();
    fs::write(
        state.join(format!(
            "{session_id}.{condition_id}.interrupted-hook.last-check.log"
        )),
        "stale output",
    )
    .unwrap();
}

fn crate_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap()
}

#[test]
fn checkpoint_wakes_without_resolving_or_restarting_the_condition() {
    let state = TestDir::new();
    let ready = state.as_ref().join("ready");
    let attempts = state.as_ref().join("attempts");
    let mut request = request(
        state.as_ref(),
        "thread-checkpoint",
        vec![
            "sh".into(),
            "-c".into(),
            format!(
                "printf x >>'{}'; test -e '{}'",
                attempts.display(),
                ready.display()
            ),
        ],
    );
    request.timeout = Duration::from_secs(120);
    request.checkpoint_every = Some(Duration::from_secs(60));
    arm(state.as_ref(), request).unwrap();
    common::force_checkpoint_now(state.as_ref(), "thread-checkpoint");

    let HookResult::Continue(reason) = delivered_stop_hook(state.as_ref(), "thread-checkpoint")
    else {
        panic!("expected checkpoint continuation");
    };
    assert!(reason.contains("progress checkpoint 1"));
    let condition = status(state.as_ref(), "thread-checkpoint")
        .unwrap()
        .unwrap();
    assert_eq!(condition.status, ConditionStatus::Armed);
    assert_eq!(condition.checkpoints, 1);

    fs::write(&ready, b"").unwrap();
    let HookResult::Continue(reason) = delivered_stop_hook(state.as_ref(), "thread-checkpoint")
    else {
        panic!("expected completion continuation");
    };
    assert!(reason.contains("condition met"));
    assert_eq!(
        status(state.as_ref(), "thread-checkpoint")
            .unwrap()
            .unwrap()
            .status,
        ConditionStatus::Succeeded
    );
    assert!(fs::read_to_string(attempts).unwrap().len() >= 2);
}

#[test]
fn successful_predicate_becomes_one_continuation() {
    let state = TestDir::new();
    arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-success",
            vec!["sh".into(), "-c".into(), "printf ready".into()],
        ),
    )
    .unwrap();

    let result = delivered_stop_hook(state.as_ref(), "thread-success");
    let HookResult::Continue(reason) = result else {
        panic!("expected continuation");
    };
    assert!(reason.contains("condition met"));
    assert!(reason.contains("ready"));
    assert!(reason.contains("Last exit code: 0."));
    assert!(!reason.contains("Some(0)"));

    let condition = status(state.as_ref(), "thread-success").unwrap().unwrap();
    assert_eq!(condition.status, ConditionStatus::Succeeded);
    assert_eq!(condition.attempts, 1);
    assert_eq!(
        handle_stop_hook(state.as_ref(), &input("thread-success")).unwrap(),
        HookResult::Noop
    );
}

#[test]
fn false_predicate_continues_at_deadline_with_last_result() {
    let state = TestDir::new();
    let mut request = request(
        state.as_ref(),
        "thread-timeout",
        vec!["sh".into(), "-c".into(), "printf not-yet; exit 1".into()],
    );
    request.timeout = Duration::from_secs(2);
    arm(state.as_ref(), request).unwrap();

    let result = delivered_stop_hook(state.as_ref(), "thread-timeout");
    let HookResult::Continue(reason) = result else {
        panic!("expected deadline continuation");
    };
    assert!(reason.contains("deadline reached"));
    assert!(reason.contains("not-yet"));

    let condition = status(state.as_ref(), "thread-timeout").unwrap().unwrap();
    assert_eq!(condition.status, ConditionStatus::TimedOut);
    assert!(condition.attempts >= 1);
}

#[test]
fn cancellation_is_terminal_without_a_stop_hook_and_allows_rearming() {
    let state = TestDir::new();
    let cancelled = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-cancel",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    )
    .unwrap();
    let condition = cancel(state.as_ref(), "thread-cancel").unwrap();

    assert_eq!(condition.status, ConditionStatus::Cancelled);
    assert!(condition.resolved_at_ms.is_some());
    let repeated = cancel(state.as_ref(), "thread-cancel").unwrap();
    assert_eq!(repeated.id, condition.id);
    assert_eq!(repeated.resolved_at_ms, condition.resolved_at_ms);
    assert_eq!(
        handle_stop_hook(state.as_ref(), &input("thread-cancel")).unwrap(),
        HookResult::Noop
    );

    let replacement = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-cancel",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    )
    .unwrap();
    assert_ne!(replacement.id, cancelled.id);
    assert_eq!(replacement.status, ConditionStatus::Armed);
}

#[test]
fn rearming_removes_a_stale_owner_from_the_previous_condition() {
    let state = TestDir::new();
    let original = arm(
        state.as_ref(),
        request(state.as_ref(), "thread-rearm-owner", vec!["true".into()]),
    )
    .unwrap();
    cancel(state.as_ref(), "thread-rearm-owner").unwrap();
    let owner_path = state.as_ref().join(".thread-rearm-owner.owner.json");
    fs::write(
        &owner_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 2,
        "phase": "checking",
        "started_at_ms": 1,
        "phase_at_ms": 1,
        "parent_pid": 1,
        "process_group_id": 1,
            "condition_id": original.id,
            "owner_id": "old-owner",
            "pid": 999_999,
            "heartbeat_at_ms": 0
        }))
        .unwrap(),
    )
    .unwrap();

    arm(
        state.as_ref(),
        request(state.as_ref(), "thread-rearm-owner", vec!["true".into()]),
    )
    .unwrap();
    assert!(!owner_path.exists());
}

#[test]
fn stale_hook_cannot_overwrite_a_rearmed_condition() {
    let state = TestDir::new();
    let state_path = state.as_ref().to_owned();
    let started = state.as_ref().join("started");
    arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-rearm",
            vec![
                "sh".into(),
                "-c".into(),
                format!("touch '{}'; sleep 0.3", started.display()),
            ],
        ),
    )
    .unwrap();

    let hook =
        thread::spawn(move || handle_stop_hook(&state_path, &input("thread-rearm")).unwrap());
    let started_deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() && Instant::now() < started_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists());

    cancel(state.as_ref(), "thread-rearm").unwrap();
    let replacement = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-rearm",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    );
    let hook_result = hook.join().unwrap();

    let replacement = replacement.expect("cancellation should release the session immediately");
    assert_eq!(hook_result, HookResult::Noop);
    let current = status(state.as_ref(), "thread-rearm").unwrap().unwrap();
    assert_eq!(current.id, replacement.id);
    assert_eq!(current.status, ConditionStatus::Armed);
    assert_eq!(current.attempts, 0);
}

#[test]
fn stale_launcher_cannot_cancel_a_rearmed_condition() {
    let state = TestDir::new();
    let original = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-launcher-race",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    )
    .unwrap();
    cancel(state.as_ref(), "thread-launcher-race").unwrap();
    let replacement = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-launcher-race",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    )
    .unwrap();

    assert!(
        cancel_if_current(state.as_ref(), "thread-launcher-race", &original.id,)
            .unwrap()
            .is_none()
    );
    let current = status(state.as_ref(), "thread-launcher-race")
        .unwrap()
        .unwrap();
    assert_eq!(current.id, replacement.id);
    assert_eq!(current.status, ConditionStatus::Armed);
}

#[test]
fn a_second_hook_cannot_observe_the_same_condition_concurrently() {
    let state = TestDir::new();
    let state_path = state.as_ref().to_owned();
    let started = state.as_ref().join("started");
    arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-single-waiter",
            vec![
                "sh".into(),
                "-c".into(),
                format!("touch '{}'; sleep 0.3; exit 1", started.display()),
            ],
        ),
    )
    .unwrap();

    let first = thread::spawn(move || {
        handle_stop_hook(&state_path, &input("thread-single-waiter")).unwrap()
    });
    let started_deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() && Instant::now() < started_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists());

    let duplicate = handle_stop_hook(state.as_ref(), &input("thread-single-waiter")).unwrap();
    assert_eq!(duplicate, HookResult::Noop);

    cancel(state.as_ref(), "thread-single-waiter").unwrap();
    assert_eq!(first.join().unwrap(), HookResult::Noop);
}

#[test]
fn an_interrupted_hook_is_recovered_by_the_next_stop_hook() {
    let state = TestDir::new();
    let ready = state.as_ref().join("recovery-ready");
    let armed = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-hook-recovery",
            vec![
                "sh".into(),
                "-c".into(),
                format!("test -e '{}'", ready.display()),
            ],
        ),
    )
    .unwrap();
    make_hook_owner_stale(state.as_ref(), "thread-hook-recovery", &armed.id, 7);

    let snapshot = inspect_condition(state.as_ref(), "thread-hook-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.watcher.state, WatcherState::Stale);

    fs::write(&ready, b"").unwrap();
    let HookResult::Continue(reason) = delivered_stop_hook(state.as_ref(), "thread-hook-recovery")
    else {
        panic!("expected the next Stop hook to recover the condition");
    };
    assert!(reason.contains("condition met"));

    let recovered = status(state.as_ref(), "thread-hook-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(recovered.id, armed.id);
    assert_eq!(recovered.status, ConditionStatus::Succeeded);
    assert_eq!(recovered.attempts, 8);
    assert!(
        !state
            .as_ref()
            .join(format!(
                "thread-hook-recovery.{}.interrupted-hook.last-check.log",
                armed.id
            ))
            .exists()
    );
    assert!(
        !state
            .as_ref()
            .join(".thread-hook-recovery.owner.json")
            .exists()
    );
}

#[test]
fn a_terminal_notification_is_retried_after_pre_delivery_interruption() {
    let state = TestDir::new();
    let attempts = state.as_ref().join("attempts");
    let armed = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-delivery-recovery",
            vec![
                "sh".into(),
                "-c".into(),
                format!("printf x >>'{}'; exit 0", attempts.display()),
            ],
        ),
    )
    .unwrap();

    let first_input = input_for_turn("thread-delivery-recovery", "interrupted-turn");
    let HookResult::Continue(first_reason) =
        handle_stop_hook(state.as_ref(), &first_input).unwrap()
    else {
        panic!("expected a pending terminal notification");
    };
    let pending = status(state.as_ref(), "thread-delivery-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(pending.status, ConditionStatus::Waiting);
    assert_eq!(
        pending.pending_notification.as_ref().unwrap().kind,
        open_wake::NotificationKind::Succeeded
    );
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");
    let delivery_error = deliver_hook_notification(state.as_ref(), &first_input, || {
        Err("simulated broken output pipe".to_owned())
    })
    .unwrap_err();
    assert!(delivery_error.contains("simulated broken output pipe"));
    assert!(
        status(state.as_ref(), "thread-delivery-recovery")
            .unwrap()
            .unwrap()
            .pending_notification
            .is_some()
    );

    make_hook_owner_stale(
        state.as_ref(),
        "thread-delivery-recovery",
        &armed.id,
        pending.attempts,
    );
    let recovered_input = input_for_turn("thread-delivery-recovery", "recovery-turn");
    let HookResult::Continue(recovered_reason) =
        handle_stop_hook(state.as_ref(), &recovered_input).unwrap()
    else {
        panic!("expected the pending notification to be retried");
    };
    assert_eq!(recovered_reason, first_reason);
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");

    let mut obsolete_output_written = false;
    assert_eq!(
        deliver_hook_notification(state.as_ref(), &first_input, || {
            obsolete_output_written = true;
            Ok(())
        })
        .unwrap(),
        DeliveryStatus::Superseded
    );
    assert!(!obsolete_output_written);
    assert!(
        status(state.as_ref(), "thread-delivery-recovery")
            .unwrap()
            .unwrap()
            .pending_notification
            .is_some()
    );
    assert!(acknowledge_hook_delivery(state.as_ref(), &recovered_input).unwrap());

    let delivered = status(state.as_ref(), "thread-delivery-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(delivered.status, ConditionStatus::Succeeded);
    assert!(delivered.pending_notification.is_none());
}

#[test]
fn a_checkpoint_is_retried_before_rearming_the_condition() {
    let state = TestDir::new();
    let attempts = state.as_ref().join("checkpoint-attempts");
    let mut request = request(
        state.as_ref(),
        "thread-checkpoint-delivery-recovery",
        vec![
            "sh".into(),
            "-c".into(),
            format!("printf x >>'{}'; exit 1", attempts.display()),
        ],
    );
    request.timeout = Duration::from_secs(120);
    request.checkpoint_every = Some(Duration::from_secs(60));
    let armed = arm(state.as_ref(), request).unwrap();
    common::force_checkpoint_now(state.as_ref(), "thread-checkpoint-delivery-recovery");

    let first_input = input_for_turn(
        "thread-checkpoint-delivery-recovery",
        "interrupted-checkpoint-turn",
    );
    let HookResult::Continue(first_reason) =
        handle_stop_hook(state.as_ref(), &first_input).unwrap()
    else {
        panic!("expected a pending checkpoint");
    };
    assert!(first_reason.contains("progress checkpoint 1"));
    let pending = status(state.as_ref(), "thread-checkpoint-delivery-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(pending.status, ConditionStatus::Waiting);
    assert_eq!(pending.attempts, 1);

    make_hook_owner_stale(
        state.as_ref(),
        "thread-checkpoint-delivery-recovery",
        &armed.id,
        pending.attempts,
    );
    let recovered_input = input_for_turn(
        "thread-checkpoint-delivery-recovery",
        "recovered-checkpoint-turn",
    );
    let HookResult::Continue(recovered_reason) =
        handle_stop_hook(state.as_ref(), &recovered_input).unwrap()
    else {
        panic!("expected the checkpoint to be retried");
    };
    assert_eq!(recovered_reason, first_reason);
    assert_eq!(fs::read_to_string(attempts).unwrap(), "x");
    assert!(acknowledge_hook_delivery(state.as_ref(), &recovered_input).unwrap());

    let rearmed = status(state.as_ref(), "thread-checkpoint-delivery-recovery")
        .unwrap()
        .unwrap();
    assert_eq!(rearmed.status, ConditionStatus::Armed);
    assert_eq!(rearmed.checkpoints, 1);
    assert!(rearmed.pending_notification.is_none());
    assert!(rearmed.next_checkpoint_at_ms.unwrap() > crate_now_ms());
}

#[test]
fn a_stale_checkpoint_near_deadline_is_retried_once_and_rearmed() {
    let state = TestDir::new();
    let mut request = request(
        state.as_ref(),
        "thread-checkpoint-near-deadline",
        vec!["sh".into(), "-c".into(), "exit 1".into()],
    );
    request.timeout = Duration::from_secs(120);
    request.checkpoint_every = Some(Duration::from_secs(60));
    let armed = arm(state.as_ref(), request).unwrap();
    force_checkpoint_near_deadline(state.as_ref(), "thread-checkpoint-near-deadline", 5_000);

    let first_input = input_for_turn("thread-checkpoint-near-deadline", "interrupted-turn");
    let HookResult::Continue(first_reason) =
        handle_stop_hook(state.as_ref(), &first_input).unwrap()
    else {
        panic!("expected a checkpoint continuation");
    };
    assert!(first_reason.contains("progress checkpoint 1"));
    let pending = status(state.as_ref(), "thread-checkpoint-near-deadline")
        .unwrap()
        .unwrap();
    make_hook_owner_stale(
        state.as_ref(),
        "thread-checkpoint-near-deadline",
        &armed.id,
        pending.attempts,
    );

    let recovered_input = input_for_turn("thread-checkpoint-near-deadline", "recovered-turn");
    let HookResult::Continue(recovered_reason) =
        handle_stop_hook(state.as_ref(), &recovered_input).unwrap()
    else {
        panic!("expected the checkpoint to be retried");
    };
    assert_eq!(recovered_reason, first_reason);
    assert!(acknowledge_hook_delivery(state.as_ref(), &recovered_input).unwrap());

    let rearmed = status(state.as_ref(), "thread-checkpoint-near-deadline")
        .unwrap()
        .unwrap();
    assert_eq!(rearmed.status, ConditionStatus::Armed);
    assert!(rearmed.pending_notification.is_none());
    assert_eq!(
        rearmed.next_checkpoint_at_ms,
        Some(rearmed.created_at_ms.saturating_add(rearmed.timeout_ms))
    );
}

#[test]
fn deadline_wins_when_a_check_crosses_a_checkpoint_and_the_deadline() {
    let state = TestDir::new();
    for exit_code in [0, 1] {
        let session_id = format!("thread-check-crosses-deadline-{exit_code}");
        let mut request = request(
            state.as_ref(),
            &session_id,
            vec![
                "sh".into(),
                "-c".into(),
                format!("sleep 2; exit {exit_code}"),
            ],
        );
        request.timeout = Duration::from_secs(120);
        request.checkpoint_every = Some(Duration::from_secs(60));
        arm(state.as_ref(), request).unwrap();
        force_checkpoint_near_deadline(state.as_ref(), &session_id, 750);

        let hook_input = input(&session_id);
        let HookResult::Continue(reason) = handle_stop_hook(state.as_ref(), &hook_input).unwrap()
        else {
            panic!("expected a terminal continuation");
        };
        assert!(reason.contains("deadline reached"));
        assert!(!reason.contains("progress checkpoint"));

        let pending = status(state.as_ref(), &session_id).unwrap().unwrap();
        assert_eq!(pending.attempts, 1);
        assert_eq!(pending.checkpoints, 0);
        assert_eq!(
            pending.pending_notification.as_ref().unwrap().kind,
            open_wake::NotificationKind::TimedOut
        );
        assert!(acknowledge_hook_delivery(state.as_ref(), &hook_input).unwrap());
        assert_eq!(
            status(state.as_ref(), &session_id).unwrap().unwrap().status,
            ConditionStatus::TimedOut
        );
    }
}

#[test]
fn recorded_job_failure_wins_when_the_hook_starts_after_the_deadline() {
    let state = TestDir::new();
    let job_root = state.as_ref().join("jobs");
    let spec = open_wake::job::prepare(
        &job_root,
        state.as_ref(),
        "thread-job-crosses-deadline".to_owned(),
        Some("recorded job".to_owned()),
        state.as_ref().to_owned(),
        vec!["true".to_owned()],
    )
    .unwrap();
    let reference = open_wake::job::reference(&job_root, &spec).unwrap();
    open_wake::job::try_record_spawn_failure(&job_root, &spec.id, "recorded result").unwrap();
    let mut request = request(state.as_ref(), "thread-job-crosses-deadline", vec![]);
    request.timeout = Duration::from_secs(120);
    request.checkpoint_every = Some(Duration::from_secs(60));
    request.job = Some(reference);
    request.check_timeout = Duration::ZERO;
    arm(state.as_ref(), request).unwrap();
    force_checkpoint_near_deadline(state.as_ref(), "thread-job-crosses-deadline", 0);

    let hook_input = input("thread-job-crosses-deadline");
    let HookResult::Continue(reason) = handle_stop_hook(state.as_ref(), &hook_input).unwrap()
    else {
        panic!("expected a terminal continuation");
    };
    assert!(reason.contains("outcome unknown"));
    assert!(reason.contains("recorded result"));
    assert!(!reason.contains("deadline reached"));
    assert!(acknowledge_hook_delivery(state.as_ref(), &hook_input).unwrap());
    assert_eq!(
        status(state.as_ref(), "thread-job-crosses-deadline")
            .unwrap()
            .unwrap()
            .status,
        ConditionStatus::Failed
    );
}

#[test]
fn cancellation_supersedes_a_pending_notification_before_output() {
    let state = TestDir::new();
    arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-cancel-delivery",
            vec!["true".into()],
        ),
    )
    .unwrap();
    let input = input("thread-cancel-delivery");
    assert!(matches!(
        handle_stop_hook(state.as_ref(), &input).unwrap(),
        HookResult::Continue(_)
    ));
    cancel(state.as_ref(), "thread-cancel-delivery").unwrap();

    let mut output_written = false;
    let delivery = deliver_hook_notification(state.as_ref(), &input, || {
        output_written = true;
        Ok(())
    })
    .unwrap();
    assert_eq!(delivery, DeliveryStatus::Superseded);
    assert!(!output_written);
    assert_eq!(
        status(state.as_ref(), "thread-cancel-delivery")
            .unwrap()
            .unwrap()
            .status,
        ConditionStatus::Cancelled
    );
}

#[test]
fn unsupported_condition_versions_fail_closed() {
    let state = TestDir::new();
    arm(
        state.as_ref(),
        request(state.as_ref(), "thread-future-state", vec!["true".into()]),
    )
    .unwrap();
    let path = state.as_ref().join("thread-future-state.json");
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record
        .as_object_mut()
        .unwrap()
        .remove("consecutive_check_timeouts");
    for version in [1, 2, 3, 5] {
        record["version"] = version.into();
        let bytes = serde_json::to_vec_pretty(&record).unwrap();
        fs::write(&path, &bytes).unwrap();
        let error = status(state.as_ref(), "thread-future-state").unwrap_err();
        assert!(error.contains("unsupported condition version"), "{error}");
        assert!(handle_stop_hook(state.as_ref(), &input("thread-future-state")).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn inspecting_a_missing_condition_does_not_create_state_files() {
    let state = TestDir::new();
    let snapshot = inspect_condition(state.as_ref(), "thread-missing").unwrap();
    assert!(snapshot.is_none());
    assert_eq!(fs::read_dir(state.as_ref()).unwrap().count(), 0);
}

#[test]
fn concurrent_arms_create_exactly_one_active_condition() {
    const CONTENDERS: usize = 8;

    let state = TestDir::new();
    let barrier = Arc::new(Barrier::new(CONTENDERS));
    let contenders = (0..CONTENDERS)
        .map(|_| {
            let state = state.as_ref().to_owned();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                arm(
                    &state,
                    request(
                        &state,
                        "thread-concurrent-arm",
                        vec!["sh".into(), "-c".into(), "exit 1".into()],
                    ),
                )
            })
        })
        .collect::<Vec<_>>();
    let results = contenders
        .into_iter()
        .map(|contender| contender.join().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .all(|error| error.contains("already active"))
    );
    assert_eq!(
        status(state.as_ref(), "thread-concurrent-arm")
            .unwrap()
            .unwrap()
            .status,
        ConditionStatus::Armed
    );
}

#[test]
fn only_armed_and_waiting_records_block_rearming() {
    let state = TestDir::new();
    for (index, status_name) in ["succeeded", "timed_out", "failed", "cancelled"]
        .into_iter()
        .enumerate()
    {
        let session = format!("terminal-{index}");
        arm(
            state.as_ref(),
            request(
                state.as_ref(),
                &session,
                vec!["sh".into(), "-c".into(), "exit 1".into()],
            ),
        )
        .unwrap();
        set_record_status(state.as_ref(), &session, status_name);
        assert!(
            arm(
                state.as_ref(),
                request(
                    state.as_ref(),
                    &session,
                    vec!["sh".into(), "-c".into(), "exit 1".into()],
                ),
            )
            .is_ok(),
            "{status_name} should be terminal"
        );
    }

    for status_name in ["armed", "waiting"] {
        let session = format!("active-{status_name}");
        arm(
            state.as_ref(),
            request(
                state.as_ref(),
                &session,
                vec!["sh".into(), "-c".into(), "exit 1".into()],
            ),
        )
        .unwrap();
        set_record_status(state.as_ref(), &session, status_name);
        assert!(
            arm(
                state.as_ref(),
                request(
                    state.as_ref(),
                    &session,
                    vec!["sh".into(), "-c".into(), "exit 1".into()],
                ),
            )
            .is_err(),
            "{status_name} should remain active"
        );
    }
}

#[test]
fn cancellation_does_not_replace_non_cancel_terminal_outcomes() {
    let state = TestDir::new();
    for status_name in ["succeeded", "timed_out", "failed"] {
        let session = format!("resolved-{}", status_name.replace('_', "-"));
        arm(
            state.as_ref(),
            request(
                state.as_ref(),
                &session,
                vec!["sh".into(), "-c".into(), "exit 1".into()],
            ),
        )
        .unwrap();
        set_record_status(state.as_ref(), &session, status_name);
        assert!(cancel(state.as_ref(), &session).is_err());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(state.as_ref().join(format!("{session}.json"))).unwrap()
            )
            .unwrap()["status"],
            status_name
        );
    }
}

#[test]
fn corrupt_condition_is_not_silently_replaced() {
    let state = TestDir::new();
    let record = state.as_ref().join("thread-corrupt.json");
    fs::write(&record, b"not-json\n").unwrap();

    let error = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-corrupt",
            vec!["sh".into(), "-c".into(), "exit 1".into()],
        ),
    )
    .unwrap_err();

    assert!(error.contains("read existing condition"));
    assert_eq!(fs::read(record).unwrap(), b"not-json\n");
}

#[test]
fn inconsistent_pending_checkpoint_is_rejected() {
    let state = TestDir::new();
    let armed = arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-invalid-pending-checkpoint",
            vec!["true".into()],
        ),
    )
    .unwrap();
    let record_path = state
        .as_ref()
        .join("thread-invalid-pending-checkpoint.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    record["status"] = "waiting".into();
    record["pending_notification"] = serde_json::json!({
        "kind": "checkpoint",
        "created_at_ms": armed.created_at_ms
    });
    fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let error = status(state.as_ref(), "thread-invalid-pending-checkpoint").unwrap_err();
    assert!(error.contains("pending checkpoint requires checkpoint state"));
}

#[test]
fn invalid_predicate_wakes_codex_with_the_error() {
    let state = TestDir::new();
    arm(
        state.as_ref(),
        request(
            state.as_ref(),
            "thread-error",
            vec!["definitely-not-a-real-open-wake-command".into()],
        ),
    )
    .unwrap();

    let result = delivered_stop_hook(state.as_ref(), "thread-error");
    let HookResult::Continue(reason) = result else {
        panic!("expected error continuation");
    };
    assert!(reason.contains("condition check failed"));
    assert!(reason.contains("No such file or directory"));
    assert_eq!(
        status(state.as_ref(), "thread-error")
            .unwrap()
            .unwrap()
            .status,
        ConditionStatus::Failed
    );
    assert!(fs::read_dir(state.as_ref()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".last-check.log")
    }));
}

#[test]
fn predicate_errors_and_signals_fail_without_retrying() {
    let state = TestDir::new();
    for (script, code) in [
        ("exit 2", Some(2)),
        ("exit 127", Some(127)),
        ("exit 255", Some(255)),
        ("kill -TERM $$", None),
    ] {
        let session = "thread-broken-check";
        let req = request(
            state.as_ref(),
            session,
            vec!["sh".into(), "-c".into(), format!("echo details; {script}")],
        );
        arm(state.as_ref(), req).unwrap();
        let HookResult::Continue(reason) = delivered_stop_hook(state.as_ref(), session) else {
            panic!("expected failed check");
        };
        let condition = status(state.as_ref(), session).unwrap().unwrap();
        assert_eq!(condition.status, ConditionStatus::Failed);
        assert_eq!(condition.attempts, 1);
        assert_eq!(condition.last_exit_code, code);
        assert!(reason.contains("details"));
        if code.is_none() {
            assert!(reason.contains("signal 15"));
        }
    }
}

#[test]
fn three_consecutive_check_timeouts_fail_even_across_a_checkpoint() {
    let state = TestDir::new();
    let session = "thread-three-timeouts";
    let mut req = request(
        state.as_ref(),
        session,
        vec![
            "sh".into(),
            "-c".into(),
            "printf '%08000d' 0; exec sleep 2".into(),
        ],
    );
    req.timeout = Duration::from_secs(120);
    req.check_timeout = Duration::from_millis(100);
    req.checkpoint_every = Some(Duration::from_secs(60));
    arm(state.as_ref(), req).unwrap();
    common::force_checkpoint_now(state.as_ref(), session);
    delivered_stop_hook(state.as_ref(), session);
    let rearmed = status(state.as_ref(), session).unwrap().unwrap();
    assert_eq!(rearmed.status, ConditionStatus::Armed);
    assert_eq!(rearmed.consecutive_check_timeouts, 1);
    let HookResult::Continue(reason) = delivered_stop_hook(state.as_ref(), session) else {
        panic!("expected timeout failure");
    };
    let failed = status(state.as_ref(), session).unwrap().unwrap();
    assert_eq!(failed.status, ConditionStatus::Failed);
    assert_eq!(failed.attempts, 3);
    assert_eq!(failed.consecutive_check_timeouts, 3);
    assert_eq!(failed.last_exit_code, None);
    assert!(reason.contains("3 consecutive"));
}

#[test]
fn a_pending_check_resets_the_timeout_streak() {
    let state = TestDir::new();
    let session = "thread-reset-timeout";
    let mut req = request(
        state.as_ref(),
        session,
        vec![
            "sh".into(),
            "-c".into(),
            "printf x >> attempts; case $(cat attempts) in xxx) exit 1;; xxxxxx) exit 0;; *) exec sleep 10;; esac".into(),
        ],
    );
    req.timeout = Duration::from_secs(5);
    req.check_timeout = Duration::from_millis(200);
    arm(state.as_ref(), req).unwrap();
    delivered_stop_hook(state.as_ref(), session);
    let condition = status(state.as_ref(), session).unwrap().unwrap();
    assert_eq!(condition.status, ConditionStatus::Succeeded);
    assert_eq!(condition.attempts, 6);
    assert_eq!(condition.consecutive_check_timeouts, 0);
}

#[test]
fn a_late_hook_does_not_launch_a_predicate() {
    let state = TestDir::new();
    let session = "thread-expired";
    let mut req = request(
        state.as_ref(),
        session,
        vec!["touch".into(), "extra".into()],
    );
    req.timeout = Duration::from_secs(120);
    req.checkpoint_every = Some(Duration::from_secs(60));
    arm(state.as_ref(), req).unwrap();
    force_checkpoint_near_deadline(state.as_ref(), session, 0);
    delivered_stop_hook(state.as_ref(), session);
    let condition = status(state.as_ref(), session).unwrap().unwrap();
    assert_eq!(condition.status, ConditionStatus::TimedOut);
    assert_eq!(condition.attempts, 0);
    assert!(!state.as_ref().join("extra").exists());
}

#[test]
fn cancellation_interrupts_long_polls_and_in_flight_predicates_silently() {
    let state = TestDir::new();
    for (session, script, phase) in [
        ("thread-poll", "exit 1", open_wake::HookPhase::Sleeping),
        (
            "thread-check",
            "echo $$ > pid; exec sleep 10",
            open_wake::HookPhase::Checking,
        ),
    ] {
        let mut req = request(
            state.as_ref(),
            session,
            vec!["sh".into(), "-c".into(), script.into()],
        );
        req.timeout = Duration::from_secs(10);
        req.poll_every = req.timeout;
        req.check_timeout = req.timeout;
        arm(state.as_ref(), req).unwrap();
        let dir = state.as_ref().to_owned();
        let hook = thread::spawn(move || handle_stop_hook(&dir, &input(session)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let watcher = inspect_condition(state.as_ref(), session)
                .unwrap()
                .unwrap()
                .watcher;
            if watcher.phase == Some(phase) && watcher.heartbeat_at_ms > watcher.phase_at_ms {
                assert_eq!(watcher.state, WatcherState::Alive);
                break;
            }
            assert!(Instant::now() < deadline, "missing heartbeat in {phase:?}");
            thread::sleep(Duration::from_millis(20));
        }
        let start = Instant::now();
        cancel(state.as_ref(), session).unwrap();
        assert_eq!(hook.join().unwrap(), HookResult::Noop);
        assert!(start.elapsed() < Duration::from_secs(3));
        let cancelled = status(state.as_ref(), session).unwrap().unwrap();
        assert_eq!(cancelled.status, ConditionStatus::Cancelled);
        assert!(cancelled.pending_notification.is_none());
        if phase == open_wake::HookPhase::Checking {
            let pid = fs::read_to_string(state.as_ref().join("pid"))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
    }
}

#[test]
fn check_timeout_kills_the_entire_predicate_process_group() {
    let state = TestDir::new();
    let first_check = state.as_ref().join("first-check");
    let child_pid = state.as_ref().join("child-pid");
    let mut request = request(
        state.as_ref(),
        "thread-process-group",
        vec![
            "sh".into(),
            "-c".into(),
            format!(
                "if test -e '{}'; then exit 0; fi; : >'{}'; sleep 60 & printf '%s\\n' \"$!\" >'{}'; wait",
                first_check.display(),
                first_check.display(),
                child_pid.display()
            ),
        ],
    );
    request.timeout = Duration::from_secs(3);
    request.check_timeout = Duration::from_millis(200);
    arm(state.as_ref(), request).unwrap();

    let result = delivered_stop_hook(state.as_ref(), "thread-process-group");
    assert!(matches!(result, HookResult::Continue(_)));
    let condition = status(state.as_ref(), "thread-process-group")
        .unwrap()
        .unwrap();
    assert_eq!(condition.status, ConditionStatus::Succeeded);
    assert_eq!(condition.attempts, 2);

    let child_pid = fs::read_to_string(child_pid)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let result = unsafe { libc::kill(child_pid, 0) };
        if result == -1 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a child process survived the predicate timeout"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_whole_message_is_bounded_and_keeps_signal_and_utf8_tail() {
    let dir = TestDir::new();
    let script = "printf '%08000d' 0; printf '🪵fin'; kill -TERM $$";
    let mut req = request(
        dir.as_ref(),
        "bounded",
        vec![
            "sh".into(),
            "-c".into(),
            script.into(),
            "private-argument".into(),
        ],
    );
    req.label = Some("🪵".repeat(5000));
    arm(dir.as_ref(), req).unwrap();
    let HookResult::Continue(reason) = delivered_stop_hook(dir.as_ref(), "bounded") else {
        panic!()
    };
    assert!(reason.len() <= 4096);
    assert!(reason.contains("signal 15"));
    assert!(reason.contains("🪵fin"));
    assert!(!reason.contains("private-argument"));
    assert!(!reason.contains("printf"));
}

#[test]
fn missing_json_status_is_null_and_inaccessible_runtime_is_not_redirected() {
    let dir = TestDir::new();
    let broken = dir.as_ref().join("not-a-directory");
    fs::write(&broken, "file").unwrap();
    let invoke = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_open-wake"))
            .env_remove("OPEN_WAKE_STATE_DIR")
            .env("XDG_RUNTIME_DIR", &broken)
            .env("CODEX_THREAD_ID", "missing")
            .args(args)
            .output()
            .unwrap()
    };
    let status = invoke(&["status", "--json"]);
    assert!(status.status.success());
    assert_eq!(status.stdout, b"null\n");
    let arm = invoke(&["arm", "--", "true"]);
    assert!(!arm.status.success());
    assert!(String::from_utf8_lossy(&arm.stderr).contains("Use native waiting"));
}

#[test]
fn arm_json_returns_registration_without_command_arguments() {
    let dir = TestDir::new();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_open-wake"))
        .env("OPEN_WAKE_STATE_DIR", dir.as_ref())
        .env("CODEX_THREAD_ID", "receipt")
        .args([
            "arm",
            "--json",
            "--timeout",
            "3m",
            "--",
            "echo",
            "private-argument",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    let receipt: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(!receipt.to_string().contains("private-argument"));
    assert_eq!(
        receipt["condition_id"],
        status(dir.as_ref(), "receipt").unwrap().unwrap().id
    );
    assert_eq!(receipt["timeout_ms"], 180_000);
}

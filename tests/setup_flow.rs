use open_wake::setup::{
    ChangeKind, SetupTarget, inspect_hook, inspect_hook_enabled, inspect_skill, setup, uninstall,
};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, value};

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
            "open-wake-setup-test-{}-{timestamp}-{sequence}",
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

#[test]
fn project_setup_merges_idempotently_and_uninstall_preserves_other_hooks() {
    let project = TestDir::new();
    let target = SetupTarget::project(project.as_ref());
    fs::create_dir_all(target.hook_path.parent().unwrap()).unwrap();
    let original_handler = json!({
        "type": "command",
        "command": "printf keep-me",
        "timeout": 3,
        "statusMessage": "Existing hook"
    });
    fs::write(
        &target.hook_path,
        serde_json::to_vec_pretty(&json!({
            "description": "existing configuration",
            "custom": true,
            "hooks": {
                "Stop": [{"hooks": [original_handler.clone()]}],
                "Notification": [{"hooks": [{"type": "command", "command": "notify"}]}]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let first = setup(&target, false).unwrap();
    assert!(
        first
            .changes
            .iter()
            .all(|change| { matches!(change.action, ChangeKind::Created | ChangeKind::Updated) })
    );
    inspect_hook(&target).unwrap();
    inspect_skill(&target).unwrap();

    let root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    assert_eq!(root["description"], "existing configuration");
    assert_eq!(root["custom"], true);
    let stop_groups = root["hooks"]["Stop"].as_array().unwrap();
    assert_eq!(stop_groups.len(), 2);
    assert_eq!(stop_groups[0]["hooks"][0], original_handler);
    assert!(root["hooks"]["Notification"].is_array());
    assert_eq!(
        fs::metadata(&target.hook_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    let second = setup(&target, false).unwrap();
    assert!(
        second
            .changes
            .iter()
            .all(|change| change.action == ChangeKind::Unchanged)
    );

    uninstall(&target, false).unwrap();
    let root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    assert_eq!(root["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(root["hooks"]["Stop"][0]["hooks"][0], original_handler);
    assert!(root["hooks"]["Notification"].is_array());
    assert!(!target.skill_dir.exists());
}

#[test]
fn dry_run_writes_nothing_and_modified_skill_is_not_deleted() {
    let project = TestDir::new();
    let target = SetupTarget::project(project.as_ref());

    let report = setup(&target, true).unwrap();
    assert!(
        report
            .changes
            .iter()
            .all(|change| change.action == ChangeKind::Created)
    );
    assert!(!target.hook_path.exists());
    assert!(!target.skill_dir.exists());

    setup(&target, false).unwrap();
    let skill = target.skill_dir.join("SKILL.md");
    fs::write(&skill, "locally modified\n").unwrap();
    for dry_run in [true, false, false] {
        let report = setup(&target, dry_run).unwrap();
        assert!(report.changes.iter().any(|change| {
            change.path == skill && change.action == ChangeKind::RetainedModified
        }));
        assert_eq!(fs::read_to_string(&skill).unwrap(), "locally modified\n");
        assert!(inspect_skill(&target).is_err());
    }
    let report = uninstall(&target, false).unwrap();
    assert!(
        report.changes.iter().any(|change| {
            change.path == skill && change.action == ChangeKind::RetainedModified
        })
    );
    assert_eq!(fs::read_to_string(skill).unwrap(), "locally modified\n");
}

#[test]
fn setup_updates_only_unmodified_files_from_a_previous_installation() {
    let project = TestDir::new();
    let target = SetupTarget::project(project.as_ref());
    let dir = &target.skill_dir;
    fs::create_dir_all(dir.join("agents")).unwrap();
    let skill = dir.join("SKILL.md");
    let metadata = dir.join("agents/openai.yaml");
    fs::write(&skill, "previous skill\n").unwrap();
    fs::write(&metadata, "custom metadata\n").unwrap();
    fs::write(
        dir.join(".open-wake.json"),
        r#"{"SKILL.md":"9d5225fd4823ab7d","agents/openai.yaml":"1c50fdb1684d3625"}"#,
    )
    .unwrap();
    let preview = setup(&target, true).unwrap();
    assert!(
        preview
            .changes
            .iter()
            .any(|c| c.path == skill && c.action == ChangeKind::Updated)
    );
    assert_eq!(fs::read_to_string(&skill).unwrap(), "previous skill\n");
    setup(&target, false).unwrap();
    assert_eq!(
        fs::read_to_string(&skill).unwrap(),
        include_str!("../skills/open-wake/SKILL.md")
    );
    assert_eq!(fs::read_to_string(&metadata).unwrap(), "custom metadata\n");
    setup(&target, false).unwrap();
    assert_eq!(fs::read_to_string(&metadata).unwrap(), "custom metadata\n");

    // Restoring the previous managed bytes allows a later version to remove them.
    fs::write(&metadata, "previous metadata\n").unwrap();
    uninstall(&target, true).unwrap();
    assert!(metadata.exists());
    uninstall(&target, false).unwrap();
    assert!(!dir.exists());
}

#[test]
fn an_untracked_skill_or_corrupt_manifest_is_preserved_as_a_unit() {
    let project = TestDir::new();
    let target = SetupTarget::project(project.as_ref());
    let dir = &target.skill_dir;
    fs::create_dir_all(dir.join("agents")).unwrap();
    let metadata = dir.join("agents/openai.yaml");
    let manifest = dir.join(".open-wake.json");
    fs::write(&metadata, "unrelated skill").unwrap();
    for corrupt in [false, true] {
        if corrupt {
            fs::write(&manifest, "malformed").unwrap();
        }
        for report in [
            setup(&target, false).unwrap(),
            uninstall(&target, false).unwrap(),
        ] {
            assert!(
                report
                    .changes
                    .iter()
                    .any(|c| c.action == ChangeKind::RetainedModified)
            );
        }
        assert_eq!(fs::read_to_string(&metadata).unwrap(), "unrelated skill");
        assert!(!dir.join("SKILL.md").exists());
        assert_eq!(manifest.exists(), corrupt);
        if corrupt {
            assert_eq!(fs::read_to_string(&manifest).unwrap(), "malformed");
        }
    }
}

#[test]
fn skill_management_skips_symlinked_directories_and_files() {
    let root = TestDir::new();
    let target = SetupTarget::project(root.as_ref());
    let dir = &target.skill_dir;
    setup(&target, false).unwrap();
    let original = root.as_ref().join("original");
    fs::rename(dir.join("agents"), &original).unwrap();
    symlink(&original, dir.join("agents")).unwrap();
    for report in [
        setup(&target, false).unwrap(),
        uninstall(&target, false).unwrap(),
    ] {
        assert!(
            report
                .changes
                .iter()
                .any(|c| c.action == ChangeKind::RetainedModified)
        );
    }
    assert!(original.join("openai.yaml").exists());
    assert!(dir.join("agents").is_symlink());

    fs::remove_file(dir.join("agents")).unwrap();
    fs::rename(&original, dir.join("agents")).unwrap();
    let skill = dir.join("SKILL.md");
    fs::rename(&skill, &original).unwrap();
    symlink(&original, &skill).unwrap();
    setup(&target, false).unwrap();
    uninstall(&target, false).unwrap();
    assert!(skill.is_symlink());
    assert!(original.is_file());
}

#[test]
fn user_setup_uses_private_hook_file_and_absolute_binary() {
    let root = TestDir::new();
    let home = root.as_ref().join("home");
    let codex_home = root.as_ref().join("codex-home");
    let binary = root.as_ref().join("bin/open-wake");
    let target = SetupTarget::user(&home, &codex_home, &binary);
    let state_key = format!("{}:stop:0:0", target.hook_path.display());
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "# preserve this comment\n[features]\nhooks = false\n\n[hooks.state.\"{state_key}\"]\nenabled = false\ntrusted_hash = \"sha256:keep\"\n\n[hooks.state.\"unrelated:stop:0:0\"]\nenabled = false\n"
        ),
    )
    .unwrap();

    setup(&target, false).unwrap();
    inspect_hook(&target).unwrap();
    assert!(inspect_hook_enabled(&target).unwrap());
    let root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    assert_eq!(
        root["hooks"]["Stop"][0]["hooks"][0]["command"],
        format!("'{}' hook", binary.display())
    );
    assert_eq!(
        fs::metadata(&target.hook_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let config = fs::read_to_string(codex_home.join("config.toml")).unwrap();
    assert!(config.contains("# preserve this comment"));
    let document = config.parse::<DocumentMut>().unwrap();
    assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
    assert_eq!(
        document["hooks"]["state"][&state_key]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        document["hooks"]["state"][&state_key]["trusted_hash"].as_str(),
        Some("sha256:keep")
    );
    assert_eq!(
        document["hooks"]["state"]["unrelated:stop:0:0"]["enabled"].as_bool(),
        Some(false)
    );

    let mut disabled = document;
    disabled["hooks"]["state"][&state_key]["enabled"] = value(false);
    fs::write(codex_home.join("config.toml"), disabled.to_string()).unwrap();
    assert!(!inspect_hook_enabled(&target).unwrap());

    setup(&target, false).unwrap();
    assert!(inspect_hook_enabled(&target).unwrap());
    uninstall(&target, false).unwrap();
    let config = fs::read_to_string(codex_home.join("config.toml")).unwrap();
    let document = config.parse::<DocumentMut>().unwrap();
    assert!(document["hooks"]["state"].get(&state_key).is_none());
    assert_eq!(
        document["hooks"]["state"]["unrelated:stop:0:0"]["enabled"].as_bool(),
        Some(false)
    );
}

fn test_cli(root: &Path) -> impl Fn() -> Command + '_ {
    let home = root.join("home");
    let bin = root.join("bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let executable = PathBuf::from(env!("CARGO_BIN_EXE_open-wake"));
    symlink(&executable, bin.join("open-wake")).unwrap();
    let fake_codex = bin.join("codex");
    fs::write(
        &fake_codex,
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'codex-cli test' ;;\n  features) echo 'hooks stable true' ;;\n  *) exit 2 ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    move || {
        let mut command = Command::new(&executable);
        command
            .env("HOME", &home)
            .env("CODEX_HOME", home.join(".codex"))
            .env("OPEN_WAKE_STATE_DIR", root.join("state"))
            .env("OPEN_WAKE_JOB_DIR", root.join("jobs"))
            .env("PATH", &path);
        command
    }
}

#[test]
fn doctor_detects_home_installations_only_once() {
    let root = TestDir::new();
    let home = root.as_ref().join("home");
    let cli = test_cli(root.as_ref());
    let check = |cwd: &Path, codex: &Path, expected: &[&str]| {
        let output = cli()
            .current_dir(cwd)
            .env("CODEX_HOME", codex)
            .args(["doctor", "--json"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{report}");
        let names = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .filter(|name| name.ends_with("_hook"))
            .collect::<Vec<_>>();
        assert_eq!(names, expected);
    };
    let codex = home.join(".codex");
    let setup = |scope: &str, cwd: &Path, config: &Path| {
        let out = cli()
            .current_dir(cwd)
            .env("CODEX_HOME", config)
            .args(["setup", "--scope", scope])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    setup("user", &home, &codex);
    check(&home, &codex, &["user_hook"]);
    let project = home.join("repo");
    fs::create_dir(&project).unwrap();
    setup("project", &project, &codex);
    check(&project, &codex, &["project_hook", "user_hook"]);
    setup("project", &home, &codex);
    check(&home, &codex, &["project_hook"]);

    // A custom Codex home separates the hooks but both scopes share a skill.
    let custom = root.as_ref().join("custom");
    fs::rename(&codex, root.as_ref().join("previous")).unwrap();
    setup("user", &home, &custom);
    check(&home, &custom, &["user_hook"]);
    setup("project", &home, &custom);
    check(&home, &custom, &["project_hook", "user_hook"]);
}

#[test]
fn cli_setup_doctor_and_uninstall_complete_a_project_lifecycle() {
    let root = TestDir::new();
    let project = root.as_ref().join("project");
    fs::create_dir_all(&project).unwrap();
    let cli = test_cli(root.as_ref());
    let home = root.as_ref().join("home");
    let bin = root.as_ref().join("bin");
    let setup_output = cli()
        .args(["setup", "--scope", "project", "--project-dir"])
        .arg(&project)
        .args(["--json"])
        .output()
        .unwrap();
    assert!(
        setup_output.status.success(),
        "{}",
        String::from_utf8_lossy(&setup_output.stderr)
    );

    let curl = bin.join("curl");
    fs::write(&curl, "#!/bin/sh\ntouch \"$HOME/curl-invoked\"\nexit 1\n").unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    let jobs = root.as_ref().join("jobs");
    let unrelated = jobs.join("job-unrelated");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("job.json"), "malformed history").unwrap();
    let doctor_output = cli()
        .args(["doctor", "--scope", "project", "--project-dir"])
        .arg(&project)
        .arg("--job-dir")
        .arg(&jobs)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        doctor_output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&doctor_output.stdout),
        String::from_utf8_lossy(&doctor_output.stderr)
    );
    let report: Value = serde_json::from_slice(&doctor_output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert!(!home.join("curl-invoked").exists());
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|check| { check["name"] == "job_directory" && check["status"] == "pass" })
    );
    assert!(
        !checks.iter().any(|check| {
            check["name"] == "release_update" || check["name"] == "job_supervisors"
        })
    );
    assert!(report["checks"].as_array().unwrap().iter().any(|check| {
        check["name"] == "project_hook_trust"
            && check["status"] == "warn"
            && check["detail"] == "no saved trust decision for the managed Stop hook"
    }));
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| { check["name"] == "project_hook_enabled" && check["status"] == "pass" })
    );

    let config_path = home.join(".codex/config.toml");
    let state_key = format!(
        "{}:stop:0:0",
        project
            .canonicalize()
            .unwrap()
            .join(".codex/hooks.json")
            .display()
    );
    let mut config = fs::read_to_string(&config_path)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    config["hooks"]["state"][&state_key]["trusted_hash"] =
        value(format!("sha256:{}", "a".repeat(64)));
    fs::write(&config_path, config.to_string()).unwrap();

    let trusted_doctor = cli()
        .args(["doctor", "--scope", "project", "--project-dir"])
        .arg(&project)
        .output()
        .unwrap();
    assert!(trusted_doctor.status.success());
    let output = String::from_utf8_lossy(&trusted_doctor.stdout);
    assert!(output.contains("doctor: healthy\n"), "{output}");
    assert!(!output.contains("project_hook_trust"), "{output}");

    config["hooks"]["state"][&state_key]["enabled"] = value(false);
    fs::write(&config_path, config.to_string()).unwrap();

    let disabled_doctor = cli()
        .args(["doctor", "--scope", "project", "--project-dir"])
        .arg(&project)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!disabled_doctor.status.success());
    let report: Value = serde_json::from_slice(&disabled_doctor.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| { check["name"] == "project_hook_enabled" && check["status"] == "fail" })
    );

    let repair = cli()
        .args(["setup", "--scope", "project", "--project-dir"])
        .arg(&project)
        .output()
        .unwrap();
    assert!(repair.status.success());

    let uninstall_output = cli()
        .args(["uninstall", "--scope", "project", "--project-dir"])
        .arg(&project)
        .output()
        .unwrap();
    assert!(uninstall_output.status.success());
    assert!(!project.join(".codex/hooks.json").exists());
    assert!(!project.join(".agents/skills/open-wake").exists());

    let user_setup = cli().args(["setup", "--scope", "user"]).output().unwrap();
    assert!(user_setup.status.success());
    fs::create_dir_all(project.join(".codex")).unwrap();
    fs::write(
        project.join(".codex/hooks.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"printf unrelated"}]}]}}"#,
    )
    .unwrap();
    let automatic_doctor = cli()
        .args(["doctor", "--project-dir"])
        .arg(&project)
        .arg("--json")
        .output()
        .unwrap();
    assert!(automatic_doctor.status.success());
    let report: Value = serde_json::from_slice(&automatic_doctor.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert!(
        !report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| { check["name"] == "project_hook" })
    );

    let user_skill = home.join(".agents/skills/open-wake/SKILL.md");
    fs::write(&user_skill, "edited").unwrap();
    for operation in ["setup", "uninstall"] {
        let output = cli()
            .args([operation, "--scope", "user", "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            report["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|change| { change["action"] == "retained_modified" })
        );
        assert_eq!(fs::read_to_string(&user_skill).unwrap(), "edited");
    }
}

#[test]
fn setup_and_uninstall_keep_neighboring_stop_settings_with_their_handlers() {
    let home = TestDir::new();
    let codex = home.as_ref().join(".codex");
    let target = SetupTarget::user(home.as_ref(), &codex, Path::new("/bin/open-wake"));
    setup(&target, false).unwrap();
    let config = codex.join("config.toml");
    let key = |group, handler| format!("{}:stop:{group}:{handler}", target.hook_path.display());
    let read = || {
        fs::read_to_string(&config)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap()
    };
    let mut root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    let groups = root["hooks"]["Stop"].as_array_mut().unwrap();
    let managed = groups[0]["hooks"][0].clone();
    let first = json!({"type": "command", "command": "echo first"});
    let second = json!({"type": "command", "command": "echo second"});
    groups.push(json!({"hooks": [first, managed, second]}));
    groups.push(json!({"hooks": [{"type":"command","command":"echo last"}]}));
    fs::write(&target.hook_path, serde_json::to_vec(&root).unwrap()).unwrap();
    let mut doc = read();
    let state = &mut doc["hooks"]["state"];
    state[&key(0, 0)]["trusted_hash"] = value("sha256:ours");
    state[&key(1, 0)]["enabled"] = value(false);
    state[&key(1, 0)]["trusted_hash"] = value("sha256:first");
    state[&key(1, 1)]["enabled"] = value(true);
    state[&key(1, 2)]["trusted_hash"] = value("sha256:second");
    fs::write(&config, doc.to_string()).unwrap();

    setup(&target, false).unwrap();
    setup(&target, false).unwrap();
    let root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    assert_eq!(root["hooks"]["Stop"][1]["hooks"], json!([first, second]));
    let doc = read();
    let state = &doc["hooks"]["state"];
    assert_eq!(
        state[&key(0, 0)]["trusted_hash"].as_str(),
        Some("sha256:ours")
    );
    assert_eq!(state[&key(1, 0)]["enabled"].as_bool(), Some(false));
    assert_eq!(
        state[&key(1, 1)]["trusted_hash"].as_str(),
        Some("sha256:second")
    );
    assert!(state.get(key(1, 2)).is_none());

    uninstall(&target, true).unwrap();
    assert_eq!(read().to_string(), doc.to_string());
    uninstall(&target, false).unwrap();
    let root: Value = serde_json::from_slice(&fs::read(&target.hook_path).unwrap()).unwrap();
    assert_eq!(root["hooks"]["Stop"][0]["hooks"], json!([first, second]));
    let doc = read();
    let state = &doc["hooks"]["state"];
    assert_eq!(state[&key(0, 0)]["enabled"].as_bool(), Some(false));
    assert_eq!(
        state[&key(0, 0)]["trusted_hash"].as_str(),
        Some("sha256:first")
    );
    assert_eq!(
        state[&key(0, 1)]["trusted_hash"].as_str(),
        Some("sha256:second")
    );
    assert!(state.get(key(1, 0)).is_none());
    assert!(state.get(key(1, 1)).is_none());
}

#[test]
fn invalid_config_leaves_existing_hook_positions_untouched() {
    let home = TestDir::new();
    let codex = home.as_ref().join(".codex");
    let target = SetupTarget::user(home.as_ref(), &codex, Path::new("/bin/open-wake"));
    setup(&target, false).unwrap();
    let original = fs::read(&target.hook_path).unwrap();
    fs::write(codex.join("config.toml"), "[invalid").unwrap();
    assert!(uninstall(&target, false).is_err());
    assert_eq!(fs::read(&target.hook_path).unwrap(), original);
    let replacement = SetupTarget::user(home.as_ref(), &codex, Path::new("/new/open-wake"));
    assert!(setup(&replacement, false).is_err());
    assert_eq!(fs::read(&target.hook_path).unwrap(), original);
}

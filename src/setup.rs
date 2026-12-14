use crate::{HOOK_TIMEOUT_SECONDS, shell_quote};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use toml_edit::{DocumentMut, Item, Table, value};

pub const MANAGED_STATUS_MESSAGE: &str = "open-wake: waiting for armed condition";
const HOOK_DESCRIPTION: &str = "Resume Codex when an armed local condition completes.";
const SKILL_FILES: [(&str, &[u8]); 2] = [
    ("SKILL.md", include_bytes!("../skills/open-wake/SKILL.md")),
    (
        "agents/openai.yaml",
        include_bytes!("../skills/open-wake/agents/openai.yaml"),
    ),
];
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallScope {
    Project,
    User,
}

impl InstallScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupTarget {
    pub scope: InstallScope,
    pub hook_path: PathBuf,
    pub skill_dir: PathBuf,
    pub hook_command: String,
    pub hook_mode: u32,
    pub codex_config_path: Option<PathBuf>,
}

impl SetupTarget {
    pub fn project(project_root: &Path) -> Self {
        Self {
            scope: InstallScope::Project,
            hook_path: project_root.join(".codex/hooks.json"),
            skill_dir: project_root.join(".agents/skills/open-wake"),
            hook_command: "open-wake hook".to_owned(),
            hook_mode: 0o644,
            codex_config_path: None,
        }
    }

    pub fn user(home: &Path, codex_home: &Path, binary: &Path) -> Self {
        Self {
            scope: InstallScope::User,
            hook_path: codex_home.join("hooks.json"),
            skill_dir: home.join(".agents/skills/open-wake"),
            hook_command: format!("{} hook", shell_quote(binary.as_os_str())),
            hook_mode: 0o600,
            codex_config_path: Some(codex_home.join("config.toml")),
        }
    }

    pub fn with_codex_config_path(mut self, path: PathBuf) -> Self {
        self.codex_config_path = Some(path);
        self
    }

    pub fn setup_command(&self) -> String {
        format!("open-wake setup --scope {}", self.scope.as_str())
    }

    fn installed_hook_command(&self) -> Option<String> {
        let root: Value = serde_json::from_slice(&fs::read(&self.hook_path).ok()?).ok()?;
        let handler = *managed_handlers(&root).ok()?.first()?;
        // A missing command still identifies a broken installation.
        Some(
            handler
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    }
}

fn same_location(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

pub fn detect_installations(project: SetupTarget, user: SetupTarget) -> Vec<SetupTarget> {
    let project_hook = project.installed_hook_command();
    // In HOME a single hooks.json can be addressed through either scope.
    // The project command uses PATH, while a user hook records an absolute path.
    if let Some(command) = &project_hook
        && same_location(&project.hook_path, &user.hook_path)
    {
        return vec![if command == &project.hook_command {
            project
        } else {
            user
        }];
    }

    // CODEX_HOME can separate the hooks while the skill directory still overlaps.
    let shared_skill = same_location(&project.skill_dir, &user.skill_dir);
    let mut targets = Vec::new();
    if project_hook.is_some() || (!shared_skill && project.skill_dir.exists()) {
        targets.push(project);
    }
    if user.installed_hook_command().is_some()
        || (user.skill_dir.exists() && (!shared_skill || project_hook.is_none()))
    {
        targets.push(user);
    }
    targets
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Created,
    Updated,
    Unchanged,
    Removed,
    Missing,
    RetainedModified,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileChange {
    pub path: PathBuf,
    pub action: ChangeKind,
}

#[derive(Debug, Serialize)]
pub struct SetupReport {
    pub scope: InstallScope,
    pub dry_run: bool,
    pub changes: Vec<FileChange>,
}

pub fn managed_hook_config(command: &str) -> Value {
    json!({
        "description": HOOK_DESCRIPTION,
        "hooks": {
            "Stop": [managed_hook_group(command)]
        }
    })
}

pub fn setup(target: &SetupTarget, dry_run: bool) -> Result<SetupReport, String> {
    let mut changes = Vec::new();
    let (mut root, existed) = read_hook_root(&target.hook_path)?;
    let old = stop_keys(&root, &target.hook_path)?;
    merge_managed_hook(&mut root, &target.hook_command)?;
    let config = prepare_hook_state(target, old, &root)?;
    let hook_bytes = pretty_json(&root)?;
    changes.push(install_file(
        &target.hook_path,
        &hook_bytes,
        target.hook_mode,
        dry_run,
        existed,
    )?);
    if let Some(config) = config {
        changes.push(config.install(dry_run)?);
    }
    changes.extend(manage_skill(target, SkillAction::Install, dry_run)?);
    Ok(SetupReport {
        scope: target.scope,
        dry_run,
        changes,
    })
}

pub fn uninstall(target: &SetupTarget, dry_run: bool) -> Result<SetupReport, String> {
    let mut changes = Vec::new();

    if target.hook_path.exists() {
        let (mut root, _) = read_hook_root(&target.hook_path)?;
        let old = stop_keys(&root, &target.hook_path)?;
        if !old.managed.is_empty() {
            edit_managed_hooks(&mut root, None)?;
            let config = prepare_hook_state(target, old, &root)?;
            if is_empty_managed_hook_file(&root) {
                if !dry_run {
                    fs::remove_file(&target.hook_path).map_err(|error| {
                        format!("remove {}: {error}", target.hook_path.display())
                    })?;
                }
                changes.push(FileChange {
                    path: target.hook_path.clone(),
                    action: ChangeKind::Removed,
                });
            } else {
                let bytes = pretty_json(&root)?;
                changes.push(install_file(
                    &target.hook_path,
                    &bytes,
                    target.hook_mode,
                    dry_run,
                    true,
                )?);
            }
            if let Some(config) = config {
                changes.push(config.install(dry_run)?);
            }
        } else {
            changes.push(FileChange {
                path: target.hook_path.clone(),
                action: ChangeKind::Missing,
            });
        }
    } else {
        changes.push(FileChange {
            path: target.hook_path.clone(),
            action: ChangeKind::Missing,
        });
    }

    changes.extend(manage_skill(target, SkillAction::Remove, dry_run)?);
    if !dry_run && let Some(parent) = target.hook_path.parent() {
        remove_if_empty(parent)?;
    }

    Ok(SetupReport {
        scope: target.scope,
        dry_run,
        changes,
    })
}

pub fn inspect_hook(target: &SetupTarget) -> Result<(), String> {
    let (root, _) = read_hook_root(&target.hook_path)?;
    let handlers = managed_handlers(&root)?;
    if handlers.is_empty() {
        return Err(format!(
            "managed Stop hook is missing from {}",
            target.hook_path.display()
        ));
    }
    if handlers.len() != 1 {
        return Err(format!(
            "expected one managed Stop hook in {}, found {}",
            target.hook_path.display(),
            handlers.len()
        ));
    }
    let handler = handlers[0];
    if handler.get("statusMessage").and_then(Value::as_str) != Some(MANAGED_STATUS_MESSAGE) {
        return Err(format!(
            "managed Stop hook marker is stale in {}",
            target.hook_path.display()
        ));
    }
    if handler.get("command").and_then(Value::as_str) != Some(&target.hook_command) {
        return Err(format!(
            "managed Stop hook command is stale in {}",
            target.hook_path.display()
        ));
    }
    if handler.get("timeout").and_then(Value::as_u64) != Some(HOOK_TIMEOUT_SECONDS) {
        return Err(format!(
            "managed Stop hook timeout is stale in {}",
            target.hook_path.display()
        ));
    }
    Ok(())
}

pub fn inspect_hook_enabled(target: &SetupTarget) -> Result<bool, String> {
    let Some((state_key, entry)) = read_managed_hook_state(target)? else {
        return Ok(true);
    };
    match entry.get("enabled") {
        Some(enabled) => enabled.as_bool().ok_or_else(|| {
            format!(
                "{} stores a non-boolean enabled state for {state_key}",
                target.codex_config_path.as_ref().unwrap().display(),
            )
        }),
        None => Ok(true),
    }
}

pub fn inspect_hook_trust_record(target: &SetupTarget) -> Result<bool, String> {
    let Some((_, entry)) = read_managed_hook_state(target)? else {
        return Ok(false);
    };
    Ok(entry
        .get("trusted_hash")
        .and_then(Item::as_str)
        .and_then(|hash| hash.strip_prefix("sha256:"))
        .is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        }))
}

fn read_managed_hook_state(target: &SetupTarget) -> Result<Option<(String, Table)>, String> {
    let config_path = target
        .codex_config_path
        .as_ref()
        .ok_or_else(|| "Codex user config path is unavailable".to_owned())?;
    let (root, _) = read_hook_root(&target.hook_path)?;
    let state_keys = stop_keys(&root, &target.hook_path)?.managed;
    if state_keys.len() != 1 {
        return Err(format!(
            "expected one managed Stop hook state key, found {}",
            state_keys.len()
        ));
    }
    let (document, existed) = read_codex_config(config_path)?;
    if !existed {
        return Ok(None);
    }
    let Some(state) = document
        .get("hooks")
        .and_then(Item::as_table)
        .and_then(|hooks| hooks.get("state"))
        .and_then(Item::as_table)
    else {
        return Ok(None);
    };
    let Some(entry) = state.get(&state_keys[0]).and_then(Item::as_table) else {
        return Ok(None);
    };
    Ok(Some((state_keys[0].clone(), entry.clone())))
}

pub fn inspect_skill(target: &SetupTarget) -> Result<(), String> {
    for change in manage_skill(target, SkillAction::Install, true)? {
        if change.action != ChangeKind::Unchanged {
            return Err(format!(
                "{} is missing, stale or locally modified",
                change.path.display()
            ));
        }
    }
    Ok(())
}

fn managed_hook_group(command: &str) -> Value {
    json!({ "hooks": [managed_handler(command)] })
}

fn managed_handler(command: &str) -> Value {
    json!({
        "type": "command",
        "command": command,
        "timeout": HOOK_TIMEOUT_SECONDS,
        "statusMessage": MANAGED_STATUS_MESSAGE
    })
}

fn read_hook_root(path: &Path) -> Result<(Value, bool), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "refusing to replace symlinked hook file {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((json!({ "hooks": {} }), false));
        }
        Err(error) => return Err(format!("inspect {}: {error}", path.display())),
    }

    let bytes = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse {}: {error}", path.display()))?;
    if !root.is_object() {
        return Err(format!("{} must contain a JSON object", path.display()));
    }
    Ok((root, true))
}

fn merge_managed_hook(root: &mut Value, command: &str) -> Result<(), String> {
    if edit_managed_hooks(root, Some(command))? {
        return Ok(());
    }
    let object = root
        .as_object_mut()
        .ok_or_else(|| "hooks.json root must be an object".to_owned())?;
    object
        .entry("description")
        .or_insert_with(|| Value::String(HOOK_DESCRIPTION.to_owned()));
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| "hooks.json `hooks` must be an object".to_owned())?;
    let stop = hooks
        .entry("Stop")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| "hooks.json `hooks.Stop` must be an array".to_owned())?;
    stop.push(managed_hook_group(command));
    Ok(())
}

fn edit_managed_hooks(root: &mut Value, command: Option<&str>) -> Result<bool, String> {
    let Some(object) = root.as_object_mut() else {
        return Err("hooks.json root must be an object".to_owned());
    };
    let Some(hooks_value) = object.get_mut("hooks") else {
        return Ok(false);
    };
    let hooks = hooks_value
        .as_object_mut()
        .ok_or_else(|| "hooks.json `hooks` must be an object".to_owned())?;
    let Some(stop_value) = hooks.get_mut("Stop") else {
        return Ok(false);
    };
    let stop = stop_value
        .as_array_mut()
        .ok_or_else(|| "hooks.json `hooks.Stop` must be an array".to_owned())?;
    let mut retained = false;
    stop.retain_mut(|group| {
        let Some(group_object) = group.as_object_mut() else {
            return true;
        };
        let Some(group_hooks) = group_object.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = group_hooks.len();
        group_hooks.retain_mut(|handler| {
            if !is_managed_handler(handler) {
                return true;
            }
            if let Some(command) = command
                && !retained
            {
                *handler = managed_handler(command);
                retained = true;
                return true;
            }
            false
        });
        before == 0 || !group_hooks.is_empty()
    });
    if stop.is_empty() {
        hooks.remove("Stop");
    }
    Ok(retained)
}

fn managed_handlers(root: &Value) -> Result<Vec<&Map<String, Value>>, String> {
    let Some(object) = root.as_object() else {
        return Err("hooks.json root must be an object".to_owned());
    };
    let Some(hooks) = object.get("hooks") else {
        return Ok(Vec::new());
    };
    let hooks = hooks
        .as_object()
        .ok_or_else(|| "hooks.json `hooks` must be an object".to_owned())?;
    let Some(stop) = hooks.get("Stop") else {
        return Ok(Vec::new());
    };
    let stop = stop
        .as_array()
        .ok_or_else(|| "hooks.json `hooks.Stop` must be an array".to_owned())?;
    let mut handlers = Vec::new();
    for group in stop {
        let Some(group_hooks) = group
            .as_object()
            .and_then(|object| object.get("hooks"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for handler in group_hooks {
            if is_managed_handler(handler)
                && let Some(handler) = handler.as_object()
            {
                handlers.push(handler);
            }
        }
    }
    Ok(handlers)
}

#[derive(Default)]
struct StopKeys {
    managed: Vec<String>,
    other: Vec<String>,
}

fn stop_keys(root: &Value, hook_path: &Path) -> Result<StopKeys, String> {
    let Some(object) = root.as_object() else {
        return Err("hooks.json root must be an object".to_owned());
    };
    let Some(hooks) = object.get("hooks") else {
        return Ok(StopKeys::default());
    };
    let hooks = hooks
        .as_object()
        .ok_or_else(|| "hooks.json `hooks` must be an object".to_owned())?;
    let Some(stop) = hooks.get("Stop") else {
        return Ok(StopKeys::default());
    };
    let stop = stop
        .as_array()
        .ok_or_else(|| "hooks.json `hooks.Stop` must be an array".to_owned())?;
    let mut keys = StopKeys::default();
    for (group_index, group) in stop.iter().enumerate() {
        let Some(group_hooks) = group
            .as_object()
            .and_then(|object| object.get("hooks"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (handler_index, handler) in group_hooks.iter().enumerate() {
            let key = format!("{}:stop:{group_index}:{handler_index}", hook_path.display());
            if is_managed_handler(handler) {
                keys.managed.push(key);
            } else {
                keys.other.push(key);
            }
        }
    }
    Ok(keys)
}

struct ConfigUpdate<'a> {
    path: &'a Path,
    document: DocumentMut,
    existed: bool,
}

impl ConfigUpdate<'_> {
    fn install(self, dry_run: bool) -> Result<FileChange, String> {
        if !self.existed && self.document.is_empty() {
            return Ok(FileChange {
                path: self.path.to_owned(),
                action: ChangeKind::Missing,
            });
        }
        install_file(
            self.path,
            self.document.to_string().as_bytes(),
            0o600,
            dry_run,
            self.existed,
        )
    }
}

// Codex associates each handler with its group and handler indices. Keep
// surviving handlers in order and move their entire state when indices shift.
fn prepare_hook_state<'a>(
    target: &'a SetupTarget,
    old: StopKeys,
    root: &Value,
) -> Result<Option<ConfigUpdate<'a>>, String> {
    let Some(path) = target.codex_config_path.as_deref() else {
        return Ok(None);
    };
    let new = stop_keys(root, &target.hook_path)?;
    let (mut document, existed) = read_codex_config(path)?;
    let config = document.as_table_mut();
    let managed = new.managed.first();
    if managed.is_some() {
        ensure_table(config, "features", path)?["hooks"] = value(true);
    }
    if managed.is_some() || config.get("hooks").and_then(|h| h.get("state")).is_some() {
        let state = ensure_table(ensure_table(config, "hooks", path)?, "state", path)?;
        for key in old.managed {
            if Some(&key) != managed {
                state.remove(&key);
            }
        }
        // Deletions can only shift handlers towards earlier positions.
        for (from, to) in old.other.into_iter().zip(new.other) {
            if from == to {
                continue;
            }
            if state.contains_key(&to) {
                return Err(format!(
                    "cannot move hook state from {from} to occupied key {to}"
                ));
            }
            if let Some(entry) = state.remove(&from) {
                state.insert(&to, entry);
            }
        }
        if let Some(key) = managed {
            ensure_table(state, key, path)?["enabled"] = value(true);
        }
    }
    Ok(Some(ConfigUpdate {
        path,
        document,
        existed,
    }))
}

fn read_codex_config(path: &Path) -> Result<(DocumentMut, bool), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "refusing to replace symlinked Codex config {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((DocumentMut::new(), false));
        }
        Err(error) => return Err(format!("inspect {}: {error}", path.display())),
    }
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("read Codex config {}: {error}", path.display()))?;
    let document = contents
        .parse::<DocumentMut>()
        .map_err(|error| format!("parse Codex config {}: {error}", path.display()))?;
    Ok((document, true))
}

fn ensure_table<'a>(
    parent: &'a mut Table,
    key: &str,
    path: &Path,
) -> Result<&'a mut Table, String> {
    if parent.get(key).is_none() {
        parent.insert(key, Item::Table(Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| {
            format!(
                "Codex config {} expects `{key}` to be a table",
                path.display()
            )
        })
}

fn is_managed_handler(value: &Value) -> bool {
    value.get("statusMessage").and_then(Value::as_str) == Some(MANAGED_STATUS_MESSAGE)
}

fn is_empty_managed_hook_file(root: &Value) -> bool {
    let Some(object) = root.as_object() else {
        return false;
    };
    object.iter().all(|(key, value)| match key.as_str() {
        "description" => value.as_str() == Some(HOOK_DESCRIPTION),
        "hooks" => value.as_object().is_some_and(Map::is_empty),
        _ => false,
    })
}

fn install_file(
    path: &Path,
    expected: &[u8],
    mode: u32,
    dry_run: bool,
    existed: bool,
) -> Result<FileChange, String> {
    if existed {
        let current =
            fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
        if current == expected {
            return Ok(FileChange {
                path: path.to_owned(),
                action: ChangeKind::Unchanged,
            });
        }
    }
    if !dry_run {
        atomic_write(path, expected, mode)?;
    }
    Ok(FileChange {
        path: path.to_owned(),
        action: if existed {
            ChangeKind::Updated
        } else {
            ChangeKind::Created
        },
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillAction {
    Install,
    Remove,
}

// FNV-1a detects local edits across upgrades. It is not a trust or provenance check.
fn skill_checksum(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

fn manage_skill(
    target: &SetupTarget,
    action: SkillAction,
    dry_run: bool,
) -> Result<Vec<FileChange>, String> {
    let dir = &target.skill_dir;
    let manifest = dir.join(".open-wake.json");
    let retained = |path| {
        Ok(vec![FileChange {
            path,
            action: ChangeKind::RetainedModified,
        }])
    };
    // Never follow a link inside .agents when replacing files or pruning directories.
    for path in dir
        .ancestors()
        .take(3)
        .chain([dir.join("agents").as_path()])
    {
        if path.is_symlink() || (path.exists() && !path.is_dir()) {
            return retained(path.to_owned());
        }
    }
    if manifest.is_symlink() || (manifest.exists() && !manifest.is_file()) {
        return retained(manifest);
    }

    let tracked = manifest.exists();
    let mut checksums = if tracked {
        let bytes =
            fs::read(&manifest).map_err(|error| format!("read {}: {error}", manifest.display()))?;
        let Ok(saved) = serde_json::from_slice::<BTreeMap<String, String>>(&bytes) else {
            return retained(manifest);
        };
        if saved.len() != SKILL_FILES.len()
            || !SKILL_FILES.iter().all(|(name, _)| {
                saved.get(*name).is_some_and(|sum| {
                    sum.len() == 16 && sum.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            })
        {
            return retained(manifest);
        }
        saved
    } else {
        BTreeMap::new()
    };

    // Plan both files first so a foreign skill never receives a missing sibling.
    let mut changes = Vec::new();
    for (name, expected) in SKILL_FILES {
        let path = dir.join(name);
        let change = if path.is_symlink() || (path.exists() && !path.is_file()) {
            ChangeKind::RetainedModified
        } else {
            match fs::read(&path) {
                Ok(bytes)
                    if bytes != expected
                        && checksums.get(name) != Some(&skill_checksum(&bytes)) =>
                {
                    ChangeKind::RetainedModified
                }
                Ok(_) if action == SkillAction::Remove => ChangeKind::Removed,
                Ok(bytes) if bytes == expected => ChangeKind::Unchanged,
                Ok(_) => ChangeKind::Updated,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if action == SkillAction::Install {
                        ChangeKind::Created
                    } else {
                        ChangeKind::Missing
                    }
                }
                Err(error) => return Err(format!("read {}: {error}", path.display())),
            }
        };
        if change == ChangeKind::RetainedModified {
            if !tracked {
                return retained(path);
            }
        } else {
            checksums.insert(name.to_owned(), skill_checksum(expected));
        }
        changes.push(FileChange {
            path,
            action: change,
        });
    }
    if !dry_run {
        for (change, (_, expected)) in changes.iter().zip(SKILL_FILES) {
            match change.action {
                ChangeKind::Created | ChangeKind::Updated => {
                    atomic_write(&change.path, expected, 0o644)?
                }
                ChangeKind::Removed => fs::remove_file(&change.path)
                    .map_err(|error| format!("remove {}: {error}", change.path.display()))?,
                _ => {}
            }
        }
    }
    if action == SkillAction::Install {
        let mut bytes = serde_json::to_vec_pretty(&checksums).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        changes.push(install_file(&manifest, &bytes, 0o644, dry_run, tracked)?);
    } else {
        if tracked {
            if !dry_run {
                fs::remove_file(&manifest)
                    .map_err(|error| format!("remove {}: {error}", manifest.display()))?;
            }
            changes.push(FileChange {
                path: manifest,
                action: ChangeKind::Removed,
            });
        }
        if !dry_run {
            remove_if_empty(&dir.join("agents"))?;
            remove_if_empty(dir)?;
        }
    }
    Ok(changes)
}

fn pretty_json(value: &Value) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("serialize hooks.json: {error}"))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn atomic_write(path: &Path, contents: &[u8], mode: u32) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    let sequence = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("open-wake"),
        std::process::id(),
        sequence
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)
            .map_err(|error| format!("create {}: {error}", temporary.display()))?;
        file.write_all(contents)
            .map_err(|error| format!("write {}: {error}", temporary.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", temporary.display()))?;
        fs::rename(&temporary, path).map_err(|error| format!("replace {}: {error}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn remove_if_empty(path: &Path) -> Result<(), String> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!(
            "remove empty directory {}: {error}",
            path.display()
        )),
    }
}

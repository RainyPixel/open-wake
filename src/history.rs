//! Explicit collection of completed job records in a single state directory.

use crate::job::{self, JobState};
use crate::{duration_ms, now_ms, read_condition};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Default, Serialize)]
pub struct Collection {
    pub dry_run: bool,
    pub jobs: Vec<String>,
    pub bytes: u64,
    pub skipped: usize,
}

pub fn collect(
    root: &Path,
    state_dir: &Path,
    age: Duration,
    dry_run: bool,
) -> Result<Collection, String> {
    let mut report = Collection {
        dry_run,
        ..Collection::default()
    };
    if age < Duration::from_millis(1) {
        return Err("--older-than must be at least 1ms".into());
    }
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(format!("resolve job root: {error}")),
    };
    let _guard = job::lock_history(&root)?;
    let state_dir = state_dir
        .canonicalize()
        .map_err(|error| format!("resolve state directory: {error}"))?;
    let Some(cutoff) = now_ms().checked_sub(duration_ms(age)) else {
        return Ok(report);
    };
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&root).map_err(|error| format!("list jobs: {error}"))? {
        let entry = entry.map_err(|error| format!("read job directory entry: {error}"))?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || !id.starts_with("job-") {
            continue;
        }
        let path = entry.path();
        if let Some(size) = record_size(&path)
            && let Ok(snapshot) = job::snapshot(&root, &id)
            && snapshot.state == JobState::Completed
            && snapshot.state_dir == state_dir
            && snapshot.log_path == path.join("output.log")
            && snapshot.result.is_some_and(|result| {
                result.completed_at_ms >= snapshot.created_at_ms && result.completed_at_ms < cutoff
            })
        {
            candidates.push((id, size));
        } else {
            report.skipped += 1;
        }
    }

    // A run arms before starting the supervisor. Read all active conditions
    // after finding completed jobs, while attach is excluded by the root lock.
    let active = active_jobs(&state_dir, &root)
        .map_err(|error| format!("cannot exclude active waits, collection stopped: {error}"))?;
    for (id, size) in candidates {
        if active.contains(&id) {
            report.skipped += 1;
            continue;
        }
        if !dry_run {
            fs::remove_dir_all(root.join(&id))
                .map_err(|error| format!("remove job {id}: {error}"))?;
        }
        report.jobs.push(id);
        report.bytes += size;
    }
    report.jobs.sort();
    Ok(report)
}

// Never remove unrelated files, symlinks, subdirectories or partial records.
fn record_size(path: &Path) -> Option<u64> {
    let mut bytes = 0u64;
    let mut files = 0;
    for entry in fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        if !matches!(
            entry.file_name().to_str()?,
            "job.json" | "heartbeat" | "result.json" | "output.log"
        ) || !entry.file_type().ok()?.is_file()
        {
            return None;
        }
        files += 1;
        bytes = bytes.checked_add(entry.metadata().ok()?.len())?;
    }
    (files == 4).then_some(bytes)
}

fn active_jobs(state_dir: &Path, root: &Path) -> io::Result<HashSet<String>> {
    let mut active = HashSet::new();
    for entry in fs::read_dir(state_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".json") || (name.starts_with('.') && name.ends_with(".owner.json")) {
            continue;
        }
        let condition = read_condition(&entry.path())?;
        if condition.status.is_active()
            && let Some(job) = condition.job
            && job.root == root
        {
            active.insert(job.id);
        }
    }
    Ok(active)
}
